use std::time::Duration;

use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

#[test]
fn property_capacity_flags_require_error_context_and_affirmative_values() {
    for pair in [
        ["at", "capacity"],
        ["high", "demand"],
        ["insufficient", "capacity"],
    ] {
        for sep in ["_", "-", " ", "."] {
            let key = pair.join(sep).to_uppercase();
            for value in [
                json!(true),
                json!(1),
                json!("  True "),
                json!("1"),
                json!(false),
                json!(0),
                json!("no"),
                Value::Null,
            ] {
                let expected = matches!(value, Value::Bool(true))
                    || value == 1
                    || value == "  True "
                    || value == "1";
                let flag = json!({(&key):value});
                for container in ["error", "errors", "cause", "details", "metadata", "input"] {
                    let nested = json!({(container):[flag]});
                    assert_eq!(
                        capacity::in_error(&nested),
                        expected && !matches!(container, "metadata" | "input"),
                        "{nested}"
                    );
                }
            }
        }
    }
}

#[test]
fn property_cache_read_is_conserved_or_unknown() {
    for total in [0, 1, 17, 100, u64::MAX] {
        for cached in [None, Some(0), Some(1), Some(total), Some(u64::MAX)] {
            for group in ["prompt_tokens_details", "input_tokens_details"] {
                let value = json!({"input_tokens":total,(group):{"cached_tokens":cached}});
                let usage = provider_usage_from_openai_value(value).normalize();
                assert_eq!(usage.cache_read_tokens, cached);
                assert_eq!(
                    usage.input_tokens_non_cached,
                    cached.and_then(|n| total.checked_sub(n))
                );
                assert_eq!(usage.cache_write_tokens, None);
            }
        }
    }
}

#[test]
fn typed_request_error_takes_precedence_over_transient_words_in_its_message() {
    let error = provider_error_from_value(
        &json!({"error": {
            "type":"invalid_request_error", "message":"invalid upstream stream parameter",
        }}),
        Some(200),
        &Default::default(),
    );
    assert_eq!(error.metadata().unwrap().http_status, None);
    assert!(!error.metadata().unwrap().stream_interrupted);
    assert!(
        matches!(error, ProviderError::WithMetadata { error, .. } if matches!(*error, ProviderError::Failed { .. }))
    );
}

#[tokio::test]
async fn mock_provider_can_emit_a_deterministic_failure() {
    let provider = MockProvider::failure("forced failure");
    let error = provider
        .complete(ProviderRequest {
            request_id: ProviderRequestId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            session_id: None,
            cache_scope: None,
            provider_id: "mock".to_owned(),
            model_id: "mock".to_owned(),
            messages: Vec::new(),
            tools: Vec::new(),
            cache_policy: Default::default(),
            max_output_tokens: None,
        })
        .await
        .expect_err("mock failure");

    assert_eq!(
        error,
        ProviderError::Failed {
            message: "forced failure".to_owned()
        }
    );
}

#[tokio::test]
async fn mock_provider_returns_text_response() {
    let provider = MockProvider::text_response("done");
    let response = provider.complete(request()).await.expect("response");

    assert_eq!(response.finish_reason, ProviderFinishReason::Stop);
    assert_eq!(response.message.expect("message").content, "done");
    assert_eq!(response.usage.total_tokens, Some(160));
}

#[tokio::test]
async fn configured_mock_provider_probe_reports_ready() {
    let result = ConfiguredProvider::probe_from_reader(|key| {
        (key == GOLUTRA_AGENT_PROVIDER_PROTOCOL).then(|| "mock".to_owned())
    })
    .await
    .expect("mock probe");

    assert_eq!(result.provider_id, "mock");
    assert_eq!(result.protocol, "in_memory");
    assert_eq!(result.model_available, Some(true));
    assert_eq!(result.discovered_models, vec!["mock-model"]);
}

#[tokio::test]
async fn unconfigured_provider_probe_matches_default_mock_resolution() {
    let result = ConfiguredProvider::probe_from_reader(|_| None)
        .await
        .expect("default mock probe");

    assert_eq!(result.provider_id, "mock");
    assert_eq!(result.protocol, "in_memory");
    assert_eq!(result.model_available, Some(true));
}

#[tokio::test]
async fn provider_response_rejects_oversized_content_length_before_buffering() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("request");
        socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 16777217\r\nconnection: close\r\n\r\n",
                )
                .await
                .expect("response");
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
        .get(format!("http://{address}"))
        .send()
        .await
        .expect("HTTP response");

    let error = response_json_or_error(response)
        .await
        .expect_err("oversized response must be rejected");

    assert!(matches!(error, ProviderError::Malformed { .. }));
}

#[tokio::test]
async fn truncated_provider_response_body_is_retryable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("request");
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 128\r\nconnection: close\r\n\r\n{\"choices\":[]}",
            )
            .await
            .expect("truncated response");
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
        .get(format!("http://{address}"))
        .send()
        .await
        .expect("HTTP response headers");

    let error = response_json_or_error(response)
        .await
        .expect_err("truncated body must remain retryable");

    assert!(
        matches!(error, ProviderError::Unavailable { .. }),
        "{error:?}"
    );
}

#[test]
fn only_loopback_provider_endpoints_bypass_the_proxy() {
    for endpoint in [
        "http://127.0.0.1:8000",
        "http://127.0.0.2",
        "https://localhost/v1",
        "http://[::1]:8000",
    ] {
        assert!(endpoint_is_loopback(endpoint), "{endpoint}");
    }
    for endpoint in [
        "https://api.example.com",
        "http://192.168.1.1",
        "http://localhost.example.com",
        "http://[2001:db8::1]",
        "invalid",
    ] {
        assert!(!endpoint_is_loopback(endpoint), "{endpoint}");
    }
}

#[tokio::test]
async fn provider_request_transport_failure_is_retryable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    drop(listener);

    let error = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
        .get(format!("http://{address}"))
        .send()
        .await
        .expect_err("closed listener must reject the request");

    assert!(matches!(
        provider_transport_error(error),
        ProviderError::ConnectionFailed { .. }
    ));
}

#[tokio::test]
async fn mock_provider_returns_tool_call() {
    let provider = MockProvider::tool_call("read_file", json!({"path": "README.md"}));
    let response = provider.complete(request()).await.expect("response");

    assert_eq!(response.finish_reason, ProviderFinishReason::ToolCalls);
    assert_eq!(response.tool_calls[0].tool_name, "read_file");
}

