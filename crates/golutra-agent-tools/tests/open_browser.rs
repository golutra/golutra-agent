//! 仅在显式运行时访问本机 Open Browser。测试页和确认页都由回环地址提供。
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use golutra_agent_core::{PolicyDecision, SessionId, ToolCallId, ToolResultStatus};
use golutra_agent_policy::WorkspacePolicy;
use golutra_agent_tools::{ToolRequest, ToolRuntime, model_visible_tool_result};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

async fn call(runtime: &ToolRuntime, method: &str, params: Value) -> TestResult<Value> {
    let group = match method {
        "capabilities" | "getOperation" => Some("activity"),
        "captureVisual" => Some("page"),
        "prepareUpload" | "listUploads" => Some("files"),
        "finishWorkspace" => Some("workspace"),
        _ => None,
    };
    let arguments = json!({"method":method,"params":params});
    let request = ToolRequest {
        tool_call_id: ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: SessionId::new(),
        turn_id: None,
        tool_name: "open_browser".into(),
        arguments: match group {
            Some(name) => json!({"method":name,"params":arguments}),
            None => arguments,
        },
    };
    let policy = runtime.evaluate(&request)?;
    if policy.decision != PolicyDecision::Ask {
        return Err("missing browser approval".into());
    }
    let report = runtime
        .execute_with_policy(request, policy, true, CancellationToken::new())
        .await?;
    let visible = model_visible_tool_result(&report.envelope);
    if report.envelope.status != ToolResultStatus::Ok || !visible.contains(method) {
        return Err(format!("{method} failed: {visible}").into());
    }
    if method == "captureVisual" && report.artifacts.len() != 2 {
        return Err("missing screenshot artifact".into());
    }
    if method == "skill" {
        return Ok(Value::String(visible));
    }
    Ok(serde_json::from_slice(&report.artifact_contents[0].bytes)?)
}

async fn serve(listener: TcpListener, submissions: Arc<AtomicUsize>) {
    while let Ok((stream, _)) = listener.accept().await {
        let submissions = submissions.clone();
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let html = if line.starts_with("GET /confirmed") {
                submissions.fetch_add(1, Ordering::SeqCst);
                "<!doctype html><title>Result</title><p>GolutraConfirmed</p>"
            } else {
                r#"<!doctype html><title>Golutra local test</title>
                <style>body{padding:72px}button{width:240px;height:60px}</style>
                <button onclick="document.querySelector('input').click()">Fixture</button>
                <input hidden type="file" onchange="this.files[0].text().then(t=>document.querySelector('p').textContent=t)">
                <p></p><form action="/confirmed"><button type="submit">GolutraCheck</button></form>"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            stream.write_all(response.as_bytes()).await
        });
    }
}

async fn check_visual(runtime: &ToolRuntime, ids: &Value, probe: &Value) -> TestResult<()> {
    if probe["visual"]["enabled"] == true {
        let screenshot = call(runtime, "captureVisual", ids.clone()).await?;
        if !screenshot["frameId"].is_string() {
            return Err("missing managed page screenshot".into());
        }
    }
    Ok(())
}

async fn check_upload(
    runtime: &ToolRuntime,
    ids: &Value,
    origin: &str,
    probe: &Value,
) -> TestResult<()> {
    let observed = call(runtime, "observe", ids.clone()).await?;
    let picker = observed["elements"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == "Fixture"))
        .ok_or("missing file picker")?;
    // 使用生成的测试字节。网页读取文件内容后才展示预期文本，全程不读取本机文件。
    let prepared = call(
        runtime,
        "prepareUpload",
        json!({
            "workspaceId":ids["workspaceId"], "pageId":ids["pageId"], "origin":origin,
            "documentId":observed["documentId"], "controlGeneration":observed["controlGeneration"],
            "name":"fixture.txt", "mimeType":"text/plain", "data":"R29sdXRyYUZpbGU="
        }),
    )
    .await?;
    let uploads = call(
        runtime,
        "listUploads",
        json!({"workspaceId":ids["workspaceId"]}),
    )
    .await?;
    if !prepared["fileId"].is_string()
        || prepared["origin"] != origin
        || !uploads
            .as_array()
            .is_some_and(|files| files.contains(&prepared))
    {
        return Err("upload not registered on the test origin".into());
    }
    // 在触发选择器前确认本机浏览器已渲染测试页。仅在测试中显式申请这次截图。
    check_visual(runtime, ids, probe).await?;
    let mut params = ids.clone();
    params["operationId"] = json!(ToolCallId::new().to_string());
    // 与浏览器的上传工作流一致，使用触发文件选择器的按钮及其所在文档。
    params["documentId"] = observed["documentId"].clone();
    params["controlGeneration"] = observed["controlGeneration"].clone();
    params["actions"] = json!([
        {"kind":"upload","ref":picker["ref"],"fileId":prepared["fileId"]},
        {"kind":"wait","text":"GolutraFile","timeoutMs":4000}
    ]);
    let mut result = call(runtime, "act", params).await?;
    if matches!(result["state"].as_str(), Some("queued" | "running")) {
        result = call(
            runtime,
            "getOperation",
            json!({
                "workspaceId":ids["workspaceId"],"operationId":result["operationId"],"waitMs":6000
            }),
        )
        .await?;
    }
    let page = call(runtime, "observe", ids.clone()).await?;
    if result["state"] != "completed"
        || !page["text"]
            .as_str()
            .is_some_and(|text| text.contains("GolutraFile"))
    {
        return Err("file was not received by the local page".into());
    }
    Ok(())
}

