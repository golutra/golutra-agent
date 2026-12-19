//! 恢复边界的故障注入：虚拟时间覆盖数小时，真实时间 soak 单独显式运行。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use golutra_agent_core::{ProviderContract, SessionId, TaskId, TurnId};
use golutra_agent_llm::{MockProvider, ProviderErrorMetadata};

use super::*;
use crate::{AgentLoop, AgentLoopTraceEvent, AgentTaskRequest};

struct FaultProvider {
    calls: AtomicUsize,
    failures: usize,
    error: ProviderError,
    preview: bool,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl FaultProvider {
    fn offline(failures: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            failures,
            error: ProviderError::ConnectionFailed {
                message: "fixture offline".into(),
            },
            preview: false,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl LlmProvider for FaultProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        self.complete_stream(request, &mut |_| {}).await
    }

    async fn complete_stream(
        &self,
        request: ProviderRequest,
        on_event: &mut (dyn FnMut(ProviderStreamEvent) + Send),
    ) -> Result<ProviderResponse, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
            if self.preview {
                on_event(ProviderStreamEvent::TextDelta {
                    text: "中文片段\n尚未完成".into(),
                });
                on_event(ProviderStreamEvent::ToolCallDelta {
                    index: 0,
                    tool_call_id: Some("unfinished-write".into()),
                    tool_name: Some("write_file".into()),
                });
            }
            return Err(self.error.clone());
        }
        MockProvider::text_response("中文完整输出\n完成")
            .complete_stream(request, on_event)
            .await
    }

    fn contract(&self) -> ProviderContract {
        MockProvider::text_response("").contract()
    }
}

#[tokio::test(start_paused = true)]
async fn recovered_stream_keeps_known_usage_but_marks_the_logical_request_incomplete() {
    for failures in [0, 1] {
        let workspace = tempfile::tempdir().unwrap();
        let mut provider = FaultProvider::offline(failures);
        provider.preview = true;
        let agent = AgentLoop::new(
            provider,
            golutra_agent_context::ContextBuilder::default(),
            golutra_agent_tools::BasicToolExecutor::new(
                golutra_agent_policy::WorkspacePolicy::new(workspace.path()).unwrap(),
            ),
        );
        let mut trace = Vec::new();
        let outcome = agent
            .run_with_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "say hello".into(),
                    completion_criteria: Vec::new(),
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: Vec::new(),
                },
                |event| trace.push(event),
            )
            .await
            .unwrap();
        assert!(outcome.final_message.unwrap().contains("完成"));
        assert_eq!(agent.provider.calls.load(Ordering::SeqCst), failures + 1);
        let records = trace
            .iter()
            .filter_map(|event| match event {
                AgentLoopTraceEvent::TokenUsageRecorded(record) => Some(record),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1);
        assert!(records[0].input_tokens.is_some());
        assert!(records[0].output_tokens.is_some());
        assert_eq!(records[0].usage_complete, failures == 0);
        assert!(
            std::fs::read_dir(workspace.path())
                .unwrap()
                .next()
                .is_none(),
            "unfinished tool preview must not write files"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn offline_for_hours_recovers_the_same_request_while_background_work_progresses() {
    let provider = FaultProvider::offline(360);
    let session = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .with_deadline(crate::deadline_from_budget(
            golutra_agent_governor::GovernorLimits::default().max_elapsed_ms,
        ));
    let original = super::tests::request();
    let ticks = Arc::new(AtomicUsize::new(0));
    let background_ticks = ticks.clone();
    let background = tokio::spawn(async move {
        loop {
            sleep(Duration::from_secs(30)).await;
            background_ticks.fetch_add(1, Ordering::SeqCst);
        }
    });
    let started = Instant::now();
    let mut waits = Vec::new();
    let (response, completed) = session
        .complete(original.clone(), &CancellationToken::new(), &mut |event| {
            if let ProviderSessionEvent::Recovery(recovery) = event
                && recovery.phase == RecoveryPhase::Waiting
            {
                waits.push(recovery);
            }
        })
        .await
        .expect("network restores without another user turn");
    background.abort();
    assert!(started.elapsed() > Duration::from_secs(5 * 3600));
    assert!(ticks.load(Ordering::SeqCst) > 300);
    assert_eq!(completed.request_id, original.request_id);
    assert_eq!(completed.turn_id, original.turn_id);
    assert_eq!(
        completed
            .messages
            .iter()
            .filter(|message| message.content.starts_with("Runtime recovery:"))
            .count(),
        1
    );
    assert!(response.message.unwrap().content.contains("完成"));
    assert_eq!(waits.len(), 360);
    assert!(
        waits
            .iter()
            .all(|wait| wait.network && wait.delay_ms <= 60_000)
    );
    assert!(
        provider
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.request_id == original.request_id)
    );
}

#[test]
fn recovery_reminder_never_evicts_history_or_exceeds_its_budget() {
    let mut request = super::tests::request();
    let before = request.clone();
    add_recovery_reminder(&mut request, Duration::from_secs(120), 0);
    assert_eq!(request, before);
    add_recovery_reminder(&mut request, Duration::from_secs(120), 1024);
    add_recovery_reminder(&mut request, Duration::from_secs(600), 1024);
    assert_eq!(request.messages.len(), 1);
    assert_eq!(
        request.messages[0].role,
        golutra_agent_llm::ProviderRole::User
    );
}

#[tokio::test(start_paused = true)]
async fn offline_wait_obeys_absolute_deadline_and_never_completes_a_task() {
    let provider = FaultProvider::offline(usize::MAX);
    let session = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .with_deadline(Some(Instant::now() + Duration::from_secs(4 * 3600)));
    let started = Instant::now();
    let error = session
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProviderSessionError::DeadlineExceeded { .. }
    ));
    assert_eq!(started.elapsed(), Duration::from_secs(4 * 3600));
}

