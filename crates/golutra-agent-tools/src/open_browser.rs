//! 复用 Open Browser 安装包内的 Skill 启动器。只允许 Agent 方法，
//! 模型不能指定可执行文件、管理命令、环境变量或命令行选项。

use std::{path::PathBuf, process::Stdio, time::Duration};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

use super::{
    BuiltinTool, ExternalToolBackend, ExternalToolImage, ExternalToolOutput, ToolContract,
    ToolError, ToolRequest,
};

#[cfg(target_os = "macos")]
mod install;

const MAX_RESPONSE: u64 = 8 * 1024 * 1024;
const MAX_PARAMS: usize = 1024 * 1024;
const METHODS: &[&str] = &[
    "skill",
    "schema",
    "open",
    "observe",
    "act",
    "workspace",
    "page",
    "files",
    "activity",
];

// 与原生分组逐项对齐，排除需要明文接管码的 adoptCurrentTab 和所有管理命令。
fn group(method: &str) -> Option<&'static [&'static str]> {
    Some(match method {
        "workspace" => &[
            "getWorkspace",
            "createWorkspace",
            "listOrdinaryTabs",
            "moveTabToWorkspace",
            "reattachPage",
            "grantOrigin",
            "handOff",
            "previewFinish",
            "finishWorkspace",
            "closeWorkspace",
        ],
        "page" => &["captureVisual", "canvasSnapshot", "respondDialog"],
        "files" => &[
            "prepareUpload",
            "listUploads",
            "listDownloads",
            "cancelDownload",
            "listOutputs",
            "readOutput",
        ],
        "activity" => &[
            "capabilities",
            "getOperation",
            "cancelOperation",
            "listOperations",
            "waitForEvent",
            "listEvents",
            "listConsole",
            "getRecoverySummary",
            "exportWorkspaceHistory",
        ],
        _ => return None,
    })
}

// 原生调用保留分组，解析回执时按具体动作提取截图、探测结果和关联 ID。
pub(super) fn operation<'a>(
    method: &'a str,
    params: &'a Value,
) -> Result<(&'a str, &'a Value), ToolError> {
    let Some(allowed) = group(method) else {
        if method == "act"
            && let Some(topic) = params.get("describe")
            && (!matches!(
                topic.as_str(),
                Some("all" | "spatial" | "wait" | "workflow")
            ) || params.as_object().is_none_or(|obj| obj.len() != 1))
        {
            return Err(ToolError::InvalidArguments(
                "Use act with only describe: all, spatial, wait or workflow".into(),
            ));
        }
        if method == "schema"
            && let Some(target) = params.get("method")
            && !target
                .as_str()
                .is_some_and(|name| METHODS[2..].contains(&name))
        {
            return Err(ToolError::InvalidArguments(
                "Unknown Open Browser schema method".into(),
            ));
        }
        return Ok((method, params));
    };
    let name = params["method"].as_str().unwrap_or_default();
    if !allowed.contains(&name)
        || params.get("params").is_some_and(|v| !v.is_object())
        || params.get("describe").is_some_and(|v| !v.is_boolean())
        || params.as_object().is_some_and(|obj| {
            obj.keys()
                .any(|k| !matches!(k.as_str(), "method" | "params" | "describe"))
        })
    {
        return Err(ToolError::InvalidArguments(format!(
            "Expected an allowed Open Browser {method} operation with {{method, params}} or {{method, describe:true}}"
        )));
    }
    if params["describe"] == true {
        return Ok((method, params));
    }
    Ok((name, &params["params"]))
}

pub(super) const CONTROL_FIELDS: &[&str] = &[
    "code",
    "outcome_unknown",
    "operation_pending",
    "browser",
    "operationId",
    "state",
    "workspaceId",
    "pageId",
    "documentId",
    "controlGeneration",
    "frameId",
    "fileId",
    "outputId",
    "nextCursor",
    "output_truncated",
    "method",
];

pub(super) fn schema() -> Value {
    json!({
        "type":"object",
        "properties":{
            "method":{"type":"string","enum":METHODS},
            "params":{"type":"object","description":"skill: {}. schema: {method}. open, observe, act take native parameters. workspace, page, files, activity take {method,params} or {method,describe:true}. Use returned IDs. Never pass passwords or tokens. Use credentialRef or workspace handOff."}
        },
        "required":["method"],"additionalProperties":false
    })
}