#[tokio::test]
async fn mock_provider_does_not_finish_a_new_task_for_replayed_tool_history() {
    let provider = MockProvider::tool_call("read_file", json!({"path": "README.md"}));
    let previous = provider
        .complete(request())
        .await
        .expect("previous task response");
    assert_eq!(previous.finish_reason, ProviderFinishReason::ToolCalls);
    let mut request = request();
    request.messages = vec![
        ProviderMessage {
            role: ProviderRole::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: vec![ProviderToolCall {
                tool_call_id: "old-call".to_owned(),
                tool_name: "read_file".to_owned(),
                arguments: json!({"path": "old.txt"}),
            }],
            metadata: Default::default(),
        },
        ProviderMessage {
            role: ProviderRole::Tool,
            content: json!({"summary": "old result"}).to_string(),
            tool_call_id: Some("old-call".to_owned()),
            tool_name: Some("read_file".to_owned()),
            tool_calls: Vec::new(),
            metadata: Default::default(),
        },
        ProviderMessage {
            role: ProviderRole::User,
            content: "new task".to_owned(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: Default::default(),
        },
    ];

    let response = provider.complete(request).await.expect("response");

    assert_eq!(response.finish_reason, ProviderFinishReason::ToolCalls);
    assert_eq!(response.tool_calls[0].tool_name, "read_file");
}

#[tokio::test]
async fn mock_provider_finishes_after_the_current_task_tool_result() {
    let provider = MockProvider::tool_call("read_file", json!({"path": "README.md"}));
    let mut request = request();
    request.messages.push(ProviderMessage {
        role: ProviderRole::Tool,
        content: json!({"summary": "current result"}).to_string(),
        tool_call_id: Some("mock-tool-call".to_owned()),
        tool_name: Some("read_file".to_owned()),
        tool_calls: Vec::new(),
        metadata: Default::default(),
    });

    let response = provider.complete(request).await.expect("response");

    assert_eq!(response.finish_reason, ProviderFinishReason::Stop);
    assert_eq!(
        response.message.expect("completion").content,
        "Completed: current result"
    );
}

#[test]
fn openai_tool_parameters_come_from_the_runtime_tool_contract() {
    let input_schema = json!({
        "type": "object",
        "properties": {
            "custom": {
                "type": "integer",
                "minimum": 1,
                "maximum": 10,
                "description": "runtime-only bound"
            },
            "description": {"type": "string", "maxLength": 32}
        },
        "required": ["custom"],
        "additionalProperties": false,
        "oneOf": [
            {"type": "object", "properties": {"custom": {"type": "integer"}}},
            {"type": "null"}
        ]
    });
    let contract = ToolContract {
        tool_name: "custom_tool".to_owned(),
        input_schema: input_schema.clone(),
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "not_required".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "none".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    };

    let schema = openai_tool_schema(&contract);

    let parameters = &schema["function"]["parameters"];
    assert_eq!(parameters["type"], "object");
    assert_eq!(parameters["required"], json!(["custom"]));
    assert_eq!(parameters["additionalProperties"], false);
    assert!(parameters["properties"]["custom"].get("minimum").is_none());
    assert!(parameters["properties"]["custom"].get("maximum").is_none());
    assert_eq!(
        parameters["properties"]["custom"]["description"],
        "runtime-only bound"
    );
    assert_eq!(parameters["properties"]["description"]["type"], "string");
    assert!(
        parameters["properties"]["description"]
            .get("maxLength")
            .is_none()
    );
    assert_eq!(parameters["oneOf"][0]["type"], "object");
    assert_eq!(parameters["oneOf"][1]["type"], "null");
}

#[test]
fn shell_provider_description_explains_parallel_dispatch_and_continuation() {
    let description = provider_tool_description("shell");

    assert!(!description.contains("argv"));
    assert!(description.contains("command"));
    assert!(description.contains("bash -lc"));
    assert!(description.contains("heredoc"));
    assert!(description.contains("timeout_ms"));
    assert!(description.contains("background"));
    assert!(description.contains("independent background=true calls"));
    assert!(description.contains("one response for parallel execution"));
    assert!(description.contains("sequence dependent commands"));
    assert!(description.contains("shell_session"));
    assert!(description.contains("yield_time_ms"));
    assert!(description.len() < 256);
}

#[test]
fn provider_tool_descriptions_own_file_and_question_usage_details() {
    let write_file = provider_tool_description("write_file");
    assert!(write_file.contains("Create a new UTF-8 file"));
    assert!(write_file.contains("completely rewrite"));

    let read_file = provider_tool_description("read_file");
    assert!(read_file.contains("offset/limit"));
    assert!(read_file.contains("next_offset"));
    let edit_file = provider_tool_description("edit_file");
    assert!(edit_file.contains("non-overlapping"));
    assert!(edit_file.contains("edits[]"));

    let apply_patch = provider_tool_description("apply_patch");
    assert!(apply_patch.contains("Atomically"));
    assert!(apply_patch.contains("unified"));
    assert!(apply_patch.contains("Begin/Update/Add/Delete"));
    assert!(apply_patch.contains("related multi-file"));

    let ask_user = provider_tool_description("ask_user");
    assert!(ask_user.contains("consequential decision"));
    assert!(ask_user.contains("cannot be resolved safely"));

    assert_ne!(
        provider_tool_description("apply_patch"),
        "Golutra workspace tool."
    );
    let subagent = provider_tool_description("subagent");
    assert!(subagent.contains("run_in_background"));
    assert!(subagent.contains("Children cannot delegate"));
    assert!(subagent.contains("child_session_ids"));
    assert!(subagent.contains("omit it on spawn"));
    assert!(provider_tool_description("shell_session").contains("process_id"));
    assert!(provider_tool_description("shell_session").contains("cursor"));
    assert_ne!(
        provider_tool_description("process_list"),
        "Golutra workspace tool."
    );
    assert_ne!(
        provider_tool_description("process_poll"),
        "Golutra workspace tool."
    );
    assert_ne!(
        provider_tool_description("process_write"),
        "Golutra workspace tool."
    );
    assert_ne!(
        provider_tool_description("process_terminate"),
        "Golutra workspace tool."
    );
    assert_ne!(
        provider_tool_description("process_reconnect"),
        "Golutra workspace tool."
    );
}

#[test]
fn provider_surface_descriptions_are_bounded_without_dropping_capability_terms() {
    let required_terms = [
        ("read_file", &["offset/limit", "next_offset"][..]),
        ("write_file", &["new UTF-8 file", "completely rewrite"][..]),
        ("edit_file", &["edits[]", "non-overlapping"][..]),
        (
            "apply_patch",
            &[
                "Atomically",
                "unified",
                "Begin/Update/Add/Delete",
                "multi-file",
            ][..],
        ),
        ("shell", &["command", "heredoc", "background"][..]),
        (
            "shell_session",
            &[
                "process_id",
                "cursor",
                "output_has_more",
                "different processes",
                "Parallel",
                "sequence same-process calls",
                "only as needed",
                "not running",
            ][..],
        ),
        (
            "subagent",
            &[
                "run_in_background",
                "child_session_ids",
                "Children cannot delegate",
            ][..],
        ),
    ];
    for (tool_name, terms) in required_terms {
        let description = provider_tool_description(tool_name);
        assert!(!description.is_empty());
        assert!(
            description.len() < 256,
            "{tool_name} description grew unexpectedly"
        );
        for term in terms {
            assert!(
                description.contains(term),
                "{tool_name} description lost `{term}`"
            );
        }
    }
}

#[test]
fn multi_edit_schema_keeps_all_replacements_required_for_strict_requests() {
    let contract = golutra_agent_core::ToolContract {
        tool_name: "edit_file".to_owned(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string"},
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "old_text": {"type": "string"},
                            "new_text": {"type": "string"}
                        },
                        "required": ["old_text", "new_text"]
                    }
                }
            },
            "required": ["path", "edits"]
        }),
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::File,
        idempotency_key_policy: "required_for_retry".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "no_implicit_retry_for_side_effects".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    };
    let request = ProviderRequest {
        request_id: ProviderRequestId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        session_id: None,
        cache_scope: None,
        provider_id: "openai-responses".to_owned(),
        model_id: "gpt-test".to_owned(),
        messages: vec![ProviderMessage {
            role: ProviderRole::User,
            content: "edit two locations".to_owned(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: Default::default(),
        }],
        tools: vec![contract],
        cache_policy: PromptCachePolicy::None,
        max_output_tokens: None,
    };

    let chat_request =
        crate::genai_adapter::genai_chat_request(&request, ProviderProtocol::OpenAiResponses)
            .expect("genai request");
    let tool = &chat_request.tools.expect("tool list")[0];
    assert_eq!(tool.strict, Some(true));
    let schema = tool.schema.as_ref().expect("schema");
    assert_eq!(
        schema["properties"]["edits"]["items"]["required"],
        json!(["old_text", "new_text"])
    );
}