#[tokio::test(start_paused = true)]
async fn cancel_during_connection_backoff_is_immediate() {
    let provider = FaultProvider::offline(usize::MAX);
    let cancel = CancellationToken::new();
    let session = ProviderSession::new(&provider, None, ProviderSessionPolicy::default());
    let started = Instant::now();
    let error = session
        .complete(super::tests::request(), &cancel, &mut |event| {
            if matches!(event, ProviderSessionEvent::Recovery(_)) {
                cancel.cancel();
            }
        })
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ProviderSessionError::Provider(ProviderError::Cancelled)
    );
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn partial_text_and_tool_arguments_have_a_durable_retry_boundary() {
    let mut provider = FaultProvider::offline(1);
    provider.preview = true;
    let session = ProviderSession::new(&provider, None, ProviderSessionPolicy::default());
    let mut events = Vec::new();
    let (response, _) = session
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |event| events.push(event),
        )
        .await
        .unwrap();
    assert!(
        response.tool_calls.is_empty(),
        "unfinished tool delta must never become executable"
    );
    let reset = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ProviderSessionEvent::Recovery(ProviderRecovery {
                    reset_stream: true,
                    ..
                })
            )
        })
        .unwrap();
    let final_text = events.iter().position(|event| matches!(event, ProviderSessionEvent::Streamed { event: ProviderStreamEvent::TextDelta { text }, .. } if text.contains("完整"))).unwrap();
    assert!(reset < final_text);
}

#[tokio::test(start_paused = true)]
async fn retry_after_120_seconds_is_not_shortened() {
    let mut provider = FaultProvider::offline(1);
    provider.error = ProviderError::RateLimited {
        message: "busy".into(),
    }
    .with_metadata(ProviderErrorMetadata {
        http_status: Some(429),
        retry_after: Some(Duration::from_secs(120)),
        ..Default::default()
    });
    let started = Instant::now();
    ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(120));
}