async fn submit(
    runtime: &ToolRuntime,
    ids: Value,
    origin: &str,
    probe: &Value,
) -> TestResult<Value> {
    check_upload(runtime, &ids, origin, probe).await?;
    let observed = call(runtime, "observe", ids.clone()).await?;
    let button = observed["elements"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|e| e["role"] == "button" && e["name"] == "GolutraCheck")
        })
        .ok_or("missing test button")?;
    let mut params = ids.clone();
    params["operationId"] = json!(ToolCallId::new().to_string());
    params["actions"] = json!([
        {"kind":"press","ref":button["ref"],"key":"Enter"},
        {"kind":"wait","text":"GolutraConfirmed","timeoutMs":4000}
    ]);
    params["waitMs"] = json!(6000);
    params["observeAfter"] = json!("full");
    params["documentId"] = observed["documentId"].clone();
    params["controlGeneration"] = observed["controlGeneration"].clone();
    let action = call(runtime, "act", params).await?;
    if action.get("receipt").unwrap_or(&action)["state"] != "completed" {
        return Err("operation did not complete".into());
    }
    call(runtime, "observe", ids).await
}

#[tokio::test]
#[ignore = "requires an installed Open Browser and opens a local test page"]
async fn installed_browser_submits_once_and_closes_the_test_page() -> TestResult<()> {
    let directory = tempfile::tempdir()?;
    let runtime = ToolRuntime::new(WorkspacePolicy::new(directory.path())?);
    let probe = call(&runtime, "capabilities", json!({"probeBrowser":true})).await?;
    assert_eq!(probe["connection"]["browser"], "ready");
    assert_eq!(probe["runtime"], "native-cdp");
    assert!(
        call(&runtime, "skill", json!({}))
            .await?
            .as_str()
            .unwrap()
            .contains("observe")
    );
    assert_eq!(
        call(&runtime, "schema", json!({"method":"open"})).await?["name"],
        "open"
    );

    let methods = call(&runtime, "schema", json!({})).await?;
    for name in [
        "open",
        "observe",
        "act",
        "workspace",
        "page",
        "files",
        "activity",
    ] {
        assert!(
            methods["methods"]
                .as_array()
                .unwrap()
                .contains(&json!(name))
        );
    }
    let description = call(
        &runtime,
        "files",
        json!({"method":"prepareUpload","describe":true}),
    )
    .await?;
    assert_eq!(description["name"], "prepareUpload");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let submissions = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn(serve(listener, submissions.clone()));
    let opened = call(
        &runtime,
        "open",
        json!({"name":"Golutra local test","url":url}),
    )
    .await?;
    let ids = json!({"workspaceId":opened["workspaceId"],"pageId":opened["pageId"]});
    // 先清理再断言，即便网页操作失败也只关闭本测试创建的任务。
    let result = submit(&runtime, ids, url.trim_end_matches('/'), &probe).await;
    let closed = call(
        &runtime,
        "finishWorkspace",
        json!({
            "workspaceId":opened["workspaceId"],
            "operationId":ToolCallId::new().to_string(),
            "keepPageIds":[]
        }),
    )
    .await?;
    server.abort();
    assert_eq!(closed["closedPageIds"], json!([opened["pageId"]]));
    assert!(
        result?["text"]
            .as_str()
            .is_some_and(|text| text.contains("GolutraConfirmed"))
    );
    assert_eq!(submissions.load(Ordering::SeqCst), 1);
    Ok(())
}