#[test]
fn provider_schema_projection_keeps_strict_structure_and_nested_combinators() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "items": {
                "type": "array",
                "minItems": 1,
                "maxItems": 4,
                "items": {
                    "type": "string",
                    "pattern": "^[a-z]+$"
                }
            }
        },
        "required": ["items"],
        "anyOf": [
            {"type": "object", "additionalProperties": false},
            {"type": "null"}
        ],
        "allOf": [{"type": "object", "properties": {"items": {"type": "array"}}}]
    });

    let projected = provider_tool_schema_projection(&schema);
    assert_eq!(projected["additionalProperties"], false);
    assert_eq!(projected["required"], json!(["items"]));
    assert!(projected["properties"]["items"].get("minItems").is_none());
    assert!(projected["properties"]["items"].get("maxItems").is_none());
    assert!(
        projected["properties"]["items"]["items"]
            .get("pattern")
            .is_none()
    );
    assert_eq!(projected["anyOf"][0]["additionalProperties"], false);
    assert_eq!(
        projected["allOf"][0]["properties"]["items"]["type"],
        "array"
    );
}

#[test]
fn provider_schema_projection_keeps_compact_parameter_semantics() {
    let schema = json!({
        "type": "object",
        "description": "  Use   this parameter for a bounded operation.  ",
        "properties": {
            "command": {
                "type": "string",
                "description": "  A command with   important shell semantics.  ",
                "maxLength": 64
            }
        }
    });

    let projected = provider_tool_schema_projection(&schema);
    assert_eq!(
        projected["description"],
        "Use this parameter for a bounded operation."
    );
    assert_eq!(
        projected["properties"]["command"]["description"],
        "A command with important shell semantics."
    );

    let long_description = "x ".repeat(400);
    let bounded = provider_tool_schema_projection(&json!({
        "type": "string",
        "description": long_description
    }));
    assert_eq!(
        bounded["description"]
            .as_str()
            .expect("description")
            .chars()
            .count(),
        512
    );
}

#[test]
fn openai_tool_call_requires_a_non_empty_provider_id() {
    let error = provider_tool_call_from_openai(&json!({
        "function": {
            "name": "read_file",
            "arguments": "{\"path\":\"README.md\"}"
        }
    }))
    .expect_err("missing tool call id");

    assert!(matches!(error, ProviderError::Malformed { .. }));
    assert!(error.to_string().contains("non-empty id"));
}

#[test]
fn openai_tool_call_requires_a_non_empty_function_name() {
    let error = provider_tool_call_from_openai(&json!({
        "id": "call-1",
        "function": {
            "name": "",
            "arguments": "{}"
        }
    }))
    .expect_err("empty tool name");

    assert!(matches!(error, ProviderError::Malformed { .. }));
    assert!(error.to_string().contains("non-empty name"));
}

#[test]
fn openai_response_rejects_oversized_event_fields() {
    let oversized_message = json!({
        "choices": [{
            "message": {"content": "x".repeat(MAX_PROVIDER_MESSAGE_BYTES + 1)},
            "finish_reason": "stop"
        }]
    });
    let error = provider_response_from_openai(oversized_message, TaskId::new(), TurnId::new())
        .expect_err("oversized assistant message");
    assert!(error.to_string().contains("assistant message exceeds"));

    let error = provider_tool_call_from_openai(&json!({
        "id": "call-1",
        "function": {
            "name": "x".repeat(MAX_PROVIDER_TOOL_NAME_BYTES + 1),
            "arguments": "{}"
        }
    }))
    .expect_err("oversized tool name");
    assert!(error.to_string().contains("tool name exceeds"));
}

#[test]
fn configured_provider_resolves_native_anthropic_adapter() {
    let provider = ConfiguredProvider::resolve_from_reader(
        MockProvider::text_response("mock"),
        |key| match key {
            GOLUTRA_AGENT_PROVIDER_PROTOCOL => Some("anthropic".to_owned()),
            ANTHROPIC_API_KEY => Some("anthropic-key".to_owned()),
            ANTHROPIC_MODEL => Some("claude-test".to_owned()),
            _ => None,
        },
    )
    .expect("native provider");

    assert!(matches!(provider, ConfiguredProvider::Anthropic(_)));
    assert_eq!(provider.contract().native_protocol, "anthropic_messages");
    assert!(!provider.contract().golden_fixture_refs.is_empty());
}

#[test]
fn model_catalog_routes_to_first_enabled_provider() {
    let catalog = ModelCatalog::p1_default();
    let route = catalog.route_default().expect("route");

    assert_eq!(route.provider_id, "mock");
    assert!(catalog.capability("mock", "mock-model").is_some());
    assert!(
        catalog
            .providers
            .iter()
            .any(|provider| provider.protocol == ProviderProtocol::Anthropic)
    );
    assert!(
        catalog
            .providers
            .iter()
            .any(|provider| provider.protocol == ProviderProtocol::Gemini)
    );
}

#[test]
fn openai_model_metadata_updates_dynamic_capabilities() {
    let capabilities = openai_capabilities_from_models(
        &json!({
            "data": [{
                "id": "model-test",
                "context_length": 262_144,
                "max_output_tokens": 16_384,
                "supported_parameters": [
                    "stream",
                    "tools",
                    "response_format",
                    "reasoning_effort"
                ],
                "architecture": {"input_modalities": ["text", "image"]}
            }]
        }),
        "model-test",
    );

    assert_eq!(capabilities.source, ProviderCapabilitySource::Discovered);
    assert!(capabilities.supports_streaming);
    assert!(capabilities.supports_tools);
    assert!(capabilities.supports_json_schema);
    assert!(capabilities.supports_reasoning);
    assert!(capabilities.supports_vision);
    assert_eq!(capabilities.context_window, Some(262_144));
    assert_eq!(capabilities.max_output_tokens, Some(16_384));
}

#[test]
fn provider_protocol_parses_qwen_style_aliases() {
    assert_eq!(
        ProviderProtocol::from_config_value("anthropic"),
        Some(ProviderProtocol::Anthropic)
    );
    assert_eq!(
        ProviderProtocol::from_config_value("openai_compatible"),
        Some(ProviderProtocol::OpenAiCompatible)
    );
    assert_eq!(
        ProviderProtocol::from_config_value("vertex_ai"),
        Some(ProviderProtocol::VertexAi)
    );
}

#[test]
fn provider_protocol_serializes_stable_wire_ids() {
    assert_eq!(
        serde_json::to_value(ProviderProtocol::OpenAiCompatible).expect("json"),
        json!("openai-compatible")
    );
    assert_eq!(
        serde_json::to_value(ProviderProtocol::VertexAi).expect("json"),
        json!("vertex-ai")
    );
}

#[test]
fn provider_protocol_selection_accepts_mode_and_protocol() {
    let from_mode = selected_protocol_from_reader(&|key| match key {
        GOLUTRA_AGENT_PROVIDER_MODE => Some("live".to_owned()),
        _ => None,
    });
    let from_protocol = selected_protocol_from_reader(&|key| match key {
        GOLUTRA_AGENT_PROVIDER_PROTOCOL => Some("openai-compatible".to_owned()),
        GOLUTRA_AGENT_PROVIDER_MODE => Some("mock".to_owned()),
        _ => None,
    });

    assert_eq!(from_mode, Some(ProviderProtocol::OpenAiCompatible));
    assert_eq!(from_protocol, Some(ProviderProtocol::OpenAiCompatible));
}

#[test]
fn provider_protocol_catalog_includes_registered_protocols() {
    let protocols = provider_protocol_catalog()
        .into_iter()
        .map(|spec| spec.protocol)
        .collect::<Vec<_>>();

    assert_eq!(
        protocols,
        vec![
            ProviderProtocol::OpenAiCompatible,
            ProviderProtocol::OpenAiResponses,
            ProviderProtocol::Anthropic,
            ProviderProtocol::Gemini,
            ProviderProtocol::VertexAi,
            ProviderProtocol::Genai,
            ProviderProtocol::Mock,
        ]
    );
}