#[tokio::test(start_paused = true)]
async fn retry_after_respects_shorter_deadline_even_at_extreme_values() {
    for delay in [
        Duration::from_secs(120),
        Duration::from_millis(u64::MAX),
        Duration::MAX,
    ] {
        let mut provider = capacity_provider(1);
        provider.error = provider.error.with_metadata(ProviderErrorMetadata {
            http_status: Some(503),
            retry_after: Some(delay),
            ..Default::default()
        });
        let started = Instant::now();
        let budget = Duration::from_secs(30);
        let error = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
            .with_deadline(Some(started + budget))
            .complete(
                super::tests::request(),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ProviderSessionError::DeadlineExceeded { .. }
        ));
        assert_eq!(started.elapsed(), budget);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn auth_protocol_and_explicit_client_errors_fail_without_waiting() {
    for error in [
        ProviderError::Malformed {
            message: "stream JSON invalid".into(),
        },
        ProviderError::NotConfigured {
            message: "missing credential".into(),
        },
        ProviderError::Failed {
            message: "connection invalid model".into(),
        }
        .with_metadata(ProviderErrorMetadata {
            http_status: Some(400),
            ..Default::default()
        }),
        ProviderError::ConnectionFailed {
            message: "unauthorized".into(),
        }
        .with_metadata(ProviderErrorMetadata {
            http_status: Some(401),
            ..Default::default()
        }),
    ] {
        let mut provider = FaultProvider::offline(usize::MAX);
        provider.error = error;
        let started = Instant::now();
        assert!(
            ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
                .complete(
                    super::tests::request(),
                    &CancellationToken::new(),
                    &mut |_| {}
                )
                .await
                .is_err()
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn deferred_preview_keeps_main_recovery_and_summary_stays_bounded() {
    use crate::ProviderCall;
    for call in [
        ProviderCall::Main { show_preview: true },
        ProviderCall::Main {
            show_preview: false,
        },
        ProviderCall::Summary,
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let mut provider = FaultProvider::offline(3);
        provider.preview = true;
        let agent = AgentLoop::new(
            provider,
            golutra_agent_context::ContextBuilder::default(),
            golutra_agent_tools::BasicToolExecutor::new(
                golutra_agent_policy::WorkspacePolicy::new(workspace.path()).unwrap(),
            ),
        );
        let (_handle, mut control) = crate::agent_execution_channel(1);
        let mut events = Vec::new();
        let result = agent
            .complete_with_retry(
                super::tests::request(),
                None,
                &mut control,
                &mut |event| events.push(event),
                call,
            )
            .await;
        let main = matches!(call, ProviderCall::Main { .. });
        let preview = matches!(call, ProviderCall::Main { show_preview: true });
        assert_eq!(result.is_ok(), main);
        assert_eq!(
            agent.provider.calls.load(Ordering::SeqCst),
            if main { 4 } else { 3 }
        );
        assert_eq!(
            events
                .iter()
                .any(|event| matches!(event, AgentLoopTraceEvent::ProviderStreamed { .. })),
            preview
        );
        let mut waits = 0;
        for event in events {
            if let AgentLoopTraceEvent::ProviderRecovery { recovery, .. } = event
                && recovery.phase == RecoveryPhase::Waiting
            {
                waits += 1;
                assert_eq!(recovery.network, main);
                assert_eq!(recovery.reset_stream, preview);
            }
        }
        assert_eq!(waits, if main { 3 } else { 2 });
    }
}

#[tokio::test(start_paused = true)]
async fn transport_switch_shares_budget_and_retains_first_and_last_errors() {
    let mut provider = FaultProvider::offline(usize::MAX);
    provider.error = ProviderError::Unavailable {
        message: "stream truncated".into(),
    }
    .with_metadata(ProviderErrorMetadata {
        stream_interrupted: true,
        response_http_status: Some(200),
        ..Default::default()
    });
    let mut events = Vec::new();
    let error = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |event| events.push(event),
        )
        .await
        .unwrap_err();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    let ProviderSessionError::Provider(error) = error else {
        panic!("provider error");
    };
    let attempts = &error.metadata().unwrap().attempts;
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].transport, "streaming");
    assert_eq!(attempts[2].transport, "buffered");
    assert_eq!(attempts[2].attempt, 3);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderSessionEvent::TransportFallback { .. }))
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn zero_retry_budget_disables_transport_switch() {
    let mut provider = FaultProvider::offline(usize::MAX);
    provider.error = ProviderError::Unavailable {
        message: "truncated".into(),
    }
    .with_metadata(ProviderErrorMetadata {
        stream_interrupted: true,
        ..Default::default()
    });
    let policy = ProviderSessionPolicy {
        max_stream_retries: 0,
        max_request_retries: 0,
        ..Default::default()
    };
    assert!(
        ProviderSession::new(&provider, None, policy)
            .complete(
                super::tests::request(),
                &CancellationToken::new(),
                &mut |_| {}
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn attempt_history_is_bounded_and_preserves_the_initial_cause() {
    let mut retries = RetryState::default();
    for index in 1..=20 {
        retries.record_failure(
            &ProviderError::Unavailable {
                message: format!("failure {index}"),
            },
            Duration::from_millis(index),
        );
    }
    let error = retries.with_failures(ProviderError::Unavailable {
        message: "last".into(),
    });
    let attempts = &error.metadata().unwrap().attempts;
    assert_eq!(attempts.len(), 8);
    assert_eq!(attempts[0].attempt, 1);
    assert_eq!(attempts[1].attempt, 14);
    assert_eq!(attempts[7].attempt, 20);
}

#[tokio::test(start_paused = true)]
async fn an_http_failure_never_enters_unbounded_connection_wait() {
    let mut provider = FaultProvider::offline(usize::MAX);
    provider.error = provider.error.with_metadata(ProviderErrorMetadata {
        http_status: Some(503),
        ..Default::default()
    });
    let started = Instant::now();
    let mut events = Vec::new();
    assert!(
        ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
            .complete(
                super::tests::request(),
                &CancellationToken::new(),
                &mut |event| events.push(event)
            )
            .await
            .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderSessionEvent::TransportFallback { .. }))
    );
    assert!(events.iter().all(|event| !matches!(
        event,
        ProviderSessionEvent::Recovery(ProviderRecovery { network: true, .. })
    )));
}

fn http_provider(address: std::net::SocketAddr) -> golutra_agent_llm::OpenAiCompatibleProvider {
    use golutra_agent_llm::*;
    OpenAiCompatibleProvider::from_config(OpenAiCompatibleProviderConfig {
        api_key: "fixture-not-a-secret".into(),
        api_key_env: "FIXTURE_KEY".into(),
        provider_id: "offline-fixture".into(),
        base_url: format!("http://{address}/v1"),
        model_id: "fixture".into(),
        protocol: ProviderProtocol::OpenAiCompatible,
        generation_config: Default::default(),
        custom_headers: Default::default(),
        cache_capabilities: None,
    })
}

async fn serve_response(listener: &tokio::net::TcpListener, complete: bool) {
    let body = if complete {
        "data: {\"choices\":[{\"delta\":{\"content\":\"恢复后的完整中文。\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
    } else {
        "data: {\"choices\":[{\"delta\":{\"content\":\"中断的半句\"},\"finish_reason\":null}]}\n\n"
    };
    serve_provider_reply(listener, 200, "text/event-stream", body).await;
}

async fn serve_provider_reply(
    listener: &tokio::net::TcpListener,
    status: u16,
    content_type: &str,
    body: &str,
) -> serde_json::Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(socket.read_u8().await.unwrap());
        assert!(header.len() < 65536);
    }
    let header = String::from_utf8(header).unwrap();
    let length = header
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap();
    assert!(length < 1024 * 1024);
    let mut request = vec![0; length];
    socket.read_exact(&mut request).await.unwrap();
    assert!(header.starts_with("POST /v1/chat/completions"));
    let retry_header = if status == 429 {
        "Retry-After: 120\r\n"
    } else {
        ""
    };
    socket.write_all(format!("HTTP/1.1 {status} Fixture\r\n{retry_header}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
    // 分段写入包含中文的 UTF-8 流，接收端必须保持事件顺序。
    for chunk in body.as_bytes().chunks(7) {
        socket.write_all(chunk).await.unwrap();
        tokio::task::yield_now().await;
    }
    serde_json::from_slice(&request).unwrap()
}

#[tokio::test]
async fn retry_after_http_429_and_sse_can_cancel_before_second_request() {
    for (status, content_type, body) in [
        (429, "application/json", r#"{"error":{"message":"busy"}}"#),
        (
            200,
            "text/event-stream",
            "data: {\"error\":{\"status\":429,\"headers\":{\"Retry-After\":\"120\"}}}\n\n",
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = http_provider(listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            serve_provider_reply(&listener, status, content_type, body).await;
        });
        let cancellation = CancellationToken::new();
        let result = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
            .with_deadline(Some(Instant::now() + Duration::from_secs(15)))
            .complete(super::tests::request(), &cancellation, &mut |event| {
                if let ProviderSessionEvent::Recovery(recovery) = event {
                    assert_eq!(recovery.phase, RecoveryPhase::Waiting);
                    assert_eq!(recovery.delay_ms, 120_000);
                    assert_eq!(recovery.error_metadata.unwrap().http_status, Some(429));
                    cancellation.cancel();
                }
            })
            .await;
        assert_eq!(
            result.unwrap_err(),
            ProviderSessionError::Provider(ProviderError::Cancelled)
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn real_sse_business_error_followed_by_502_keeps_cause_without_buffered_replay() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = http_provider(listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let initial = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"checking\"},\"finish_reason\":null}]}\n\n",
            "event: error\ndata: {\"error\":{\"type\":\"upstream_error\",\"message\":\"400错误，请稍后再试\",\"request_id\":\"first-cause\"}}\n\n"
        );
        assert_eq!(
            serve_provider_reply(&listener, 200, "text/event-stream", initial).await["stream"],
            true
        );
        for _ in 0..2 {
            assert_eq!(
                serve_provider_reply(
                    &listener,
                    502,
                    "application/json",
                    "{\"error\":{\"message\":\"bad gateway\",\"request_id\":\"last-cause\"}}"
                )
                .await["stream"],
                true
            );
        }
    });
    let mut events = Vec::new();
    let error = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .with_deadline(Some(Instant::now() + Duration::from_secs(15)))
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |event| events.push(event),
        )
        .await
        .unwrap_err();
    let ProviderSessionError::Provider(error) = error else {
        panic!("provider error");
    };
    let metadata = error.metadata().unwrap();
    assert_eq!(metadata.http_status, Some(502));
    assert_eq!(metadata.attempts.len(), 3);
    assert_eq!(metadata.attempts[0].response_http_status, Some(200));
    assert_eq!(metadata.attempts[0].http_status, None);
    assert_eq!(
        metadata.attempts[0].error_type.as_deref(),
        Some("upstream_error")
    );
    assert_eq!(
        metadata.attempts[0].request_id.as_deref(),
        Some("first-cause")
    );
    assert_eq!(
        metadata.attempts[2].request_id.as_deref(),
        Some("last-cause")
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderSessionEvent::TransportFallback { .. }))
    );
    server.await.unwrap();
}