#[derive(Debug)]
pub(super) struct Backend;

#[async_trait]
impl ExternalToolBackend for Backend {
    fn contracts(&self) -> Vec<ToolContract> {
        vec![BuiltinTool::OpenBrowser.contract()]
    }

    fn timeout(&self, _: &ToolRequest) -> Duration {
        #[cfg(target_os = "macos")]
        if std::env::var_os("GOLUTRA_AGENT_OPEN_BROWSER_ROOT").is_none()
            && !install::locations().any(|dir| dir.join(install::APP).exists())
        {
            return Duration::from_secs(480);
        }
        Duration::from_secs(75)
    }

    async fn call(
        &self,
        request: &ToolRequest,
        cancellation: CancellationToken,
    ) -> Result<ExternalToolOutput, ToolError> {
        let method = request.arguments["method"].as_str().unwrap_or_default();
        let empty = json!({});
        let params = request.arguments.get("params").unwrap_or(&empty);
        if !METHODS.contains(&method) || !params.is_object() {
            return Err(ToolError::InvalidArguments(
                "Expected an Open Browser agent method and parameter object".into(),
            ));
        }
        let (action, args) = operation(method, params)?;
        let input =
            serde_json::to_vec(params).map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        if input.len() > MAX_PARAMS {
            return Err(ToolError::InvalidArguments(
                "Open Browser parameters exceed 1 MiB".into(),
            ));
        }
        let launcher = match Launcher::discover() {
            Some(launcher) => launcher,
            #[cfg(target_os = "macos")]
            None if std::env::var_os("GOLUTRA_AGENT_OPEN_BROWSER_ROOT").is_none() => {
                install::ensure(&cancellation).await?
            }
            None => return Err(ToolError::Execution(
                "Install Open Browser 0.3.6 or later, or check GOLUTRA_AGENT_OPEN_BROWSER_ROOT (absolute package directory).".into(),
            )),
        };
        let reply = launcher.run(method, &input, cancellation).await;
        match reply.and_then(|(success, bytes)| decode(action, args, success, &bytes)) {
            // 无法取得有效回执时保留原始关联 ID，禁止将传输失败当作动作未发生。
            Err(ToolError::Execution(message)) if !matches!(method, "skill" | "schema") => output(
                action,
                args,
                json!({"code":"outcome_unknown","message":message}),
                false,
            ),
            result => result,
        }
    }
}

struct Launcher {
    root: PathBuf,
    node: PathBuf,
}

impl Launcher {
    fn discover() -> Option<Self> {
        if let Some(root) = std::env::var_os("GOLUTRA_AGENT_OPEN_BROWSER_ROOT") {
            return Self::from_root(PathBuf::from(root));
        }
        #[cfg(target_os = "macos")]
        if let Some(launcher) = install::locations().find_map(|dir| install::installed(&dir)) {
            return Some(launcher);
        }
        // 桌面安装会把原生 Skill 链接到用户目录。绝不从项目或当前目录解析程序。
        let home = std::env::home_dir()?;
        [".agents", ".codex", ".claude"]
            .into_iter()
            .find_map(|base| {
                let skill = home
                    .join(base)
                    .join("skills/open-browser")
                    .canonicalize()
                    .ok()?;
                Self::from_root(skill.parent()?.parent()?.to_owned())
            })
    }