#[test]
fn native_protocol_redacted_config_reports_missing_fields() {
    let config = redacted_native_from_reader(ProviderProtocol::Anthropic, &|_| None);

    assert_eq!(config.protocol, ProviderProtocol::Anthropic);
    assert!(config.supported);
    assert_eq!(config.status, "missing_env");
    assert!(
        config
            .missing_env
            .iter()
            .any(|value| value.contains(ANTHROPIC_API_KEY))
    );
}

#[test]
fn native_protocol_redacted_config_prefers_configured_custom_api_key_env() {
    let config = ConfiguredProvider::redacted_from_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_PROTOCOL => Some("anthropic".to_owned()),
        GOLUTRA_AGENT_PROVIDER_API_KEY_ENV => {
            Some("GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST".to_owned())
        }
        "GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST" => Some("custom-key".to_owned()),
        ANTHROPIC_API_KEY => Some("generic-key".to_owned()),
        ANTHROPIC_MODEL => Some("claude-sonnet-4".to_owned()),
        _ => None,
    })
    .expect("config");

    assert_eq!(config.protocol, ProviderProtocol::Anthropic);
    assert_eq!(
        config.api_key_env.as_deref(),
        Some("GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST")
    );
    assert!(config.api_key_configured);
}

#[test]
fn openai_base_url_accepts_bare_host() {
    assert_eq!(
        normalize_openai_base_url("api.golutra.cn"),
        "https://api.golutra.cn/v1"
    );
    assert_eq!(
        normalize_openai_base_url("https://api.golutra.cn/v1/"),
        "https://api.golutra.cn/v1"
    );
}

#[test]
fn provider_base_url_defaults_and_full_endpoints_are_idempotent() {
    for (protocol, version, operation) in [
        (ProviderProtocol::OpenAiCompatible, "v1", "chat/completions"),
        (ProviderProtocol::OpenAiResponses, "v1", "responses"),
        (ProviderProtocol::Anthropic, "v1", "messages"),
        (
            ProviderProtocol::Gemini,
            "v1beta",
            "models/gemini-test:generateContent",
        ),
    ] {
        for (input, expected) in [
            (
                "api.example.com".to_owned(),
                format!("https://api.example.com/{version}"),
            ),
            (
                " https://api.example.com/ ".to_owned(),
                format!("https://api.example.com/{version}"),
            ),
            (
                "HTTP://localhost:8080/".to_owned(),
                format!("http://localhost:8080/{version}"),
            ),
            (
                "http://[::1]:8080".to_owned(),
                format!("http://[::1]:8080/{version}"),
            ),
            (
                format!("https://api.example.com/{version}/{operation}/"),
                format!("https://api.example.com/{version}"),
            ),
            (
                "https://api.example.com/proxy/Custom/v2/".to_owned(),
                "https://api.example.com/proxy/Custom/v2".to_owned(),
            ),
            (
                format!("https://api.example.com/proxy/v2/{operation}"),
                "https://api.example.com/proxy/v2".to_owned(),
            ),
        ] {
            let normalized = validate_provider_base_url(protocol, &input).expect("valid URL");
            assert_eq!(normalized, expected, "{protocol:?}: {input}");
            assert_eq!(
                validate_provider_base_url(protocol, &normalized).unwrap(),
                normalized
            );
        }
    }
    assert_eq!(
        validate_provider_base_url(
            ProviderProtocol::OpenAiResponses,
            "https://chatgpt.com/backend-api/codex/responses"
        )
        .unwrap(),
        "https://chatgpt.com/backend-api/codex"
    );
    assert_eq!(
        validate_provider_base_url(
            ProviderProtocol::Gemini,
            "https://api.example.com/v1/models/gemini-test:streamGenerateContent"
        )
        .unwrap(),
        "https://api.example.com/v1"
    );
    assert_eq!(
        validate_provider_base_url(
            ProviderProtocol::VertexAi,
            "https://region-aiplatform.googleapis.com/v1/projects/test/locations/global/"
        )
        .unwrap(),
        "https://region-aiplatform.googleapis.com/v1/projects/test/locations/global"
    );
    assert!(validate_provider_base_url(ProviderProtocol::VertexAi, "https://example.com").is_err());
    for (model, version) in [
        ("claude-test", "v1"),
        ("gpt-test", "v1"),
        ("gemini-test", "v1beta"),
        ("deepseek-chat", "v1"),
    ] {
        assert_eq!(
            validate_provider_base_url_for_model(
                ProviderProtocol::Genai,
                "https://api.example.com",
                model
            )
            .unwrap(),
            format!("https://api.example.com/{version}")
        );
    }
}

#[test]
fn provider_base_url_rejects_unsafe_components_for_every_protocol() {
    for protocol in [
        ProviderProtocol::OpenAiCompatible,
        ProviderProtocol::OpenAiResponses,
        ProviderProtocol::Anthropic,
        ProviderProtocol::Gemini,
        ProviderProtocol::VertexAi,
        ProviderProtocol::Genai,
    ] {
        for invalid in [
            "",
            "file:///tmp/provider",
            "https:///v1",
            "https:",
            "http:/example.com",
            "https://user:secret@example.com/v1",
            "https://example.com/v1?key=secret",
            "https://example.com/v1#fragment",
        ] {
            assert!(
                validate_provider_base_url(protocol, invalid).is_err(),
                "{protocol:?}: {invalid}"
            );
        }
    }
}

#[test]
fn openai_base_url_validation_rejects_missing_hosts_and_unsafe_components() {
    for invalid in [
        "",
        "file:///tmp/provider",
        "https://user:secret@api.example.com/v1",
        "https://api.example.com/v1?token=secret",
        "https://api.example.com/v1#fragment",
    ] {
        assert!(
            validate_openai_base_url(invalid).is_err(),
            "{invalid} must be rejected"
        );
    }
    assert_eq!(
        validate_openai_base_url("api.golutra.cn").expect("bare host"),
        "https://api.golutra.cn/v1"
    );
}

#[test]
fn openai_config_reads_golutra_env_first() {
    let config = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_API_KEY => Some("golutra-agent-key".to_owned()),
        OPENAI_API_KEY => Some("openai-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_MODEL => Some("golutra-agent-model".to_owned()),
        GOLUTRA_AGENT_PROVIDER_BASE_URL => Some("api.golutra.cn".to_owned()),
        _ => None,
    })
    .expect("config");

    assert_eq!(config.api_key, "golutra-agent-key");
    assert_eq!(config.api_key_env, GOLUTRA_AGENT_PROVIDER_API_KEY);
    assert_eq!(config.model_id, "golutra-agent-model");
    assert_eq!(config.base_url, "https://api.golutra.cn/v1");
    assert_eq!(config.protocol, ProviderProtocol::OpenAiCompatible);
}

#[test]
fn openai_config_falls_back_to_openai_env_names() {
    let config = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        OPENAI_API_KEY => Some("openai-key".to_owned()),
        OPENAI_MODEL => Some("gpt-test".to_owned()),
        OPENAI_BASE_URL => Some("http://localhost:11434/v1".to_owned()),
        _ => None,
    })
    .expect("config");

    assert_eq!(config.api_key_env, OPENAI_API_KEY);
    assert_eq!(config.model_id, "gpt-test");
    assert_eq!(config.base_url, "http://localhost:11434/v1");
    assert_eq!(config.protocol, ProviderProtocol::OpenAiCompatible);
}