#[tokio::test]
async fn real_http_partial_stream_recovers_without_joining_attempts() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = http_provider(listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        serve_response(&listener, false).await;
        serve_response(&listener, true).await;
    });
    let mut reset_count = 0;
    let result = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .with_deadline(Some(Instant::now() + Duration::from_secs(15)))
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |event| {
                if matches!(
                    event,
                    ProviderSessionEvent::Recovery(ProviderRecovery {
                        reset_stream: true,
                        ..
                    })
                ) {
                    reset_count += 1;
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(reset_count, 1);
    assert_eq!(result.0.message.unwrap().content, "恢复后的完整中文。");
    server.await.unwrap();
}

#[tokio::test]
async fn real_connection_refusal_recovers_after_server_returns() {
    real_offline_recovery(Duration::from_millis(100)).await;
}

async fn real_offline_recovery(outage: Duration) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let provider = http_provider(address);
    let (signal, received) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        received.await.unwrap();
        sleep(outage).await;
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        serve_response(&listener, true).await;
    });
    let mut signal = Some(signal);
    let mut waits = 0;
    let request = super::tests::request();
    let id = request.request_id;
    let started = Instant::now();
    let (response, actual) =
        ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
            .with_deadline(Some(Instant::now() + outage + Duration::from_secs(120)))
            .complete(request, &CancellationToken::new(), &mut |event| {
                if let ProviderSessionEvent::Recovery(recovery) = event
                    && recovery.phase == RecoveryPhase::Waiting
                {
                    assert!(recovery.network);
                    waits += 1;
                    if let Some(signal) = signal.take() {
                        let _ = signal.send(());
                    }
                }
            })
            .await
            .unwrap();
    assert!(waits > 0);
    assert_eq!(actual.request_id, id);
    assert_eq!(response.message.unwrap().content, "恢复后的完整中文。");
    assert!(started.elapsed() >= outage);
    server.await.unwrap();
    eprintln!(
        "real TCP outage recovered: elapsed={}s retries={waits} request={id}",
        started.elapsed().as_secs()
    );
}