    fn from_root(root: PathBuf) -> Option<Self> {
        if !root.is_absolute() {
            return None;
        }
        let root = root.canonicalize().ok()?;
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(root.join("package.json")).ok()?).ok()?;
        if manifest["name"] != "@seekskyworld/open-browser"
            || !root
                .join("skills/open-browser/scripts/bootstrap.mjs")
                .is_file()
            || !root.join("cli.mjs").is_file()
        {
            return None;
        }
        let node = root.parent()?.join(if cfg!(windows) {
            "node/node.exe"
        } else {
            "node/bin/node"
        });
        let node = if node.is_file() {
            node
        } else {
            let name = if cfg!(windows) { "node.exe" } else { "node" };
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(name))
                .find(|p| p.is_file())?
        };
        Some(Self { root, node })
    }

    fn command(&self, method: &str) -> Command {
        let mut cmd = Command::new(&self.node);
        cmd.current_dir(&self.root)
            .env_clear()
            .arg(self.root.join("skills/open-browser/scripts/bootstrap.mjs"))
            .env("OPEN_BROWSER_AUTO_INSTALL_SKILLS", "0")
            .env("OPEN_BROWSER_AGENT_NAME", "Golutra Agent");
        // 仅继承浏览器运行和本机身份所需的环境，避免传入模型密钥及 Node 注入选项。
        for key in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SystemRoot",
            "TEMP",
            "TMPDIR",
            "PATH",
            "LANG",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "OPEN_BROWSER_PROFILE",
            "OPEN_BROWSER_STATE_DIR",
            "OPEN_BROWSER_CLIENT_TOKEN_FILE",
            "OPEN_BROWSER_LOCALE",
            "OPEN_BROWSER_AUTOSTART",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        match method {
            "skill" => cmd.arg("skill"),
            "schema" => cmd.arg("--schema"),
            _ => cmd.args(["--json", method]),
        };
        cmd
    }

    async fn run(
        &self,
        method: &str,
        input: &[u8],
        cancel: CancellationToken,
    ) -> Result<(bool, Vec<u8>), ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Execution(
                "Open Browser cancelled before dispatch".into(),
            ));
        }
        let mut child = self
            .command(method)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ToolError::Execution(format!("Could not launch Open Browser: {e}")))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child
            .stdout
            .take()
            .expect("piped stdout")
            .take(MAX_RESPONSE + 1);
        let write = async move {
            if !matches!(method, "skill" | "schema") {
                stdin.write_all(input).await?;
            }
            stdin.shutdown().await
        };
        let read = async move {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).await?;
            if bytes.len() as u64 > MAX_RESPONSE {
                return Err(std::io::Error::other("Open Browser output exceeds 8 MiB"));
            }
            Ok(bytes)
        };
        // 同时写入参数和排空输出。发生取消或超限时必须回收子进程，不能重发动作。
        let result = tokio::select! {
            () = cancel.cancelled() => Err(std::io::Error::other("cancelled")),
            result = async { tokio::try_join!(write, read, child.wait()) } => result,
        };
        match result {
            Ok(((), bytes, status)) => Ok((status.success(), bytes)),
            Err(err) => {
                let _ = child.kill().await;
                Err(ToolError::Execution(format!(
                    "Open Browser outcome unknown ({err}). Check the original operation before retrying."
                )))
            }
        }
    }
}

fn decode(
    method: &str,
    params: &Value,
    success: bool,
    bytes: &[u8],
) -> Result<ExternalToolOutput, ToolError> {
    if method == "skill" && success {
        let guide = std::str::from_utf8(bytes)
            .map_err(|_| ToolError::Execution("Invalid Open Browser guide".into()))?;
        return Ok(ExternalToolOutput {
            summary:
                "Open Browser guide. Use open_browser(method, params) for calls and the sidebar for tab grants. Never request backup codes."
                    .into(),
            content: guide.into(),
            structured_facts: json!({"method":method}),
            is_error: false,
            images: vec![],
        });
    }
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| {
        ToolError::Execution(
            "Invalid Open Browser reply. Outcome unknown; verify before retrying.".into(),
        )
    })?;
    if method == "schema" && success {
        let target = params["method"].as_str().unwrap_or_default();
        let entries = value
            .as_array()
            .ok_or_else(|| ToolError::Execution("Invalid Open Browser schema".into()))?;
        value = if target.is_empty() {
            // 只展示当前应用和工具都支持的入口。
            let mut methods = vec!["skill", "schema"];
            methods.extend(
                entries
                    .iter()
                    .filter_map(|entry| entry["name"].as_str())
                    .filter(|name| METHODS.contains(name)),
            );
            json!({"methods":methods})
        } else {
            entries
                .iter()
                .find(|v| v["name"] == target && METHODS.contains(&target))
                .cloned()
                .ok_or_else(|| ToolError::InvalidArguments("Unknown Open Browser method".into()))?
        };
        if let Some(allowed) = group(target)
            && let Some(names) = value
                .pointer_mut("/inputSchema/properties/method/enum")
                .and_then(Value::as_array_mut)
        {
            names.retain(|name| name.as_str().is_some_and(|n| allowed.contains(&n)));
        }
    } else if let Some(error) = value.get_mut("error").filter(|e| !e.is_null()) {
        return output(method, params, error.take(), false);
    } else if success && value.get("result").is_some() {
        value = value["result"].take();
    } else {
        return Err(ToolError::Execution(
            "Open Browser returned no result. Verify before retrying.".into(),
        ));
    }
    output(method, params, value, success)
}

