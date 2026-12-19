use super::*;

#[test]
fn browser_receipts_distinguish_pending_failure_and_unknown_outcome() {
    let params = json!({"operationId":"op","state":"completed","code":"fake","method":"fake"});
    for (state, failed, pending, unknown) in [
        ("completed", false, false, false),
        ("running", false, true, false),
        ("queued", false, true, false),
        ("cancelled", true, false, false),
        ("failed", true, false, false),
        ("outcome_unknown", true, false, true),
    ] {
        let body = json!({"result":{"receipt":{"state":state},"controlGeneration":7}});
        let result = decode("act", &params, true, body.to_string().as_bytes()).unwrap();
        assert_eq!(result.is_error, failed);
        let facts = result.structured_facts;
        assert_eq!(facts["state"], state);
        assert_eq!(facts["controlGeneration"], 7);
        assert_eq!(facts["operationId"], "op");
        assert_eq!(facts["method"], "act");
        assert_eq!(facts["operation_pending"] == true, pending);
        assert_eq!(facts["outcome_unknown"] == true, unknown);
        assert!(facts.get("code").is_none());
    }
    let err = decode(
        "open",
        &params,
        true,
        br#"{"error":{"message":"bad request"}}"#,
    )
    .unwrap();
    assert!(err.is_error);
    assert!(err.structured_facts.get("state").is_none());
    let lost = decode(
        "act",
        &params,
        false,
        br#"{"error":{"code":"RESPONSE_LOST"}}"#,
    )
    .unwrap();
    assert_eq!(lost.structured_facts["outcome_unknown"], true);
    assert!(decode("act", &params, true, b"invalid").is_err());
}

#[test]
fn browser_schema_only_exposes_supported_agent_methods() {
    let schema = br#"[{"name":"open"},{"name":"admin.pair"}]"#;
    let lookup = |name: &str| decode("schema", &json!({"method":name}), true, schema);
    assert_eq!(lookup("open").unwrap().content, r#"{"name":"open"}"#);
    assert!(lookup("admin.pair").is_err());
    let available: Value = serde_json::from_str(&lookup("").unwrap().content).unwrap();
    assert_eq!(available["methods"], json!(["skill", "schema", "open"]));
    assert!(lookup("prepareUpload").is_err());
    assert!(Launcher::from_root(".".into()).is_none());
}

#[test]
fn browser_screenshots_leave_text_context() {
    let body = br#"{"result":{"mimeType":"image/png","data":"iVBORw0KGgo="}}"#;
    let result = decode("captureVisual", &json!({}), true, body).unwrap();
    assert_eq!(result.images[0].bytes, b"\x89PNG\r\n\x1a\n");
    assert!(!result.content.contains("iVBOR"));
}

#[test]
fn browser_probe_requires_ready_even_if_the_cli_succeeded() {
    for state in [json!("ready"), json!("unverified"), Value::Null] {
        let result = output(
            "capabilities",
            &json!({"probeBrowser":true}),
            json!({"connection":{"browser":state,"externalCUA":"unverified"}}),
            true,
        )
        .unwrap();
        assert_eq!(result.is_error, state != "ready");
    }
}

#[test]
fn upload_handles_are_preserved_only_from_browser_results() {
    let params = json!({"workspaceId":"ws","fileId":"fake","outputId":"fake"});
    for (method, key) in [("prepareUpload", "fileId"), ("readOutput", "outputId")] {
        let body = json!({"result":{key:"native"}});
        let result = decode(method, &params, true, body.to_string().as_bytes()).unwrap();
        assert_eq!(result.structured_facts[key], "native");
        assert!(!result.structured_facts.to_string().contains("fake"));
    }
}

#[test]
fn grouped_operations_keep_receipts_and_descriptions_separate() {
    let probe = json!({"method":"capabilities","params":{"probeBrowser":true}});
    let (name, params) = operation("activity", &probe).unwrap();
    let result = decode(
        name,
        params,
        true,
        br#"{"result":{"connection":{"browser":"unverified"}}}"#,
    )
    .unwrap();
    assert!(result.is_error);
    let info = json!({"method":"captureVisual","describe":true});
    let (name, params) = operation("page", &info).unwrap();
    let result = decode(
        name,
        params,
        true,
        br#"{"result":{"name":"captureVisual"}}"#,
    )
    .unwrap();
    assert!(!result.is_error);
    assert!(result.images.is_empty());
    let action = json!({"method":"getOperation","params":{"operationId":"op"}});
    let (name, params) = operation("activity", &action).unwrap();
    let result = decode(name, params, true, br#"{"result":{"state":"running"}}"#).unwrap();
    assert_eq!(result.structured_facts["operationId"], "op");
    assert_eq!(result.structured_facts["operation_pending"], true);
    let unsupported = decode(
        name,
        params,
        false,
        br#"{"error":{"code":"UNKNOWN_METHOD"}}"#,
    )
    .unwrap();
    assert!(unsupported.is_error && unsupported.summary.contains("0.3.6"));
    assert!(operation("act", &json!({"describe":"wait"})).is_ok());
    assert!(operation("act", &json!({"describe":"wait","actions":[]})).is_err());
}

#[test]
fn grouped_schema_does_not_advertise_disallowed_operations() {
    let raw = br#"[{"name":"workspace","inputSchema":{"properties":{"method":{"enum":["getWorkspace","admin","adoptCurrentTab"]}}}}]"#;
    let result = decode("schema", &json!({"method":"workspace"}), true, raw).unwrap();
    let schema: Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(
        schema["inputSchema"]["properties"]["method"]["enum"],
        json!(["getWorkspace"])
    );
}