#[tokio::test]
#[ignore = "real wall-clock outage soak; set GOLUTRA_AGENT_OUTAGE_SOAK_SECONDS"]
async fn real_connection_outage_soak() {
    let seconds = std::env::var("GOLUTRA_AGENT_OUTAGE_SOAK_SECONDS")
        .ok()
        .map(|value| value.parse::<u64>().expect("soak duration in seconds"))
        .unwrap_or(120);
    real_offline_recovery(Duration::from_secs(seconds)).await;
}

fn capacity_provider(failures: usize) -> FaultProvider {
    let mut provider = FaultProvider::offline(failures);
    provider.error = ProviderError::Unavailable {
        message: "Please try again.".into(),
    }
    .with_metadata(ProviderErrorMetadata {
        capacity_pressure: true,
        ..Default::default()
    });
    provider
}

#[tokio::test(start_paused = true)]
async fn capacity_exhausts_after_two_retries() {
    let provider = capacity_provider(usize::MAX);
    let mut waits = Vec::new();
    let started = Instant::now();
    let result = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |event| {
                if let ProviderSessionEvent::Recovery(recovery) = event
                    && recovery.phase == RecoveryPhase::Waiting
                {
                    waits.push(recovery.delay_ms);
                }
            },
        )
        .await;
    assert!(result.is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert_eq!(waits.len(), 2);
    assert!((5_000..=5_500).contains(&waits[0]));
    assert!((15_000..=16_500).contains(&waits[1]));
    assert_eq!(started.elapsed(), Duration::from_millis(waits.iter().sum()));
}