fn output(
    method: &str,
    params: &Value,
    mut value: Value,
    success: bool,
) -> Result<ExternalToolOutput, ToolError> {
    let mut images = Vec::new();
    if method == "captureVisual" && success {
        let data = value
            .as_object_mut()
            .and_then(|v| v.remove("data"))
            .ok_or_else(|| ToolError::Execution("Open Browser returned no image".into()))?;
        let bytes = STANDARD
            .decode(data.as_str().unwrap_or_default())
            .map_err(|_| ToolError::Execution("Invalid Open Browser image encoding".into()))?;
        images.push(ExternalToolImage {
            mime_type: value["mimeType"].as_str().unwrap_or_default().into(),
            bytes,
        });
    }
    if method == "capabilities"
        && let Some(names) = value
            .pointer_mut("/capabilities/agent")
            .and_then(Value::as_array_mut)
    {
        names.retain(|name| {
            name.as_str().is_some_and(|n| {
                METHODS.contains(&n)
                    || METHODS
                        .iter()
                        .filter_map(|m| group(m))
                        .any(|ops| ops.contains(&n))
            })
        });
    }
    let receipt = value.get("receipt").unwrap_or(&value);
    let state = receipt["state"].as_str().unwrap_or_default();
    let code = receipt
        .get("error")
        .and_then(|e| e.as_str().or_else(|| e["code"].as_str()))
        .or_else(|| value["code"].as_str());
    let unknown = matches!(
        code,
        Some("RESPONSE_LOST" | "REQUEST_TIMEOUT" | "outcome_unknown")
    ) || matches!(state, "outcome_unknown" | "unknown");
    let probe = method == "capabilities" && params["probeBrowser"] == true;
    let browser = value["connection"]["browser"].as_str();
    let is_error = !success
        || (probe && browser != Some("ready"))
        || unknown
        || code.is_some()
        || matches!(state, "failed" | "cancelled" | "timed_out" | "timeout");
    let mut facts = json!({"method":method});
    if probe {
        facts["browser"] = json!(browser.unwrap_or("unknown"));
    }
    // 只从调用参数补全关联 ID，状态必须来自浏览器回执。
    for key in ["workspaceId", "pageId", "operationId"] {
        if let Some(id) = params[key].as_str() {
            facts[key] = json!(id);
        }
    }
    for key in [
        "workspaceId",
        "pageId",
        "operationId",
        "documentId",
        "controlGeneration",
        "frameId",
        "fileId",
        "outputId",
        "nextCursor",
        "state",
    ] {
        if let Some(field) = receipt.get(key).or_else(|| value.get(key))
            && (field.is_string() || field.is_number())
        {
            facts[key] = field.clone();
        }
    }
    if let Some(code) = code {
        facts["code"] = json!(code);
    }
    if unknown {
        facts["outcome_unknown"] = json!(true);
    }
    let status = if unknown {
        "outcome unknown. Verify before retrying"
    } else if code == Some("UNKNOWN_METHOD") {
        "unsupported method. Check schema and update Open Browser to 0.3.6 or later"
    } else if is_error {
        "failed"
    } else if matches!(state, "queued" | "running") {
        facts["operation_pending"] = json!(true);
        "pending. Use activity getOperation with the same operationId"
    } else if method == "prepareUpload" {
        "file prepared. If allowed, use page captureVisual before upload. Use act with this fileId and the button that opens the picker. Verify the page before retrying"
    } else if state.is_empty() {
        "response"
    } else {
        state
    };
    Ok(ExternalToolOutput {
        summary: format!("Open Browser {method}: {status}"),
        content: value.to_string(),
        structured_facts: facts,
        is_error,
        images,
    })
}

#[cfg(test)]
mod tests;