#[test]
fn openai_config_prefers_configured_custom_api_key_env() {
    let config = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_API_KEY_ENV => {
            Some("GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST".to_owned())
        }
        "GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST" => Some("custom-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_API_KEY => Some("generic-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_MODEL => Some("gpt-5.5".to_owned()),
        GOLUTRA_AGENT_PROVIDER_BASE_URL => Some("https://api.example.com/v1".to_owned()),
        _ => None,
    })
    .expect("config");

    assert_eq!(config.api_key, "custom-key");
    assert_eq!(
        config.api_key_env,
        "GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST"
    );
}

#[test]
fn extended_reasoning_efforts_round_trip_and_preserve_openai_wire_values() {
    for (effort, wire) in [
        (ProviderReasoningEffort::Max, "max"),
        (ProviderReasoningEffort::Ultra, "ultra"),
    ] {
        let config: ProviderGenerationConfig =
            serde_json::from_value(json!({"reasoning_effort":wire})).unwrap();
        assert_eq!(config.reasoning_effort, Some(effort));
        assert_eq!(
            serde_json::to_value(&config).unwrap()["reasoning_effort"],
            wire
        );
        let mut body = json!({"messages": []});
        apply_generation_config_to_openai_body(&mut body, &config);
        assert_eq!(body["reasoning_effort"], wire);
    }
}

#[test]
fn openai_config_reads_generation_config_and_applies_request_body() {
    let config = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_API_KEY => Some("golutra-agent-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_MODEL => Some("gpt-5.5".to_owned()),
        GOLUTRA_AGENT_PROVIDER_BASE_URL => Some("api.golutra.cn".to_owned()),
        GOLUTRA_AGENT_PROVIDER_GENERATION_CONFIG => Some(
            json!({
                "enable_thinking": true,
                "reasoning_effort": "high",
                "context_window_size": 128000,
                "max_tokens": 512
            })
            .to_string(),
        ),
        _ => None,
    })
    .expect("config");
    let mut body = json!({"model": "gpt-5.5", "messages": []});

    apply_generation_config_to_openai_body(&mut body, &config.generation_config);

    assert_eq!(config.generation_config.context_window_size, Some(128_000));
    assert_eq!(body["enable_thinking"], json!(true));
    assert!(body.get("extra_body").is_none());
    assert_eq!(body["reasoning_effort"], json!("high"));
    assert_eq!(body["max_tokens"], json!(512));
    assert!(body.get("context_window_size").is_none());
}

#[test]
fn openai_config_rejects_registered_unsupported_protocol() {
    let error = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_PROTOCOL => Some("anthropic".to_owned()),
        ANTHROPIC_API_KEY => Some("anthropic-key".to_owned()),
        ANTHROPIC_MODEL => Some("claude-test".to_owned()),
        _ => None,
    })
    .expect_err("anthropic adapter is not openai-compatible");

    assert!(matches!(error, ProviderError::NotConfigured { .. }));
}

#[test]
fn openai_config_requires_model() {
    let error = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_API_KEY => Some("golutra-agent-key".to_owned()),
        _ => None,
    })
    .expect_err("model is required");

    assert!(matches!(error, ProviderError::NotConfigured { .. }));
}

#[test]
fn redacted_config_prefers_configured_custom_api_key_env() {
    let config = ConfiguredProvider::redacted_from_reader(|key| match key {
        GOLUTRA_AGENT_PROVIDER_PROTOCOL => Some("openai-compatible".to_owned()),
        GOLUTRA_AGENT_PROVIDER_API_KEY_ENV => {
            Some("GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST".to_owned())
        }
        "GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST" => Some("custom-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_API_KEY => Some("generic-key".to_owned()),
        GOLUTRA_AGENT_PROVIDER_MODEL => Some("gpt-5.5".to_owned()),
        GOLUTRA_AGENT_PROVIDER_BASE_URL => Some("https://api.example.com/v1".to_owned()),
        _ => None,
    })
    .expect("config");

    assert_eq!(
        config.api_key_env.as_deref(),
        Some("GOLUTRA_AGENT_CUSTOM_PROVIDER_API_KEY_TEST")
    );
    assert!(config.api_key_configured);
}

#[test]
fn provider_error_message_is_single_line_and_bounded() {
    let value = json!({
        "error": {
            "message": format!("bad\n{}", "x".repeat(700))
        }
    });
    let message = provider_error_message(&value);

    assert!(!message.contains('\n'));
    assert!(message.len() <= 515);
}

#[test]
fn provider_error_message_reads_top_level_code_and_message() {
    let value = json!({
        "code": "INVALID_API_KEY",
        "message": "Invalid API key"
    });

    assert_eq!(
        provider_error_message(&value),
        "INVALID_API_KEY: Invalid API key"
    );
}

#[test]
fn provider_error_message_reads_string_error() {
    let value = json!({
        "error": "model does not support tools"
    });

    assert_eq!(
        provider_error_message(&value),
        "model does not support tools"
    );
}

#[test]
fn retry_after_preserves_server_delay_across_error_sources() {
    for seconds in [0, 1, 60, 61, 120, 3600, u64::MAX / 1000] {
        let millis = seconds * 1000;
        let expected = Some(Duration::from_secs(seconds));
        for payload in [
            json!({"error": {"retry_after": seconds}}),
            json!({"retry_after_ms": millis}),
            json!({"error": {"retry_after_ms": millis.to_string()}}),
            json!({"retry_after": seconds.to_string()}),
        ] {
            assert_eq!(provider_error_retry_after(&payload), expected);
        }
        for (key, count) in [("retry-after", seconds), ("retry-after-ms", millis)] {
            let mut headers = HeaderMap::new();
            headers.insert(key, count.to_string().parse().unwrap());
            assert_eq!(retry_after_from_headers(&headers), expected);
        }
    }
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", "120".parse().unwrap());
    let error = provider_error_from_value(&json!({"retry_after_ms": 1}), Some(429), &headers);
    assert_eq!(error.retry_after(), Some(Duration::from_secs(120)));
}

#[test]
fn retry_after_http_dates_and_invalid_values() {
    use std::time::SystemTime;
    let text = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
    let target = httpdate::parse_http_date(&text).unwrap();
    let before = SystemTime::now();
    let delay = retry_delay_text(&text, false).unwrap();
    let after = SystemTime::now();
    assert!(
        (target.duration_since(after).unwrap()..=target.duration_since(before).unwrap())
            .contains(&delay)
    );
    assert_eq!(
        retry_delay_text("Thu, 01 Jan 1970 00:00:00 GMT", false),
        Some(Duration::ZERO)
    );
    assert_eq!(
        retry_delay_text(&u64::MAX.to_string(), false),
        Some(Duration::from_secs(u64::MAX))
    );
    for text in ["", "-1", "+1", "1.5", "invalid", "18446744073709551616"] {
        assert_eq!(retry_delay_text(text, false), None);
        assert_eq!(retry_delay_text(text, true), None);
    }
}

#[test]
fn retry_after_stream_error_keeps_nested_and_outer_headers() {
    for frame in [
        json!({"type":"error","status":429,"error":{"message":"busy"},"headers":{"Retry-After":"120"}}),
        json!({"type":"error","error":{"status":429,"headers":{"RETRY-AFTER-MS":120000}}}),
        json!({"type":"response.failed","response":{"error":{"status":429,"headers":{"retry-after":"120"}}}}),
        json!({"type":"response.failed","response":{"error":{"status":429},"headers":{"retry-after-ms":"120000"}}}),
    ] {
        let capture = stream_error::StreamErrorCapture::default();
        capture.capture(&frame.to_string());
        let error = capture.error().unwrap();
        assert!(error.is_rate_limited());
        assert_eq!(error.retry_after(), Some(Duration::from_secs(120)));
    }
}

#[test]
fn provider_error_classifies_transient_payload_and_preserves_retry_metadata() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "retry-after",
        reqwest::header::HeaderValue::from_static("3"),
    );
    headers.insert(
        "x-request-id",
        reqwest::header::HeaderValue::from_static("req-golden-1"),
    );
    let error = provider_error_from_value(
        &json!({
            "error": {
                "status": 502,
                "code": "bad_gateway",
                "message": "upstream temporarily unavailable"
            }
        }),
        Some(200),
        &headers,
    );

    assert!(matches!(error, ProviderError::WithMetadata { .. }));
    assert_eq!(error.http_status(), Some(502));
    assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
    assert_eq!(
        error
            .metadata()
            .and_then(|metadata| metadata.provider_code.as_deref()),
        Some("bad_gateway")
    );
    assert_eq!(
        error
            .metadata()
            .and_then(|metadata| metadata.request_id.as_deref()),
        Some("req-golden-1")
    );
}