#[tokio::test(start_paused = true)]
async fn capacity_retry_recovers_same_request_and_resets_preview() {
    let mut provider = capacity_provider(1);
    provider.preview = true;
    let original = super::tests::request();
    let mut resets = Vec::new();
    let (response, actual) =
        ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
            .complete(original.clone(), &CancellationToken::new(), &mut |event| {
                if let ProviderSessionEvent::Recovery(recovery) = event
                    && recovery.phase == RecoveryPhase::Waiting
                {
                    resets.push(recovery.reset_stream);
                }
            })
            .await
            .unwrap();
    assert!(response.message.unwrap().content.contains("完成"));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(resets, [true]);
    assert_eq!(actual.request_id, original.request_id);
    assert_eq!(actual.turn_id, original.turn_id);
}

#[tokio::test(start_paused = true)]
async fn cancel_interrupts_capacity_backoff() {
    let provider = capacity_provider(usize::MAX);
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(1)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let result = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .complete(super::tests::request(), &cancellation, &mut |_| {})
        .await;
    assert!(matches!(
        result,
        Err(ProviderSessionError::Provider(ProviderError::Cancelled))
    ));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn server_delay_overrides_capacity_schedule() {
    let mut provider = capacity_provider(usize::MAX);
    let mut metadata = provider.error.metadata().unwrap().clone();
    metadata.retry_after = Some(Duration::from_secs(7));
    provider.error = provider.error.with_metadata(metadata);
    let started = Instant::now();
    let result = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await;
    assert!(result.is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert_eq!(started.elapsed(), Duration::from_secs(14));
}

#[tokio::test(start_paused = true)]
async fn deadline_interrupts_capacity_backoff_without_an_extra_request() {
    let provider = capacity_provider(usize::MAX);
    let started = Instant::now();
    let error = ProviderSession::new(&provider, None, ProviderSessionPolicy::default())
        .with_deadline(Some(started + Duration::from_secs(3)))
        .complete(
            super::tests::request(),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProviderSessionError::DeadlineExceeded { .. }
    ));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::from_secs(3));
}
