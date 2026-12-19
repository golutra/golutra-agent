//! 在 SDK 解析前提取流内错误事实，避免业务错误被降为解析失败或静默结束。

use std::sync::Mutex;

use genai::chat::{ChatFrameSink, FrameCtx, RawFrameRef};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::Value;

use crate::ProviderError;

#[derive(Default)]
pub(crate) struct StreamErrorCapture(Mutex<CapturedState>);

#[derive(Default)]
struct CapturedState {
    error: Option<ProviderError>,
    response_id: Option<String>,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<IgnoredAny>,
    response: Option<ResponseError>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ResponseError {
    id: Option<String>,
    error: Option<IgnoredAny>,
}

impl StreamErrorCapture {
    pub(crate) fn capture(&self, data: &str) {
        // 不缓存原帧；正常 output 字段由 serde 跳过。异常巨帧仍走适配器的大小限制。
        if data.len() > 64 * 1024 {
            return;
        }
        let Ok(envelope) = serde_json::from_str::<ErrorEnvelope>(data) else {
            return;
        };
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        // 响应身份通常只出现在 created 帧；只保留有界、脱敏的身份，不缓存完整响应。
        if state.response_id.is_none() {
            state.response_id = envelope.response.as_ref().and_then(|response| {
                response
                    .id
                    .as_ref()
                    .filter(|id| id.len() <= 512)
                    .map(|id| crate::sanitize_provider_error(id))
            });
        }
        let nested = envelope
            .response
            .is_some_and(|response| response.error.is_some());
        if state.error.is_some()
            || (envelope.error.is_none() && !nested && envelope.kind.as_deref() != Some("error"))
        {
            return;
        }
        // 仅错误帧需要完整字段，保留外层 status、headers 和 retry_after。
        let Ok(mut value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if envelope.error.is_none() && nested {
            value["error"] = value["response"]["error"].take();
            if value.get("headers").is_none() {
                value["headers"] = value["response"]["headers"].take();
            }
        }
        let error = crate::provider_error_from_value(&value, Some(200), &Default::default());
        let mut metadata = error.metadata().cloned().unwrap_or_default();
        metadata.upstream_response_id = state.response_id.clone();
        state.error = Some(error.with_metadata(metadata));
    }

    pub(crate) fn error(&self) -> Option<ProviderError> {
        self.0.lock().ok().and_then(|state| state.error.clone())
    }
}

impl ChatFrameSink for StreamErrorCapture {
    fn on_frame(&self, _: &FrameCtx, frame: RawFrameRef<'_>) {
        self.capture(frame.data);
    }
}