#[test]
fn successful_http_status_does_not_hide_transient_sse_payload_status() {
    let error = provider_error_from_value(
        &json!({
            "error": {"status": 503, "message": "service unavailable"}
        }),
        Some(200),
        &reqwest::header::HeaderMap::new(),
    );

    assert_eq!(error.http_status(), Some(503));
    assert!(matches!(error, ProviderError::WithMetadata { .. }));
}

#[test]
fn actual_http_status_wins_over_conflicting_error_payload_status() {
    let error = provider_error_from_value(
        &json!({
            "error": {"status": 400, "message": "rate limited"}
        }),
        Some(429),
        &reqwest::header::HeaderMap::new(),
    );

    assert_eq!(error.http_status(), Some(429));
    assert!(error.is_rate_limited());
}

#[test]
fn transient_error_type_is_classified_without_http_status() {
    let error = provider_error_from_value(
        &json!({
            "type": "error",
            "error": {"type": "server_error"},
            "message": "request failed"
        }),
        Some(200),
        &reqwest::header::HeaderMap::new(),
    );

    assert!(matches!(&error, ProviderError::WithMetadata { error, .. }
        if matches!(**error, ProviderError::Unavailable { .. })));
    assert_eq!(error.http_status(), None);
}

#[tokio::test]
async fn streamed_text_then_bad_request_preserves_failure_and_transport_evidence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.expect("request header"));
            assert!(request.len() <= 8192, "bounded fixture request");
        }
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hi!\"},\"finish_reason\":null}]}\n\n",
            "data: {\"error\":{\"status\":400,\"code\":\"invalid_request\",\"message\":\"400错误，请稍后再试\"}}\n\n"
        );
        socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-request-id: fixture-stream-400\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.expect("response");
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
        .get(format!("http://{address}"))
        .send()
        .await
        .expect("headers");
    let mut deltas = Vec::new();
    let error = provider_response_from_openai_stream(response, &mut |event| deltas.push(event))
        .await
        .expect_err("visible text does not turn a failed stream into success");
    server.await.expect("server");
    assert!(matches!(&deltas[..], [ProviderStreamEvent::TextDelta { text }] if text == "Hi!"));
    assert!(matches!(&error, ProviderError::WithMetadata { error, .. }
        if matches!(**error, ProviderError::Failed { .. })));
    let metadata = error.metadata().expect("diagnostics");
    assert_eq!(metadata.response_http_status, Some(200));
    assert_eq!(metadata.http_status, Some(400));
    assert_eq!(metadata.provider_code.as_deref(), Some("invalid_request"));
    assert_eq!(metadata.request_id.as_deref(), Some("fixture-stream-400"));
}

#[test]
fn hard_provider_error_keeps_redacted_metadata_and_unknown_status() {
    let error = provider_error_from_value(
        &json!({"error": {
            "code": "invalid_request", "request_id": "sk-test1234567890abcdef",
            "message": "400错误，请稍后再试"
        }}),
        None,
        &reqwest::header::HeaderMap::new(),
    );
    let metadata = error.metadata().expect("hard error diagnostics");
    assert_eq!(metadata.response_http_status, None);
    assert_eq!(
        metadata.http_status, None,
        "message text is not an HTTP status"
    );
    assert!(!metadata.request_id.as_deref().unwrap().contains("sk-test"));
    assert!(matches!(error, ProviderError::WithMetadata { error, .. }
        if matches!(*error, ProviderError::Failed { .. })));
}

#[test]
fn provider_error_message_redacts_api_key_fragments() {
    let value = json!({
        "error": {
            "code": "invalid_api_key",
            "message": "Incorrect API key provided: sk-test1234567890abcdef. You can find your API key in settings."
        }
    });

    let message = provider_error_message(&value);

    assert!(message.contains("<redacted-api-key>"));
    assert!(!message.contains("sk-test"));
    assert!(!message.contains("abcdef"));
}

#[test]
fn provider_error_message_redacts_masked_api_key_fragments() {
    let value = json!({
        "error": {
            "message": "Incorrect API key provided: sk-123456**********************abcd."
        }
    });

    let message = provider_error_message(&value);

    assert!(message.contains("<redacted-api-key>"));
    assert!(!message.contains("123456"));
    assert!(!message.contains("abcd"));
}

fn request() -> ProviderRequest {
    ProviderRequest {
        request_id: ProviderRequestId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        session_id: None,
        cache_scope: None,
        provider_id: "mock".to_owned(),
        model_id: "mock-model".to_owned(),
        messages: vec![ProviderMessage {
            role: ProviderRole::User,
            content: "hello".to_owned(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: ProviderMessageMetadata::default(),
        }],
        tools: Vec::new(),
        cache_policy: Default::default(),
        max_output_tokens: None,
    }
}

#[test]
fn prompt_cache_identity_is_stable_and_session_scoped() {
    let mut first = request();
    let session_id = golutra_agent_core::SessionId::new();
    first.session_id = Some(session_id);
    first.cache_policy = golutra_agent_core::PromptCachePolicy::Auto;
    let second = first.clone();
    assert_eq!(first.cache_identity(), second.cache_identity());
    assert_eq!(
        first.cache_identity().expect("cache identity").key,
        session_id.to_string()
    );

    let mut changed = first.clone();
    changed.messages[0].content.push('!');
    assert_eq!(first.cache_identity(), changed.cache_identity());

    changed.task_id = golutra_agent_core::TaskId::new();
    assert_eq!(first.cache_identity(), changed.cache_identity());

    changed.provider_id = "other-provider".to_owned();
    assert_ne!(first.cache_identity(), changed.cache_identity());

    first.cache_policy = golutra_agent_core::PromptCachePolicy::None;
    assert!(first.cache_identity().is_none());
}

#[test]
fn provider_affinity_prefers_session_and_falls_back_to_task() {
    let mut request = request();
    assert_eq!(request.affinity_id(), request.task_id.to_string());
    let session_id = golutra_agent_core::SessionId::new();
    request.session_id = Some(session_id);
    assert_eq!(request.affinity_id(), session_id.to_string());

    let thread_id = golutra_agent_core::ThreadId::new();
    let parent_session_id = golutra_agent_core::SessionId::new();
    request.cache_scope = Some(PromptCacheScope::subagent(
        session_id,
        thread_id,
        parent_session_id,
    ));
    assert_eq!(request.affinity_id(), parent_session_id.to_string());
}

#[test]
fn trusted_parent_cache_scopes_use_readable_wire_keys() {
    let session_id = golutra_agent_core::SessionId::new();
    let thread_id = golutra_agent_core::ThreadId::new();
    let parent_session_id = golutra_agent_core::SessionId::new();
    let cases = [
        (
            PromptCacheScope::fork(session_id, thread_id, parent_session_id),
            PromptCacheScopeKind::Fork,
            parent_session_id.to_string(),
        ),
        (
            PromptCacheScope::subagent(session_id, thread_id, parent_session_id),
            PromptCacheScopeKind::Subagent,
            parent_session_id.to_string(),
        ),
    ];

    for (scope, kind, key) in cases {
        assert_eq!(scope.kind(), kind);
        assert_eq!(scope.key(), key);
        assert_eq!(scope.thread_id(), Some(thread_id));
    }
    let session_scope = PromptCacheScope::session(session_id, Some(thread_id));
    assert_eq!(session_scope.key(), session_id.to_string());
    let compaction_scope = session_scope.compaction();
    assert_eq!(compaction_scope.kind(), PromptCacheScopeKind::Compaction);
    assert_eq!(compaction_scope.session_id(), session_id);
    assert_eq!(compaction_scope.thread_id(), Some(thread_id));
    assert_eq!(compaction_scope.key(), format!("{session_id}:compaction"));

    let mut compaction_request = request();
    compaction_request.session_id = Some(session_id);
    compaction_request.cache_policy = golutra_agent_core::PromptCachePolicy::Auto;
    compaction_request.cache_scope = Some(compaction_scope);
    assert_eq!(
        compaction_request.affinity_id(),
        format!("{session_id}:compaction")
    );
    let mut live_request = request();
    live_request.session_id = Some(session_id);
    live_request.cache_policy = golutra_agent_core::PromptCachePolicy::Auto;
    live_request.cache_scope = Some(session_scope);
    assert_ne!(
        live_request.cache_identity().expect("live identity").key,
        compaction_request
            .cache_identity()
            .expect("compaction identity")
            .key
    );
}

#[test]
fn provider_cache_identity_isolated_by_protocol_endpoint() {
    let mut request = request();
    request.session_id = Some(golutra_agent_core::SessionId::new());
    request.cache_policy = golutra_agent_core::PromptCachePolicy::Auto;
    let first = OpenAiCompatibleProvider::new("test-key", "https://gateway-a.example/v1", "model");
    let second = OpenAiCompatibleProvider::new("test-key", "https://gateway-b.example/v1", "model");

    let first_identity = first
        .cache_identity_for_request(&request)
        .expect("first identity");
    let second_identity = second
        .cache_identity_for_request(&request)
        .expect("second identity");
    assert_ne!(
        first_identity, second_identity,
        "identical session/provider/model names must not share endpoint caches"
    );
    assert_eq!(first_identity.key, second_identity.key);
    assert_eq!(
        first.cache_identity_for_request(&request),
        first.cache_identity_for_request(&request)
    );
}

#[test]
fn provider_tool_projection_excludes_internal_contract_policy() {
    let mut contract = golutra_agent_core::ToolContract {
        tool_name: "read_file".to_owned(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        output_schema: json!({"internal": true}),
        error_schema: json!({"internal": true}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "internal".to_owned(),
        timeout_policy: "internal".to_owned(),
        cancellation_policy: "internal".to_owned(),
        retry_policy: "internal".to_owned(),
        artifact_policy: "internal".to_owned(),
        permission_policy_ref: Some(golutra_agent_core::PolicyId::new()),
    };
    let projected = provider_tool_wire_projection(&contract);
    assert_eq!(projected["function"]["name"], "read_file");
    assert!(projected["function"].get("parameters").is_some());
    assert!(projected.get("output_schema").is_none());
    assert!(projected["function"].get("retry_policy").is_none());

    contract.input_schema["properties"]["path"] = json!({"type": "string", "maxLength": 32});
    assert!(estimate_provider_tool_tokens(&[contract]) > 0);
}

#[test]
fn provider_tool_projection_is_canonical_and_schema_changes_invalidate_digest() {
    let contract = |input_schema: Value| golutra_agent_core::ToolContract {
        tool_name: "read_file".to_owned(),
        input_schema,
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "none".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "none".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    };
    let first = contract(
        serde_json::from_str(
            r#"{"type":"object","properties":{"a":{"type":"string"},"b":{"type":"number"}}}"#,
        )
        .expect("first schema"),
    );
    let reordered = contract(
        serde_json::from_str(
            r#"{"properties":{"b":{"type":"number"},"a":{"type":"string"}},"type":"object"}"#,
        )
        .expect("reordered schema"),
    );
    assert_eq!(
        provider_tool_wire_projection(&first),
        provider_tool_wire_projection(&reordered)
    );
    assert_eq!(
        provider_tool_wire_digest(&first),
        provider_tool_wire_digest(&reordered)
    );
    assert_eq!(
        provider_tool_wire_tokens(&first),
        provider_tool_wire_tokens(&reordered)
    );

    let mut changed_schema = first.input_schema.clone();
    changed_schema["properties"]["a"]["type"] = json!("integer");
    let changed = contract(changed_schema);
    assert_ne!(
        provider_tool_wire_digest(&first),
        provider_tool_wire_digest(&changed)
    );
}

#[test]
fn provider_tool_projection_cache_reuses_equivalent_wire_values() {
    let contract = golutra_agent_core::ToolContract {
        tool_name: "read_file".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "none".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "none".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    };
    let before = provider_tool_projection_cache_stats();
    let _ = provider_tool_wire_stats(&contract);
    let _ = provider_tool_wire_stats(&contract);
    let after = provider_tool_projection_cache_stats();

    assert!(after.hits > before.hits);
    assert!(after.entries >= 1);
}

#[test]
fn provider_tool_projection_uses_the_same_wire_alias_as_transports() {
    let contract = golutra_agent_core::ToolContract {
        tool_name: "web_search".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        }),
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "none".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "none".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    };
    let wire = provider_tool_wire_projection(&contract);
    assert_eq!(wire["function"]["name"], "golutra_agent_web_search");
    assert_eq!(
        provider_tool_wire_tokens(&contract),
        serde_json::to_string(&wire)
            .expect("wire JSON")
            .chars()
            .count()
            .div_ceil(4) as u64
    );
}

#[test]
fn openai_cache_fields_are_sent_only_for_supported_endpoint() {
    let mut request = request();
    let session_id = golutra_agent_core::SessionId::new();
    request.session_id = Some(session_id);
    request.cache_policy = golutra_agent_core::PromptCachePolicy::Long;

    let supported = openai_completion_body(
        &request,
        "gpt-test",
        &ProviderGenerationConfig::default(),
        false,
        true,
    );
    assert_eq!(supported["prompt_cache_key"], session_id.to_string());
    assert_eq!(supported["prompt_cache_retention"], "24h");

    let custom = openai_completion_body(
        &request,
        "gpt-test",
        &ProviderGenerationConfig::default(),
        false,
        false,
    );
    assert!(custom.get("prompt_cache_key").is_none());
    assert!(custom.get("prompt_cache_retention").is_none());
}

#[test]
fn openai_request_output_limit_overrides_the_profile_default() {
    let mut request = request();
    request.max_output_tokens = Some(256);
    let body = openai_completion_body(
        &request,
        "gpt-test",
        &ProviderGenerationConfig {
            max_tokens: Some(4_096),
            ..ProviderGenerationConfig::default()
        },
        false,
        false,
    );

    assert_eq!(body["max_tokens"], 256);
}

#[test]
fn openai_compatible_tools_request_leaves_tool_controls_to_provider_defaults() {
    let mut request = request();
    request.tools.push(golutra_agent_core::ToolContract {
        tool_name: "read_file".to_owned(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        output_schema: json!({}),
        error_schema: json!({}),
        side_effect_type: golutra_agent_core::SideEffectType::None,
        idempotency_key_policy: "none".to_owned(),
        timeout_policy: "bounded".to_owned(),
        cancellation_policy: "supported".to_owned(),
        retry_policy: "none".to_owned(),
        artifact_policy: "none".to_owned(),
        permission_policy_ref: None,
    });

    let body = openai_completion_body(
        &request,
        "gpt-test",
        &ProviderGenerationConfig::default(),
        false,
        false,
    );

    assert!(body.get("tool_choice").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn provider_cache_profile_gates_compatible_gateway_fields() {
    let golutra = ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiCompatible, "golutra");
    assert!(golutra.prompt_cache_key(golutra_agent_core::PromptCachePolicy::Auto));
    assert_eq!(
        golutra.affinity_headers(golutra_agent_core::PromptCachePolicy::Auto),
        vec![
            SESSION_ID_HEADER,
            CLIENT_REQUEST_ID_HEADER,
            SESSION_AFFINITY_ALIAS_HEADER
        ]
    );
    assert!(golutra.supports_long_retention(golutra_agent_core::PromptCachePolicy::Long));
    assert_eq!(
        golutra.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );

    let codex =
        ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiResponses, "openai-chatgpt");
    assert_eq!(
        codex.affinity_headers(golutra_agent_core::PromptCachePolicy::Auto),
        vec![SESSION_AFFINITY_HEADER, CLIENT_REQUEST_ID_HEADER]
    );

    let anthropic = ProviderCacheProfile::for_provider(ProviderProtocol::Anthropic, "anthropic");
    assert!(
        anthropic
            .affinity_headers(golutra_agent_core::PromptCachePolicy::Auto)
            .is_empty()
    );

    let unknown =
        ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiCompatible, "unknown-gateway");
    assert!(!unknown.prompt_cache_key(golutra_agent_core::PromptCachePolicy::Long));
    assert!(
        unknown
            .affinity_headers(golutra_agent_core::PromptCachePolicy::Long)
            .is_empty()
    );
    assert_eq!(
        unknown.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );

    let responses_custom =
        ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiResponses, "custom-responses");
    assert!(responses_custom.prompt_cache_key(golutra_agent_core::PromptCachePolicy::Long));
    assert!(responses_custom.supports_long_retention(golutra_agent_core::PromptCachePolicy::Long));
    assert!(
        responses_custom
            .affinity_headers(golutra_agent_core::PromptCachePolicy::None)
            .is_empty()
    );
    assert_eq!(
        responses_custom.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );
}

#[test]
fn provider_cache_profile_keeps_long_retention_explicit() {
    let responses =
        ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiResponses, "custom-responses");
    assert!(responses.supports_long_retention(golutra_agent_core::PromptCachePolicy::Long));
    assert_eq!(
        responses.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );

    let unknown =
        ProviderCacheProfile::for_provider(ProviderProtocol::OpenAiCompatible, "unknown-gateway");
    assert_eq!(
        unknown.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );
}

#[test]
fn provider_cache_capabilities_are_explicit_and_round_trip() {
    let declared = ProviderCacheCapabilities::compatible();
    let encoded = serde_json::to_string(&declared).expect("encode cache capabilities");
    let decoded: ProviderCacheCapabilities =
        serde_json::from_str(&encoded).expect("decode cache capabilities");
    assert_eq!(decoded, declared);
    decoded
        .validate_for_protocol(ProviderProtocol::OpenAiCompatible)
        .expect("compatible capabilities are valid");

    let invalid = ProviderCacheCapabilities {
        prompt_cache_key: false,
        supports_long_retention: false,
        supports_cache_control: false,
        affinity_headers: vec![ProviderAffinityHeader::SessionId],
    };
    assert!(
        invalid
            .validate_for_protocol(ProviderProtocol::OpenAiCompatible)
            .is_err()
    );

    let unsupported = ProviderCacheCapabilities {
        supports_cache_control: true,
        ..ProviderCacheCapabilities::disabled()
    };
    assert!(
        unsupported
            .validate_for_protocol(ProviderProtocol::Gemini)
            .is_err()
    );
}

#[test]
fn explicit_cache_capabilities_override_provider_identity() {
    let encoded = serde_json::to_string(&ProviderCacheCapabilities::compatible())
        .expect("encode capabilities");
    let config = OpenAiCompatibleProvider::config_from_env_reader(|key| match key {
        "GOLUTRA_AGENT_PROVIDER_API_KEY" => Some("test-key".to_owned()),
        "GOLUTRA_AGENT_PROVIDER_MODEL" => Some("model".to_owned()),
        "GOLUTRA_AGENT_PROVIDER_BASE_URL" => Some("https://arbitrary.example/v1".to_owned()),
        GOLUTRA_AGENT_PROVIDER_ROUTE_ID => Some("unregistered-gateway".to_owned()),
        GOLUTRA_AGENT_PROVIDER_CACHE_CAPABILITIES => Some(encoded.clone()),
        _ => None,
    })
    .expect("explicit capability config");
    assert_eq!(config.provider_id, "unregistered-gateway");
    assert_eq!(
        config.cache_capabilities,
        Some(ProviderCacheCapabilities::compatible())
    );
}

#[test]
fn provider_adapters_expose_capability_gated_cache_policy() {
    let responses = OpenAiResponsesProvider::from_config(OpenAiResponsesProviderConfig {
        api_key: "test-key".to_owned(),
        api_key_env: "TEST_KEY".to_owned(),
        provider_id: "custom-responses".to_owned(),
        base_url: "https://gateway.example/v1".to_owned(),
        model_id: "model".to_owned(),
        generation_config: ProviderGenerationConfig::default(),
        custom_headers: ProviderHttpHeaders::default(),
        cache_capabilities: None,
    });
    assert_eq!(
        responses.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );

    let unknown = OpenAiCompatibleProvider::from_config(OpenAiCompatibleProviderConfig {
        api_key: "test-key".to_owned(),
        api_key_env: "TEST_KEY".to_owned(),
        provider_id: "unknown-gateway".to_owned(),
        base_url: "https://gateway.example/v1".to_owned(),
        model_id: "model".to_owned(),
        protocol: ProviderProtocol::OpenAiCompatible,
        generation_config: ProviderGenerationConfig::default(),
        custom_headers: ProviderHttpHeaders::default(),
        cache_capabilities: None,
    });
    assert_eq!(
        unknown.preferred_cache_policy(),
        golutra_agent_core::PromptCachePolicy::Auto
    );
}

#[test]
fn provider_route_identity_is_read_without_using_endpoint_host() {
    let config = OpenAiResponsesProvider::config_from_env_reader(|key| match key {
        "GOLUTRA_AGENT_PROVIDER_API_KEY" => Some("test-key".to_owned()),
        "GOLUTRA_AGENT_PROVIDER_MODEL" => Some("gpt-test".to_owned()),
        "GOLUTRA_AGENT_PROVIDER_BASE_URL" => {
            Some("https://arbitrary-gateway.example/v1".to_owned())
        }
        GOLUTRA_AGENT_PROVIDER_ROUTE_ID => Some("golutra".to_owned()),
        _ => None,
    })
    .expect("Responses config");
    assert_eq!(config.provider_id, "golutra");

    assert_eq!(
        config.cache_capabilities,
        Some(ProviderCacheCapabilities::responses())
    );
}

#[test]
fn openai_usage_projects_cache_breakdown_aliases() {
    let response = provider_response_from_openai(
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": {
                    "cached_tokens": 64,
                    "cache_write_tokens": 0
                },
                "output_tokens": 5,
                "output_tokens_details": {"reasoning_tokens": 2},
                "total_tokens": 105
            }
        }),
        TaskId::new(),
        TurnId::new(),
    )
    .expect("OpenAI usage response");
    let usage = response.usage.normalize();

    assert_eq!(usage.input_tokens_total, Some(100));
    assert_eq!(usage.input_tokens_non_cached, Some(36));
    assert_eq!(usage.cache_read_tokens, Some(64));
    assert_eq!(usage.cache_write_tokens, Some(0));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(usage.reasoning_tokens, Some(2));
}
