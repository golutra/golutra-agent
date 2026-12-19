use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

#[path = "subagent_parallel_tests.rs"]
mod subagent_parallel_tests;

#[path = "background_tests.rs"]
mod background_tests;
#[path = "pending_batch_tests.rs"]
mod pending_batch_tests;

#[path = "long_task_recovery_tests.rs"]
mod long_task_recovery_tests;

#[path = "response_control_tests.rs"]
mod response_control_tests;

#[path = "compaction_summary_tests.rs"]
mod compaction_summary_tests;
#[path = "completion_boundary_tests.rs"]
mod completion_boundary_tests;
#[path = "correction_feedback_tests.rs"]
mod correction_feedback_tests;
#[path = "long_task_compaction_tests.rs"]
mod long_task_compaction_tests;
#[path = "long_task_correction_tests.rs"]
mod long_task_correction_tests;
#[path = "process_validation_tests.rs"]
mod process_validation_tests;
#[path = "unlimited_task_tests.rs"]
mod unlimited_task_tests;
#[path = "validation_shell_tests.rs"]
mod validation_shell_tests;

use golutra_agent_context::{
    ContextBudgetPolicy, ContextBuilder, ContextContributor, ContextMessageSource,
    ContextWindowManager, context_snapshot_from_request, estimate_message_tokens, estimate_tokens,
    parse_compaction_summary_envelope,
};
use golutra_agent_core::{
    Actor, ActorKind, BudgetOverflowAction, BusyPolicy, PolicyBlockDisposition, PromptCachePolicy,
    TaskStatus, ToolCallId, WorkspaceId,
};
use golutra_agent_governor::GovernorLimits;
use golutra_agent_llm::{
    LlmProvider, MockProvider, ProviderError, ProviderFinishReason, ProviderMessage,
    ProviderRequest, ProviderResponse, ProviderStreamEvent, ProviderToolCall, ProviderUsage,
    UsageSource, estimate_provider_tool_tokens, provider_tool_wire_digest,
};
use golutra_agent_policy::WorkspacePolicy;
use golutra_agent_protocol::{
    AgentExecutionMode, AgentToolProfile, ExternalVerificationSpec, RuntimeEventType,
};
use golutra_agent_sandbox::SystemSandbox;
use golutra_agent_tools::{
    BasicToolExecutor, ExternalToolBackend, ExternalToolOutput, ToolCapabilities,
};
use serde_json::json;
use tempfile::tempdir;

use super::*;

#[path = "tool_image_tests.rs"]
mod tool_image_tests;

fn objective_test_report(tool_name: &str, command: Option<&str>) -> ToolExecutionReport {
    ToolExecutionReport {
        envelope: golutra_agent_core::ToolResultEnvelope {
            tool_call_id: ToolCallId::new(),
            tool_name: tool_name.to_owned(),
            status: ToolResultStatus::Ok,
            summary: format!("{tool_name} completed"),
            structured_facts: command.map_or_else(
                || json!({}),
                |command| {
                    json!({
                        "command": command,
                        "exit_code": 0,
                        "timed_out": false,
                        "cancelled": false,
                    })
                },
            ),
            model_visible_excerpt: None,
            raw_artifact_ref: None,
            evidence_refs: Vec::new(),
            risk: "p0_local_tool".to_owned(),
            verification_hint: None,
        },
        policy_evaluation: golutra_agent_core::PolicyEvaluation {
            policy_ref: golutra_agent_core::PolicyId::new(),
            subject: "tool".to_owned(),
            action: tool_name.to_owned(),
            resource: command.unwrap_or(tool_name).to_owned(),
            decision: PolicyDecision::Allow,
            block_disposition: None,
            reason: "test".to_owned(),
            evidence_refs: Vec::new(),
        },
        artifacts: Vec::new(),
        evidence: Vec::new(),
        artifact_contents: Vec::new(),
        metrics: Default::default(),
        changed_files: Vec::new(),
        before_images: Vec::new(),
        after_images: Vec::new(),
    }
}

fn assert_legacy_taken_turn(actual: Option<TakenPendingTurn>, expected: PendingAgentTurn) {
    let actual = actual.expect("legacy pending turn");
    assert_eq!(actual.turn, ConfiguredPendingAgentTurn::from(expected));
    assert_eq!(actual.execution_origin, PendingTurnExecutionOrigin::Legacy);
}

fn objective_test_report_with_output(command: &str, output: &str) -> ToolExecutionReport {
    let mut report = objective_test_report("shell", Some(command));
    report
        .artifact_contents
        .push(golutra_agent_tools::ArtifactContent {
            artifact_id: golutra_agent_core::ArtifactId::new(),
            bytes: output.as_bytes().to_vec(),
        });
    report
}

#[test]
fn active_tool_result_budget_is_large_until_context_is_tight() {
    let mut plan = ContextBuilder::default()
        .build(TaskId::new(), TurnId::new(), Vec::new())
        .expect("context plan");
    plan.budget_snapshot.budget_limit = 4_096;

    assert_eq!(active_tool_result_token_budget(&plan, 0, 0, 2_048), 2_048);
    assert_eq!(active_tool_result_token_budget(&plan, 3_000, 0, 2_048), 840);
    assert_eq!(active_tool_result_token_budget(&plan, 4_096, 0, 2_048), 256);
    assert_eq!(
        active_tool_result_token_budget_for_tool(&plan, 3_000, 0, "shell"),
        840
    );
}

#[test]
fn active_tool_result_budget_caps_repetitive_outputs_by_kind() {
    let mut plan = ContextBuilder::default()
        .build(TaskId::new(), TurnId::new(), Vec::new())
        .expect("context plan");
    plan.budget_snapshot.budget_limit = u64::MAX;

    assert_eq!(
        active_tool_result_token_budget_for_tool(&plan, 0, 0, "read_file"),
        2_048
    );
    assert_eq!(
        active_tool_result_token_budget_for_tool(&plan, 0, 0, "shell_session"),
        4_096
    );
    assert_eq!(
        active_tool_result_token_budget_for_tool(&plan, 0, 0, "apply_patch"),
        1_024
    );
}

#[test]
fn active_working_set_soft_limit_requires_a_large_hard_window() {
    assert_eq!(active_working_set_soft_limit(u64::MAX), None);
    assert_eq!(
        active_working_set_soft_limit(ACTIVE_WORKING_SET_MIN_HARD_BUDGET_TOKENS - 1),
        None
    );
    assert_eq!(
        active_working_set_soft_limit(ACTIVE_WORKING_SET_MIN_HARD_BUDGET_TOKENS),
        Some(ACTIVE_WORKING_SET_MIN_HARD_BUDGET_TOKENS - ACTIVE_WORKING_SET_MIN_HEADROOM_TOKENS)
    );
    assert_eq!(active_working_set_soft_limit(40_000), None);
    assert!(active_working_set_soft_limit(200_000).is_some_and(|limit| limit > 32_768));
}

#[test]
fn active_working_set_compaction_keeps_tool_call_result_groups_together() {
    let turn_id = TurnId::new();
    let mut messages = vec![ProviderMessage {
        role: ProviderRole::System,
        content: "stable system prefix".to_owned(),
        tool_call_id: None,
        tool_name: None,
        tool_calls: Vec::new(),
        metadata: Default::default(),
    }];
    let mut sources = vec![ContextMessageSource {
        contributor: "system".to_owned(),
        source_refs: vec!["system".to_owned()],
        origin: "system".to_owned(),
        visibility: ModelInputVisibility::ModelVisible,
    }];
    for index in 0..20 {
        messages.push(ProviderMessage {
            role: ProviderRole::User,
            content: format!("history-{index} {}", "detail ".repeat(4_000)),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: Default::default(),
        });
        sources.push(ContextMessageSource {
            contributor: "conversation_history".to_owned(),
            source_refs: vec![format!("history:{index}")],
            origin: "runtime_history".to_owned(),
            visibility: ModelInputVisibility::ModelVisible,
        });
    }
    let call_id = "call-build".to_owned();
    messages.push(ProviderMessage {
        role: ProviderRole::Assistant,
        content: String::new(),
        tool_call_id: None,
        tool_name: None,
        tool_calls: vec![ProviderToolCall {
            tool_call_id: call_id.clone(),
            tool_name: "shell".to_owned(),
            arguments: json!({"command": "printf ok"}),
        }],
        metadata: Default::default(),
    });
    sources.push(ContextMessageSource {
        contributor: "assistant_recent".to_owned(),
        source_refs: vec!["tool-call:build".to_owned()],
        origin: "assistant".to_owned(),
        visibility: ModelInputVisibility::ModelVisible,
    });
    messages.push(ProviderMessage {
        role: ProviderRole::Tool,
        content: "ok".to_owned(),
        tool_call_id: Some(call_id.clone()),
        tool_name: Some("shell".to_owned()),
        tool_calls: Vec::new(),
        metadata: Default::default(),
    });
    sources.push(ContextMessageSource {
        contributor: "tool_result_excerpt".to_owned(),
        source_refs: vec!["tool-call:build".to_owned()],
        origin: "tool_result".to_owned(),
        visibility: ModelInputVisibility::ModelVisible,
    });

    let record = ContextWindowManager::new(
        active_working_set_soft_limit(ACTIVE_WORKING_SET_MIN_HARD_BUDGET_TOKENS)
            .expect("large window has a dynamic soft limit"),
    )
    .compact_if_needed(turn_id, 1, &messages, &sources, 0)
    .expect("soft compaction plan")
    .expect("history exceeds the soft working-set cap");

    assert_eq!(record.replacement_messages[0].role, ProviderRole::System);
    let assistant_call_present = record.replacement_messages.iter().any(|message| {
        message.role == ProviderRole::Assistant
            && message
                .tool_calls
                .iter()
                .any(|call| call.tool_call_id == call_id)
    });
    let tool_result_present = record.replacement_messages.iter().any(|message| {
        message.role == ProviderRole::Tool && message.tool_call_id.as_deref() == Some(&call_id)
    });
    assert_eq!(assistant_call_present, tool_result_present);
}

fn read_fact_report(
    path: &str,
    digest: &str,
    offset: u64,
    limit: u64,
    excerpt: &str,
) -> ToolExecutionReport {
    let mut report = objective_test_report("read_file", None);
    report.envelope.structured_facts = json!({
        "path": path,
        "content_digest": digest,
        "offset": offset,
        "limit": limit,
        "has_more": true,
        "continuation": {"next_offset": offset.saturating_add(limit)},
    });
    report.envelope.model_visible_excerpt = Some(excerpt.to_owned());
    report
}

#[test]
fn repeated_read_projection_keeps_facts_but_omits_duplicate_body() {
    let workspace = Path::new("/workspace");
    let report = read_fact_report("src/./lib.rs", "sha256:one", 0, 200, "fn main() {}\n");
    let mut seen = HashSet::new();

    let first = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    let second = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);

    assert!(first.contains("fn main()"));
    assert!(!second.contains("fn main()"));
    assert!(second.contains("sha256:one"));
    assert!(second.contains("next_offset"));
}

#[test]
fn repeated_read_projection_reopens_body_for_a_changed_digest_or_window() {
    let workspace = Path::new("/workspace");
    let first_report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, "old body");
    let changed_report = read_fact_report("src/lib.rs", "sha256:two", 0, 200, "new body");
    let next_window = read_fact_report("src/lib.rs", "sha256:one", 200, 200, "next body");
    let mut seen = HashSet::new();

    let first =
        model_visible_tool_result_for_active_plan(&first_report, 2_048, &mut seen, workspace);
    let changed =
        model_visible_tool_result_for_active_plan(&changed_report, 2_048, &mut seen, workspace);
    let next = model_visible_tool_result_for_active_plan(&next_window, 2_048, &mut seen, workspace);

    assert!(first.contains("old body"));
    assert!(changed.contains("new body"));
    assert!(next.contains("next body"));
}

#[test]
fn repeated_read_projection_preserves_continuation_under_a_tight_budget() {
    let workspace = Path::new("/workspace");
    let report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, "body");
    let mut seen = HashSet::new();
    let _ = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    let compact = model_visible_tool_result_for_active_plan(&report, 256, &mut seen, workspace);

    assert!(compact.contains("\"status\""));
    assert!(compact.contains("sha256:one"));
    assert!(compact.contains("next_offset"));
    assert!(!compact.contains("body"));
}

#[test]
fn repeated_read_projection_reuses_a_complete_body_from_the_existing_plan() {
    let workspace = Path::new("/workspace");
    let report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, "body");
    let first =
        model_visible_tool_result_for_active_plan(&report, 2_048, &mut HashSet::new(), workspace);
    let message = ProviderMessage {
        role: ProviderRole::Tool,
        content: first,
        tool_call_id: Some("call-a".to_owned()),
        tool_name: Some("read_file".to_owned()),
        tool_calls: Vec::new(),
        metadata: Default::default(),
    };
    let mut seen = HashSet::new();
    seed_seen_read_facts_from_plan(std::slice::from_ref(&message), &mut seen, workspace);

    let repeated = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    assert!(!repeated.contains("body"));
    assert!(repeated.contains("sha256:one"));
    assert!(repeated.contains("next_offset"));
}

#[test]
fn repeated_read_projection_does_not_seed_from_a_compacted_body() {
    let workspace = Path::new("/workspace");
    let report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, "body");
    let mut current_seen = HashSet::new();
    let _ = model_visible_tool_result_for_active_plan(&report, 2_048, &mut current_seen, workspace);
    let compacted =
        model_visible_tool_result_for_active_plan(&report, 2_048, &mut current_seen, workspace);
    let message = ProviderMessage {
        role: ProviderRole::Tool,
        content: compacted,
        tool_call_id: Some("call-a".to_owned()),
        tool_name: Some("read_file".to_owned()),
        tool_calls: Vec::new(),
        metadata: Default::default(),
    };
    let mut seen = HashSet::new();
    seed_seen_read_facts_from_plan(std::slice::from_ref(&message), &mut seen, workspace);
    assert!(seen.is_empty());

    let repeated = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    assert!(repeated.contains("body"));
}

#[test]
fn repeated_read_projection_reopens_body_after_tight_budget_clipping() {
    let workspace = Path::new("/workspace");
    let body = "complete file body\n".repeat(200);
    let report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, &body);
    let mut seen = HashSet::new();

    let clipped = model_visible_tool_result_for_active_plan(&report, 256, &mut seen, workspace);
    assert!(!clipped.contains(&body));
    assert!(
        seen.is_empty(),
        "clipped output is not a complete read fact"
    );

    let full = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    assert!(full.contains(&body));
    assert_eq!(seen.len(), 1);
    let repeated = model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
    assert!(!repeated.contains(&body));
    assert!(repeated.contains("next_offset"));
}

#[test]
fn repeated_read_projection_does_not_deduplicate_capture_clipped_body() {
    let workspace = Path::new("/workspace");
    let mut report = read_fact_report("src/lib.rs", "sha256:one", 0, 200, "partial body");
    report.envelope.structured_facts["model_visible_truncated"] = true.into();
    let mut seen = HashSet::new();

    for _ in 0..2 {
        let result =
            model_visible_tool_result_for_active_plan(&report, 2_048, &mut seen, workspace);
        assert!(result.contains("partial body"));
        assert!(seen.is_empty());
    }
}

#[test]
fn provider_tool_schema_change_invalidates_observed_prefix() {
    let plan = ContextBuilder::default()
        .build(
            golutra_agent_core::TaskId::new(),
            golutra_agent_core::TurnId::new(),
            vec![ContextContributor {
                name: "system".to_owned(),
                role: golutra_agent_llm::ProviderRole::System,
                content: "stable prefix".to_owned(),
                token_budget_hint: 0,
                source_refs: vec!["test:prefix".to_owned()],
            }],
        )
        .expect("context plan");
    let contract = MockProvider::text_response("ok").contract();
    let first_tool = golutra_agent_core::ToolContract {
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
    let first_tool_digest = provider_tool_wire_digest(&first_tool);
    let observed = ObservedContextUsage {
        message_count: 1,
        input_tokens: 12,
        message_prefix_digest: context_message_prefix_digest(&plan, 1).expect("prefix digest"),
        tool_digest: first_tool_digest.to_owned(),
        provider_id: contract.provider_id.clone(),
        model_id: contract.model_id.clone(),
    };

    assert!(reusable_observed_prefix(&plan, &observed, &first_tool_digest, &contract).is_some());
    assert!(
        reusable_observed_prefix(
            &plan,
            &observed,
            &provider_tool_wire_digest(&golutra_agent_core::ToolContract {
                input_schema: json!({
                    "type": "object",
                    "properties": {"path": {"type": "integer"}},
                    "required": ["path"]
                }),
                ..first_tool.clone()
            }),
            &contract
        )
        .is_none()
    );
}

#[test]
fn recoverable_tool_failure_is_superseded_only_by_a_later_equivalent_success() {
    let mut failed = objective_test_report("shell", Some("echo retry"));
    failed.envelope.status = ToolResultStatus::Error;
    let mut succeeded = objective_test_report("shell", Some("echo retry"));
    succeeded.envelope.status = ToolResultStatus::Ok;
    let failed_id = failed.envelope.tool_call_id;
    let succeeded_id = succeeded.envelope.tool_call_id;
    let signature = tool_attempt_signature("shell", &json!({"command": "echo retry"}));
    let attempts = vec![
        ToolAttemptMetadata {
            tool_call_id: failed_id,
            signature: signature.clone(),
            step_no: 1,
            status: ToolResultStatus::Error,
            recoverable_failure: true,
        },
        ToolAttemptMetadata {
            tool_call_id: succeeded_id,
            signature,
            step_no: 2,
            status: ToolResultStatus::Ok,
            recoverable_failure: false,
        },
    ];

    assert_eq!(
        tool_execution_check_status(&failed, &attempts),
        (true, true)
    );
    assert_eq!(
        failed.envelope.status,
        ToolResultStatus::Error,
        "the original report remains error evidence"
    );
}

#[test]
fn a_later_failure_does_not_recover_the_final_equivalent_attempt() {
    let mut first = objective_test_report("shell", Some("echo retry"));
    first.envelope.status = ToolResultStatus::Error;
    let middle = objective_test_report("shell", Some("echo retry"));
    let mut last = objective_test_report("shell", Some("echo retry"));
    last.envelope.status = ToolResultStatus::Error;
    let signature = tool_attempt_signature("shell", &json!({"command": "echo retry"}));
    let attempts = vec![
        ToolAttemptMetadata {
            tool_call_id: first.envelope.tool_call_id,
            signature: signature.clone(),
            step_no: 1,
            status: ToolResultStatus::Error,
            recoverable_failure: true,
        },
        ToolAttemptMetadata {
            tool_call_id: middle.envelope.tool_call_id,
            signature: signature.clone(),
            step_no: 2,
            status: ToolResultStatus::Ok,
            recoverable_failure: false,
        },
        ToolAttemptMetadata {
            tool_call_id: last.envelope.tool_call_id,
            signature,
            step_no: 3,
            status: ToolResultStatus::Error,
            recoverable_failure: true,
        },
    ];

    assert_eq!(tool_execution_check_status(&first, &attempts), (true, true));
    assert_eq!(
        tool_execution_check_status(&last, &attempts),
        (false, false)
    );
}

#[test]
fn hard_tool_failure_remains_failed_even_after_an_equivalent_success() {
    let mut failed = objective_test_report("shell", Some("echo retry"));
    failed.envelope.status = ToolResultStatus::Error;
    failed.envelope.structured_facts = json!({"hard_failure": true});
    let succeeded = objective_test_report("shell", Some("echo retry"));
    let signature = tool_attempt_signature("shell", &json!({"command": "echo retry"}));
    let attempts = vec![
        ToolAttemptMetadata {
            tool_call_id: failed.envelope.tool_call_id,
            signature: signature.clone(),
            step_no: 1,
            status: ToolResultStatus::Error,
            recoverable_failure: false,
        },
        ToolAttemptMetadata {
            tool_call_id: succeeded.envelope.tool_call_id,
            signature,
            step_no: 2,
            status: ToolResultStatus::Ok,
            recoverable_failure: false,
        },
    ];

    assert_eq!(
        tool_execution_check_status(&failed, &attempts),
        (false, false)
    );
}

#[test]
fn agent_run_preserves_legacy_touched_code_contract() {
    let run = AgentRun::new(AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "change the implementation".to_owned(),
        completion_criteria: vec!["tests pass".to_owned()],
        output_schema: None,
        touched_code: true,
        contributors: Vec::new(),
        tools: Vec::new(),
    });

    assert_eq!(
        run.task_contract.workspace_change,
        WorkspaceChangeRequirement::Required
    );
    assert!(run.task_contract.require_objective_validation);
    assert_eq!(run.task_contract.max_correction_rounds, None);
}

#[test]
fn unlimited_task_has_no_deadline_advisory_or_shell_clamp() {
    assert_eq!(deadline_from_budget(0), None);
    assert_eq!(runtime_deadline_advisory(0, u64::MAX), None);
    assert_eq!(shell_execution_budget(0, u64::MAX, false), 0);
    let mut request = ToolRequest {
        tool_call_id: golutra_agent_core::ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: SessionId::new(),
        turn_id: None,
        tool_name: "shell".into(),
        arguments: json!({"command":"cargo test", "timeout_ms":120000}),
    };
    clamp_shell_timeout_to_budget(&mut request, 0);
    assert_eq!(request.arguments["timeout_ms"], 120000);
}

#[test]
fn shell_timeout_is_clamped_to_the_remaining_governor_budget() {
    let mut request = golutra_agent_tools::ToolRequest {
        tool_call_id: ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: SessionId::new(),
        turn_id: None,
        tool_name: "shell".to_owned(),
        arguments: json!({"command": "sleep 10", "timeout_ms": 30_000}),
    };

    clamp_shell_timeout_to_budget(&mut request, 125);
    assert_eq!(request.arguments["timeout_ms"], 125);

    request.arguments = json!({"command": "sleep 10"});
    clamp_shell_timeout_to_budget(&mut request, 30_000);
    assert_eq!(request.arguments["timeout_ms"], 5_000);

    request.arguments = json!({"command": "sleep 10", "background": true});
    clamp_shell_timeout_to_budget(&mut request, 30_000);
    assert_eq!(request.arguments["timeout_ms"], 30_000);

    request.arguments = json!({"command": "sleep 10", "background": true});
    clamp_shell_timeout_to_budget(&mut request, 2 * 60 * 60 * 1_000);
    assert_eq!(request.arguments["timeout_ms"], 60 * 60 * 1_000);

    request.arguments["timeout_ms"] = json!("invalid");
    clamp_shell_timeout_to_budget(&mut request, 40);
    assert_eq!(request.arguments["timeout_ms"], "invalid");
}

#[test]
fn shell_execution_budget_preserves_the_first_deadline_advisory_window() {
    assert_eq!(shell_execution_budget(600_000, 0, false), 480_000);
    assert_eq!(shell_execution_budget(600_000, 243_000, false), 237_000);
    assert_eq!(shell_execution_budget(600_000, 500_000, false), 50_000);
    assert_eq!(shell_execution_budget(600_000, 500_000, true), 70_000);
    assert_eq!(shell_execution_budget(600_000, 580_000, true), 10_000);
}

#[test]
fn runtime_observation_sink_accepts_a_function_adapter() {
    let mut observed = Vec::new();
    let mut sink = |observation| observed.push(observation);

    RuntimeObservationSink::emit(
        &mut sink,
        RuntimeObservation::ToolStarted {
            tool_call_id: ToolCallId::new(),
            provider_tool_call_id: None,
            tool_name: "read_file".to_owned(),
            display_arguments: json!({"path": "README.md"}),
            recovery_policy: ToolRecoveryPolicy::for_side_effect(SideEffectType::None),
        },
    );

    assert!(matches!(
        observed.as_slice(),
        [RuntimeObservation::ToolStarted { tool_name, .. }] if tool_name == "read_file"
    ));
}

#[test]
fn successful_tool_result_resets_only_the_consecutive_failure_count() {
    let mut total = 7;
    let mut consecutive = 3;

    update_tool_failure_counts(ToolResultStatus::Ok, &mut total, &mut consecutive);
    assert_eq!(total, 7);
    assert_eq!(consecutive, 0);

    update_tool_failure_counts(ToolResultStatus::Error, &mut total, &mut consecutive);
    assert_eq!(total, 8);
    assert_eq!(consecutive, 1);
}

#[test]
fn progress_fingerprint_only_groups_the_same_inspection_of_a_file() {
    let first = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'sed -n \"1,120p\" src/runtime.rs'"}),
    );
    let repeated = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'sed -n \"1,120p\" src/runtime.rs'"}),
    );
    let next_slice = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'sed -n \"121,240p\" src/runtime.rs'"}),
    );
    let other = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'sed -n \"1,120p\" src/policy.rs'"}),
    );
    let first_experiment = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'cat > /tmp/probe.c <<EOF\nint x;\nEOF\ngcc /tmp/probe.c'"}),
    );
    let revised_experiment = semantic_tool_action_fingerprint(
        "shell",
        &json!({"command": "bash -lc 'cat > /tmp/probe.c <<EOF\nint main(void) { return 0; }\nEOF\ngcc /tmp/probe.c'"}),
    );

    assert_eq!(first, repeated);
    assert_ne!(first, next_slice);
    assert_ne!(first, other);
    assert_ne!(first_experiment, revised_experiment);
}

#[test]
fn directory_delivery_paths_accept_changed_descendants_only_for_directories() {
    let changed = HashSet::from(["agent.py".to_owned(), "trained_model/policy.pt".to_owned()]);

    assert!(delivery_path_was_changed("agent.py", false, &changed));
    assert!(delivery_path_was_changed("trained_model", true, &changed));
    assert!(!delivery_path_was_changed("trained_model", false, &changed));
    assert!(!delivery_path_was_changed("trained", true, &changed));
}

#[test]
fn successful_objective_validation_is_material_progress() {
    let report = objective_test_report("shell", Some("test -f result.txt"));

    assert!(objective_validation_report(&report).is_some_and(|outcome| outcome.passed));
}

#[test]
fn prepared_validation_metadata_contains_only_observed_command_facts() {
    let secret = "sk-runtime-validation-secret-1234567890";
    let command = format!(
        "python - <<'PY'\nfrom pathlib import Path\ntoken = \"{secret}\"\nassert Path('result.txt').read_text() == 'expected'\nPY"
    );
    let request = ToolRequest {
        tool_call_id: ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: SessionId::new(),
        turn_id: Some(TurnId::new()),
        tool_name: "shell".to_owned(),
        arguments: json!({"command": command}),
    };
    let metadata =
        prepare_objective_validation_metadata(&request).expect("prepared validation metadata");
    assert!(!metadata.to_string().contains(secret));
    assert_eq!(
        metadata.as_object().map(|value| value.len()),
        Some(2),
        "objective text must not add inferred validation requirements"
    );

    let mut report = objective_test_report("shell", Some("<redacted command is not parseable>"));
    attach_prepared_objective_validation(&mut report, Some(metadata));

    let outcome = objective_validation_report(&report).expect("prepared validation outcome");
    assert!(outcome.passed);
    assert_eq!(outcome.kind, ObjectiveValidationKind::Diagnostic);
}

#[test]
fn python_validation_requires_observed_runtime_state() {
    for command in [
        r#"python3 -c "accuracy = 0.7; assert accuracy >= 0.62""#,
        r#"python3 -c "actual = {'status': 'ready'}; assert actual['status'] == 'ready'""#,
        r#"python3 -c "from pathlib import Path; actual = Path('result.txt').read_text(); actual = 'expected'; assert actual == 'expected'""#,
        r#"python3 -c "import json; actual = json.loads('{\"status\": \"ready\"}'); assert actual['status'] == 'ready'""#,
        r#"python3 -c "import hashlib; actual = hashlib.sha256(b'constant').hexdigest(); assert len(actual) == 64""#,
        r#"python3 -c "import re; assert re.fullmatch('ready', 'ready')""#,
        r#"python3 -c "assert actual == expected""#,
        r#"python3 -c "if actual != expected: raise RuntimeError('mismatch')""#,
    ] {
        assert!(!is_objective_validation_command(command), "{command}");
    }

    for command in [
        r#"python3 -c "from pathlib import Path; actual = Path('result.txt').read_text(); assert actual == 'expected'""#,
        r#"python3 -c "from pathlib import Path; score = float(Path('score.txt').read_text()); assert score >= 0.62""#,
        r#"python3 -c "from pathlib import Path; actual = Path('result.txt').read_text(); actual += '\n'; assert actual.endswith('\n')""#,
        r#"python3 -c "from pathlib import Path; assert Path('result.txt').exists()""#,
        r#"python3 -c "import json; from pathlib import Path; actual = json.loads(Path('result.json').read_text()); assert actual['status'] == 'ready'""#,
        r#"python3 -c "import requests; response = requests.get('https://example.com/status'); assert response.status_code == 200""#,
        r#"python3 -c "artifact = load_artifact('result.bin'); assert artifact.valid""#,
    ] {
        assert!(is_objective_validation_command(command), "{command}");
    }
}

#[test]
fn inspection_validation_is_limited_to_pure_analysis_contracts() {
    let workspace = tempdir().expect("workspace");
    let path = workspace.path().join("input.txt");
    fs::write(&path, "input").expect("input");
    let report = ToolExecutionReport {
        envelope: golutra_agent_core::ToolResultEnvelope {
            tool_call_id: ToolCallId::new(),
            tool_name: "read_file".to_owned(),
            status: ToolResultStatus::Ok,
            summary: "file read".to_owned(),
            structured_facts: json!({"path": path.clone()}),
            model_visible_excerpt: None,
            raw_artifact_ref: None,
            evidence_refs: Vec::new(),
            risk: "p0_local_tool".to_owned(),
            verification_hint: None,
        },
        policy_evaluation: golutra_agent_core::PolicyEvaluation {
            policy_ref: golutra_agent_core::PolicyId::new(),
            subject: "tool".to_owned(),
            action: "read_file".to_owned(),
            resource: path.display().to_string(),
            decision: PolicyDecision::Allow,
            block_disposition: None,
            reason: "test".to_owned(),
            evidence_refs: Vec::new(),
        },
        artifacts: Vec::new(),
        evidence: Vec::new(),
        artifact_contents: Vec::new(),
        metrics: Default::default(),
        changed_files: Vec::new(),
        before_images: Vec::new(),
        after_images: Vec::new(),
    };
    let objective = "inspect input.txt";

    assert!(
        explicitly_requested_inspection_validation(
            &report,
            objective,
            &[],
            &TaskContract::default(),
            workspace.path(),
        )
        .is_some()
    );
    for contract in [
        TaskContract {
            workspace_change: WorkspaceChangeRequirement::Required,
            ..TaskContract::default()
        },
        TaskContract {
            require_objective_validation: true,
            ..TaskContract::default()
        },
        TaskContract {
            verification: VerificationRequirement::Required,
            ..TaskContract::default()
        },
        TaskContract {
            verification: VerificationRequirement::Independent,
            ..TaskContract::default()
        },
    ] {
        assert!(
            explicitly_requested_inspection_validation(
                &report,
                objective,
                &[],
                &contract,
                workspace.path(),
            )
            .is_none()
        );
    }
}

fn inspection_report(path: &Path, status: ToolResultStatus) -> ToolExecutionReport {
    let mut report = objective_test_report("read_file", None);
    report.envelope.status = status;
    report.envelope.structured_facts = json!({"path": path.display().to_string()});
    report.policy_evaluation.resource = path.display().to_string();
    report
}

#[test]
fn inspection_identity_normalizes_a_unique_nested_retry_target() {
    let workspace = tempdir().expect("workspace");
    let nested = workspace.path().join("jobledger/model.py");
    fs::create_dir_all(nested.parent().expect("nested parent")).expect("parent");
    fs::write(&nested, "source").expect("nested file");

    let mut failed = inspection_report(&workspace.path().join("model.py"), ToolResultStatus::Error);
    failed.envelope.structured_facts = json!({"path": workspace.path().join("model.py")});
    let succeeded = inspection_report(&nested, ToolResultStatus::Ok);
    let objective = "inspect model.py";
    let contract = TaskContract::default();
    let failed_validation = explicitly_requested_inspection_validation(
        &failed,
        objective,
        &[],
        &contract,
        workspace.path(),
    )
    .expect("failed inspection validation");
    let succeeded_validation = explicitly_requested_inspection_validation(
        &succeeded,
        objective,
        &[],
        &contract,
        workspace.path(),
    )
    .expect("successful inspection validation");

    assert_eq!(failed_validation.identity, succeeded_validation.identity);
    assert!(!failed_validation.passed);
    assert!(succeeded_validation.passed);
}

#[test]
fn ambiguous_inspection_basenames_do_not_share_an_identity() {
    let workspace = tempdir().expect("workspace");
    for directory in ["one", "two"] {
        let directory = workspace.path().join(directory);
        fs::create_dir_all(&directory).expect("directory");
        fs::write(directory.join("model.py"), "source").expect("file");
    }

    let failed = inspection_report(&workspace.path().join("model.py"), ToolResultStatus::Error);
    let succeeded = inspection_report(&workspace.path().join("one/model.py"), ToolResultStatus::Ok);
    let objective = "inspect model.py";
    let contract = TaskContract::default();
    let failed_validation = explicitly_requested_inspection_validation(
        &failed,
        objective,
        &[],
        &contract,
        workspace.path(),
    )
    .expect("failed inspection validation");
    let succeeded_validation = explicitly_requested_inspection_validation(
        &succeeded,
        objective,
        &[],
        &contract,
        workspace.path(),
    )
    .expect("successful inspection validation");

    assert_ne!(failed_validation.identity, succeeded_validation.identity);
}

#[test]
fn objective_inspection_recovery_requires_a_later_equivalent_provider_step() {
    let workspace = tempdir().expect("workspace");
    let nested = workspace.path().join("jobledger/model.py");
    fs::create_dir_all(nested.parent().expect("nested parent")).expect("parent");
    fs::write(&nested, "source").expect("nested file");
    let failed = inspection_report(&workspace.path().join("model.py"), ToolResultStatus::Error);
    let succeeded = inspection_report(&nested, ToolResultStatus::Ok);
    let objective = "inspect model.py";
    let contract = TaskContract::default();
    let failed_validation = explicitly_requested_inspection_validation(
        &failed,
        objective,
        &[],
        &contract,
        workspace.path(),
    )
    .expect("failed inspection validation");
    let failed_id = failed.envelope.tool_call_id;
    let succeeded_id = succeeded.envelope.tool_call_id;
    let context = ObjectiveValidationRecoveryContext {
        objective,
        completion_criteria: &[],
        contract: &contract,
        workspace_root: workspace.path(),
        reports: &[failed.clone(), succeeded.clone()],
        attempts: &[
            ToolAttemptMetadata {
                tool_call_id: failed_id,
                signature: "short-path".to_owned(),
                step_no: 1,
                status: ToolResultStatus::Error,
                recoverable_failure: true,
            },
            ToolAttemptMetadata {
                tool_call_id: succeeded_id,
                signature: "nested-path".to_owned(),
                step_no: 2,
                status: ToolResultStatus::Ok,
                recoverable_failure: false,
            },
        ],
    };

    assert_eq!(
        objective_validation_check_status(&failed, &failed_validation, &context),
        (true, true)
    );

    let mut hard_attempts = context.attempts.to_vec();
    hard_attempts[0].recoverable_failure = false;
    let hard_context = ObjectiveValidationRecoveryContext {
        attempts: &hard_attempts,
        ..context
    };
    assert_eq!(
        objective_validation_check_status(&failed, &failed_validation, &hard_context),
        (false, false)
    );
}

#[test]
fn tool_results_are_compacted_by_the_context_window_manager() {
    let large_result = serde_json::to_string(&json!({
        "tool_name": "shell",
        "status": "error",
        "summary": "dependency installation failed",
        "model_visible_excerpt": "package output ".repeat(4_000),
    }))
    .expect("tool result");
    let messages = (0..3)
        .map(|index| ProviderMessage {
            role: ProviderRole::Tool,
            content: large_result.clone(),
            tool_call_id: Some(format!("call-{index}")),
            tool_name: Some("shell".to_owned()),
            tool_calls: Vec::new(),
            metadata: Default::default(),
        })
        .collect::<Vec<_>>();
    let sources = (0..3)
        .map(|index| ContextMessageSource {
            contributor: "tool_result_excerpt".to_owned(),
            source_refs: vec![format!("tool-call:{index}")],
            origin: "tool_result".to_owned(),
            visibility: ModelInputVisibility::ModelVisible,
        })
        .collect::<Vec<_>>();

    let original_tokens = estimate_message_tokens(&messages);
    let record = ContextWindowManager::new(original_tokens.saturating_sub(32))
        .compact_if_needed(golutra_agent_core::TurnId::new(), 0, &messages, &sources, 0)
        .expect("context compaction")
        .expect("tool results exceed the context budget");

    assert!(record.dropped_message_count > 0);
    assert!(
        record
            .replacement_messages
            .iter()
            .any(|message| message.content.contains("dependency installation failed"))
    );
    assert!(
        record
            .replacement_messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("call-2"))
    );
    assert_eq!(
        record.replacement_messages.len(),
        record.replacement_sources.len()
    );
}

#[test]
fn semantic_failure_families_survive_unrelated_successes() {
    let apt = semantic_failure_family(
        "shell",
        &json!({"command": "bash -lc 'apt-get install -y python3-pip'"}),
    );
    let apt_variant = semantic_failure_family(
        "shell",
        &json!({"command": "DEBIAN_FRONTEND=noninteractive apt-get install python3-pip"}),
    );
    let diagnostic =
        semantic_failure_family("shell", &json!({"command": "python3 -m pip --version"}));
    assert_eq!(apt, "dependency_install:apt:python3-pip");
    assert_eq!(apt, apt_variant);
    assert_ne!(apt, diagnostic);

    let mut ledger = FailureFamilyLedger::default();
    ledger.observe(&apt, "original-arguments", ToolResultStatus::Timeout);
    ledger.observe(&diagnostic, "diagnostic", ToolResultStatus::Ok);
    ledger.observe(&apt_variant, "original-arguments", ToolResultStatus::Error);

    assert_eq!(ledger.failures(&apt, "original-arguments"), 2);
    assert_eq!(ledger.failures(&apt, "corrected-arguments"), 0);
    assert_eq!(ledger.failures(&diagnostic, "diagnostic"), 0);
    ledger.workspace_changed();
    assert_eq!(ledger.failures(&apt, "original-arguments"), 0);
}

#[derive(Debug, Clone)]
enum FallbackTestProvider {
    Failing(Box<golutra_agent_core::ProviderContract>),
    Endless(Box<golutra_agent_core::ProviderContract>),
    Success(Box<MockProvider>),
}

#[derive(Debug, Clone)]
struct SixRoundProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct SemanticSummaryProvider;

#[async_trait]
impl LlmProvider for SemanticSummaryProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message: Some(ProviderMessage {
                role: ProviderRole::Assistant,
                content: "semantic continuation summary".to_owned(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: Vec::new(),
                metadata: Default::default(),
            }),
            tool_calls: Vec::new(),
            usage: ProviderUsage {
                input_tokens: Some(80),
                output_tokens: Some(6),
                reasoning_tokens: None,
                cached_input_tokens: Some(0),
                total_tokens: Some(86),
                usage_source: UsageSource::Provider,
                raw: json!({"input_tokens_details": {"cached_tokens": 0}}),
            },
            finish_reason: ProviderFinishReason::Stop,
            raw_metadata: json!({}),
        })
    }

    async fn complete_stream(
        &self,
        request: ProviderRequest,
        on_event: &mut (dyn FnMut(ProviderStreamEvent) + Send),
    ) -> Result<ProviderResponse, ProviderError> {
        on_event(ProviderStreamEvent::ReasoningDelta {
            text: "hidden reasoning".to_owned(),
        });
        on_event(ProviderStreamEvent::TextDelta {
            text: "semantic continuation summary".to_owned(),
        });
        self.complete(request).await
    }

    fn supports_buffered_transport(&self) -> bool {
        false
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        golutra_agent_core::ProviderContract {
            provider_id: "semantic-summary".to_owned(),
            model_id: "summary-model".to_owned(),
            native_protocol: "test_semantic_stream".to_owned(),
            stream_event_mapping: "test".to_owned(),
            tool_call_mapping: "none".to_owned(),
            usage_mapping: "test".to_owned(),
            reasoning_mapping: "test".to_owned(),
            finish_reason_mapping: "test".to_owned(),
            error_mapping: "test".to_owned(),
            rate_limit_mapping: "test".to_owned(),
            cost_model: "zero".to_owned(),
            capability_matrix_ref: None,
            golden_fixture_refs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveWorkingSetProvider {
    summary: Option<String>,
    summary_calls: Arc<AtomicUsize>,
    primary_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmProvider for ActiveWorkingSetProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let is_summary = request.messages.first().is_some_and(|message| {
            message.role == ProviderRole::System
                && message
                    .content
                    .starts_with("You are a context summarization assistant")
        });
        let content = if is_summary {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
            self.summary.clone()
        } else {
            self.primary_calls.fetch_add(1, Ordering::SeqCst);
            Some("task complete".to_owned())
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message: content.map(|content| ProviderMessage {
                role: ProviderRole::Assistant,
                content,
                tool_call_id: None,
                tool_name: None,
                tool_calls: Vec::new(),
                metadata: Default::default(),
            }),
            tool_calls: Vec::new(),
            usage: ProviderUsage {
                input_tokens: Some(80),
                output_tokens: Some(6),
                reasoning_tokens: None,
                cached_input_tokens: Some(0),
                total_tokens: Some(86),
                usage_source: UsageSource::Provider,
                raw: json!({"input_tokens_details": {"cached_tokens": 0}}),
            },
            finish_reason: ProviderFinishReason::Stop,
            raw_metadata: json!({}),
        })
    }

    fn supports_buffered_transport(&self) -> bool {
        false
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        golutra_agent_core::ProviderContract {
            provider_id: "active-working-set".to_owned(),
            model_id: "summary-model".to_owned(),
            native_protocol: "openai_responses_sse".to_owned(),
            stream_event_mapping: "test".to_owned(),
            tool_call_mapping: "none".to_owned(),
            usage_mapping: "test".to_owned(),
            reasoning_mapping: "test".to_owned(),
            finish_reason_mapping: "test".to_owned(),
            error_mapping: "test".to_owned(),
            rate_limit_mapping: "test".to_owned(),
            cost_model: "zero".to_owned(),
            capability_matrix_ref: None,
            golden_fixture_refs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct SupportThenDeliveryProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct ValidationGateProvider {
    calls: Arc<AtomicUsize>,
    saw_nudge: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct DuplicateFailureRecoveryProvider {
    calls: Arc<AtomicUsize>,
    saw_duplicate_results: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct ToolResultProjectionProvider {
    calls: Arc<AtomicUsize>,
    saw_operational_facts: Arc<AtomicBool>,
    saw_governance_metadata: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct StructuredQuestionProvider {
    calls: Arc<AtomicUsize>,
    saw_answer: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct ProgressAdvisoryProvider {
    calls: Arc<AtomicUsize>,
    saw_advisory: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct CorrectionStallProvider {
    calls: Arc<AtomicUsize>,
    saw_advisory: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct AssistantOnlyCorrectionProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct RequiredReadProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct CorrectedReadProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct EndlessProgressProvider {
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct SequencedTextProvider {
    calls: Arc<AtomicUsize>,
    delay: Duration,
    block_from_call: Option<usize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct QueuedWriteCorrectionProvider {
    calls: Arc<AtomicUsize>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct SteeringBoundaryProvider {
    calls: Arc<AtomicUsize>,
    saw_steer_after_tool_result: Arc<AtomicBool>,
    saw_managed_tool_after_steer: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct ToolProfileBoundaryProvider {
    calls: Arc<AtomicUsize>,
    process_tool_visibility: Arc<Mutex<Vec<bool>>>,
    contract: golutra_agent_core::ProviderContract,
}

#[derive(Debug, Clone)]
struct PrefixContractProvider {
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<ProviderRequest>>>,
    contract: golutra_agent_core::ProviderContract,
}

#[async_trait]
impl LlmProvider for PrefixContractProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "prefix-read".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "README.md"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: format!("provider round {call} complete"),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(64),
                output_tokens: Some(8),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(72),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }

    fn preferred_cache_policy(&self) -> golutra_agent_core::PromptCachePolicy {
        golutra_agent_core::PromptCachePolicy::Long
    }
}

#[cfg(unix)]
#[derive(Debug, Clone)]
struct ParallelReadProvider {
    calls: Arc<AtomicUsize>,
    saw_source_order: Arc<AtomicBool>,
    mixed_batch: bool,
    contract: golutra_agent_core::ProviderContract,
}

#[cfg(unix)]
#[async_trait]
impl LlmProvider for ParallelReadProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            let tool_calls = if self.mixed_batch {
                vec![
                    ProviderToolCall {
                        tool_call_id: "mixed-read-first".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "first.txt"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "mixed-read-second".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "second.txt"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "mixed-mutation".to_owned(),
                        tool_name: "write_file".to_owned(),
                        // 无效 mutation 仍是顺序边界，但该测试不需要交互式审批。
                        arguments: json!({}),
                    },
                    ProviderToolCall {
                        tool_call_id: "mixed-read-third".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "third.txt"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "mixed-read-fourth".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "fourth.txt"}),
                    },
                ]
            } else {
                vec![
                    ProviderToolCall {
                        tool_call_id: "parallel-read-first".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "first.txt"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "parallel-read-second".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "second.txt"}),
                    },
                ]
            };
            (None, tool_calls, ProviderFinishReason::ToolCalls)
        } else {
            let result_ids = request
                .messages
                .iter()
                .filter(|message| message.role == ProviderRole::Tool)
                .filter_map(|message| message.tool_call_id.as_deref())
                .collect::<Vec<_>>();
            let expected = if self.mixed_batch {
                [
                    "mixed-read-first",
                    "mixed-read-second",
                    "mixed-mutation",
                    "mixed-read-third",
                    "mixed-read-fourth",
                ]
            } else {
                ["parallel-read-first", "parallel-read-second", "", "", ""]
            };
            let expected = if self.mixed_batch {
                expected.to_vec()
            } else {
                expected[..2].to_vec()
            };
            self.saw_source_order
                .store(result_ids == expected, Ordering::SeqCst);
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "parallel inspection complete".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[derive(Debug, Clone)]
struct ParallelWriteProvider {
    calls: Arc<AtomicUsize>,
    saw_source_order: Arc<AtomicBool>,
    contract: golutra_agent_core::ProviderContract,
}

#[async_trait]
impl LlmProvider for ParallelWriteProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![
                    ProviderToolCall {
                        tool_call_id: "write-first".to_owned(),
                        tool_name: "write_file".to_owned(),
                        arguments: json!({"path": "first.txt", "content": "first\n"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "write-second".to_owned(),
                        tool_name: "write_file".to_owned(),
                        arguments: json!({"path": "second.txt", "content": "second\n"}),
                    },
                ],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            let result_ids = request
                .messages
                .iter()
                .filter(|message| message.role == ProviderRole::Tool)
                .filter_map(|message| message.tool_call_id.as_deref())
                .collect::<Vec<_>>();
            self.saw_source_order.store(
                result_ids == ["write-first", "write-second"],
                Ordering::SeqCst,
            );
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "writes complete".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for ToolProfileBoundaryProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.process_tool_visibility
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(
                request
                    .tools
                    .iter()
                    .any(|tool| tool.tool_name == "shell_session"),
            );
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message: Some(ProviderMessage {
                role: ProviderRole::Assistant,
                content: format!("turn {call} complete"),
                tool_call_id: None,
                tool_name: None,
                tool_calls: Vec::new(),
                metadata: Default::default(),
            }),
            tool_calls: Vec::new(),
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason: ProviderFinishReason::Stop,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for SteeringBoundaryProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "steering-read".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "README.md"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            let tool_result_index = request
                .messages
                .iter()
                .rposition(|message| message.role == ProviderRole::Tool);
            let steer_index = request.messages.iter().rposition(|message| {
                message.role == ProviderRole::User && message.content == "focus on the public API"
            });
            self.saw_steer_after_tool_result.store(
                tool_result_index
                    .zip(steer_index)
                    .is_some_and(|(tool, steer)| tool < steer),
                Ordering::SeqCst,
            );
            self.saw_managed_tool_after_steer.store(
                request
                    .tools
                    .iter()
                    .any(|tool| tool.tool_name == "shell_session"),
                Ordering::SeqCst,
            );
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "public API reviewed".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for QueuedWriteCorrectionProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 1 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "queued-write".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "result.py", "content": "value = 1\n"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: format!("response {call}"),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for SequencedTextProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.block_from_call.is_some_and(|limit| call >= limit) {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
        tokio::time::sleep(self.delay).await;
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message: Some(ProviderMessage {
                role: ProviderRole::Assistant,
                content: format!("response {call}"),
                tool_call_id: None,
                tool_name: None,
                tool_calls: Vec::new(),
                metadata: Default::default(),
            }),
            tool_calls: Vec::new(),
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason: ProviderFinishReason::Stop,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for EndlessProgressProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    async fn complete_stream(
        &self,
        _request: ProviderRequest,
        on_event: &mut (dyn FnMut(ProviderStreamEvent) + Send),
    ) -> Result<ProviderResponse, ProviderError> {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            on_event(ProviderStreamEvent::ReasoningDelta {
                text: ".".to_owned(),
            });
        }
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for RequiredReadProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![
                    ProviderToolCall {
                        tool_call_id: "required-read".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "required.bin"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "unrelated-read".to_owned(),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": "available.txt"}),
                    },
                ],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "inspection finished".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for CorrectedReadProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = match call {
            0 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "short-read".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "model.py"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            1 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "nested-read".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "jobledger/model.py"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            _ => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "inspection finished".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for AssistantOnlyCorrectionProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "initial-write".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "result.py", "content": "value = 1\n"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: format!("candidate response {call}"),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for CorrectionStallProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if request.messages.iter().any(|message| {
            message.role == ProviderRole::User
                && message.content.contains("Runtime progress advisory")
                && message.content.contains("verification correction")
        }) {
            self.saw_advisory.store(true, Ordering::SeqCst);
        }
        let (message, tool_calls, finish_reason) = match call {
            0 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "initial-write".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "result.py", "content": "value = 1\n"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            1 => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "implementation complete".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
            _ => {
                let probe = call.saturating_sub(2);
                (
                    None,
                    vec![ProviderToolCall {
                        tool_call_id: format!("correction-read-{probe}"),
                        tool_name: "read_file".to_owned(),
                        arguments: json!({"path": format!("probe-{probe}.txt")}),
                    }],
                    ProviderFinishReason::ToolCalls,
                )
            }
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for ProgressAdvisoryProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 3 {
            self.saw_advisory.store(
                request.messages.iter().any(|message| {
                    message.role == ProviderRole::User
                        && message.content.contains("Runtime progress advisory")
                }),
                Ordering::SeqCst,
            );
        }
        let (message, tool_calls, finish_reason) = if call < 3 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: format!("repeated-read-{call}"),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "input.txt"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "inspection complete".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for ToolResultProjectionProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1
            && let Some(tool_message) = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == ProviderRole::Tool)
        {
            let (header, output) = tool_message
                .content
                .split_once("\n--- output ---\n")
                .expect("model-visible read result has a fact header and raw output");
            let projection = serde_json::from_str::<serde_json::Value>(header)
                .expect("model-visible tool fact header is JSON");
            self.saw_operational_facts.store(
                projection["structured_facts"]["path"] == "input.txt"
                    && projection["structured_facts"]["content_digest"]
                        .as_str()
                        .is_some_and(|digest| digest.starts_with("sha256:"))
                    && output == "ok",
                Ordering::SeqCst,
            );
            self.saw_governance_metadata.store(
                projection.get("raw_artifact_ref").is_some()
                    || projection.get("evidence_refs").is_some()
                    || projection.get("risk").is_some()
                    || projection.get("verification_hint").is_some(),
                Ordering::SeqCst,
            );
        }
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "projection-read".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "input.txt"}),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "tool result received".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for StructuredQuestionProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (message, tool_calls, finish_reason) = if call == 0 {
            (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "question-1".to_owned(),
                    tool_name: "ask_user".to_owned(),
                    arguments: json!({
                        "questions": [{
                            "id": "format",
                            "header": "Output",
                            "question": "Which format?",
                            "mode": "single",
                            "options": [
                                {"id": "json", "label": "JSON"},
                                {"id": "text", "label": "Text"}
                            ]
                        }]
                    }),
                }],
                ProviderFinishReason::ToolCalls,
            )
        } else {
            self.saw_answer.store(
                request.messages.iter().rev().any(|message| {
                    message.role == ProviderRole::Tool
                        && message.tool_name.as_deref() == Some("ask_user")
                        && message.content.contains("json")
                        && message
                            .content
                            .contains("Pretty-print with two-space indentation")
                }),
                Ordering::SeqCst,
            );
            (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "JSON selected".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            )
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage: ProviderUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(15),
                usage_source: UsageSource::Estimated,
                raw: json!({"round": call}),
            },
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for ValidationGateProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let usage = ProviderUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(15),
            usage_source: UsageSource::Estimated,
            raw: json!({"round": call}),
        };
        let (message, tool_calls, finish_reason) = match call {
            0 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "write-result".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "recovered.txt", "content": "source bytes"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            1 => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "recovery complete".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
            2 => {
                self.saw_nudge.store(
                    request.messages.iter().any(|message| {
                        message.role == ProviderRole::User
                            && message
                                .content
                                .contains("Runtime verification did not pass")
                    }),
                    Ordering::SeqCst,
                );
                (
                    None,
                    vec![ProviderToolCall {
                        tool_call_id: "compare-result".to_owned(),
                        tool_name: "shell".to_owned(),
                        arguments: json!({
                            "command": "python3 -c \"from pathlib import Path; assert Path('source.txt').read_bytes() == Path('recovered.txt').read_bytes()\""
                        }),
                    }],
                    ProviderFinishReason::ToolCalls,
                )
            }
            _ => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "recovery verified".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage,
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for DuplicateFailureRecoveryProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let usage = ProviderUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(15),
            usage_source: UsageSource::Estimated,
            raw: json!({"round": call}),
        };
        let (message, tool_calls, finish_reason) = match call {
            0 => (
                None,
                vec![
                    ProviderToolCall {
                        tool_call_id: "duplicate-shell-a".to_owned(),
                        tool_name: "shell".to_owned(),
                        arguments: json!({"command": "pwd && pwd"}),
                    },
                    ProviderToolCall {
                        tool_call_id: "duplicate-shell-b".to_owned(),
                        tool_name: "shell".to_owned(),
                        arguments: json!({"command": "pwd && pwd"}),
                    },
                ],
                ProviderFinishReason::ToolCalls,
            ),
            1 => {
                let tool_result_ids = request
                    .messages
                    .iter()
                    .filter(|message| message.role == ProviderRole::Tool)
                    .filter_map(|message| message.tool_call_id.as_deref())
                    .collect::<HashSet<_>>();
                self.saw_duplicate_results.store(
                    tool_result_ids == HashSet::from(["duplicate-shell-a", "duplicate-shell-b"]),
                    Ordering::SeqCst,
                );
                (
                    None,
                    vec![ProviderToolCall {
                        tool_call_id: "recovered-write".to_owned(),
                        tool_name: "write_file".to_owned(),
                        arguments: json!({"path": "result.txt", "content": "recovered\n"}),
                    }],
                    ProviderFinishReason::ToolCalls,
                )
            }
            _ => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "recovered after duplicate failures".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage,
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for SupportThenDeliveryProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let usage = ProviderUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(15),
            usage_source: UsageSource::Estimated,
            raw: json!({"round": call}),
        };
        let (message, tool_calls, finish_reason) = match call {
            0 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "read-support".to_owned(),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": "input.txt"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            1 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "write-support".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "helper.py", "content": "print('support')"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            2 => (
                None,
                vec![ProviderToolCall {
                    tool_call_id: "write-result".to_owned(),
                    tool_name: "write_file".to_owned(),
                    arguments: json!({"path": "results.txt", "content": "done"}),
                }],
                ProviderFinishReason::ToolCalls,
            ),
            _ => (
                Some(ProviderMessage {
                    role: ProviderRole::Assistant,
                    content: "done".to_owned(),
                    tool_call_id: None,
                    tool_name: None,
                    tool_calls: Vec::new(),
                    metadata: Default::default(),
                }),
                Vec::new(),
                ProviderFinishReason::Stop,
            ),
        };
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message,
            tool_calls,
            usage,
            finish_reason,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for SixRoundProvider {
    async fn complete(&self, _request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let usage = ProviderUsage {
            input_tokens: Some(32),
            output_tokens: Some(8),
            reasoning_tokens: None,
            cached_input_tokens: None,
            total_tokens: Some(40),
            usage_source: UsageSource::Estimated,
            raw: json!({"round": call}),
        };
        if call < 6 {
            return Ok(ProviderResponse {
                response_id: golutra_agent_core::ProviderResponseId::new(),
                message: None,
                tool_calls: vec![ProviderToolCall {
                    tool_call_id: format!("round-{call}"),
                    tool_name: "read_file".to_owned(),
                    arguments: json!({"path": format!("round-{call}.txt")}),
                }],
                usage,
                finish_reason: ProviderFinishReason::ToolCalls,
                raw_metadata: json!({"round": call}),
            });
        }
        Ok(ProviderResponse {
            response_id: golutra_agent_core::ProviderResponseId::new(),
            message: Some(ProviderMessage {
                role: ProviderRole::Assistant,
                content: "finished six rounds".to_owned(),
                tool_call_id: None,
                tool_name: None,
                tool_calls: Vec::new(),
                metadata: Default::default(),
            }),
            tool_calls: Vec::new(),
            usage,
            finish_reason: ProviderFinishReason::Stop,
            raw_metadata: json!({"round": call}),
        })
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        self.contract.clone()
    }
}

#[async_trait]
impl LlmProvider for FallbackTestProvider {
    async fn complete(&self, request: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        match self {
            Self::Failing(_) => Err(ProviderError::Failed {
                message: "primary failed".to_owned(),
            }),
            Self::Endless(_) => loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
            },
            Self::Success(provider) => provider.complete(request).await,
        }
    }

    fn contract(&self) -> golutra_agent_core::ProviderContract {
        match self {
            Self::Failing(contract) | Self::Endless(contract) => contract.as_ref().clone(),
            Self::Success(provider) => provider.contract(),
        }
    }
}

#[test]
fn prevents_second_active_task_in_same_session() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    let actor = actor("cli");

    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor.clone(),
            1,
        )
        .expect("first task starts");
    let result = manager.start_task(
        WorkspaceId::new(),
        session_id,
        TaskId::new(),
        TurnId::new(),
        actor,
        2,
    );

    assert_eq!(
        result.expect_err("second task rejected"),
        RuntimeLaneError::ActiveTaskExists
    );
}

#[tokio::test]
async fn pending_turn_queue_closes_atomically_when_the_loop_becomes_idle() {
    let (handle, control) = agent_execution_channel(2);
    let first = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "first queued turn".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };

    handle
        .append_turn(first.clone())
        .await
        .expect("first turn queues");
    assert_legacy_taken_turn(control.pending_turns.take_or_close().await, first.clone());
    assert!(control.pending_turns.take_or_close().await.is_none());
    assert!(matches!(
        handle
            .append_turn(PendingAgentTurn {
                command_id: CommandId::new(),
                turn_id: TurnId::new(),
                content: "late turn".to_owned(),
                task_contract: None,
                output_schema: None,
                external_verifiers: Vec::new(),
                max_elapsed_ms: None,
                defer_external_verification: false,
                external_verifiers_require_os_sandbox: false,
                allow_network: false,
                yolo: false,
                steer: false,
            })
            .await,
        Err(AgentLoopError::PendingTurnQueueClosed)
    ));
}

#[tokio::test]
async fn steering_take_bypasses_followups_and_keeps_queue_open() {
    let (handle, control) = agent_execution_channel(3);
    let follow_up = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "ordinary follow-up".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };
    let mut steer = follow_up.clone();
    steer.command_id = CommandId::new();
    steer.turn_id = TurnId::new();
    steer.content = "steer now".to_owned();
    steer.steer = true;

    handle
        .append_turn(follow_up.clone())
        .await
        .expect("follow-up queues");
    handle
        .append_turn(steer.clone())
        .await
        .expect("steer queues");

    let mut steers = control.pending_turns.take_ready_steers();
    assert_eq!(steers.len(), 1);
    assert_legacy_taken_turn(steers.pop_front(), steer);
    assert_legacy_taken_turn(
        control.pending_turns.take_or_close().await,
        follow_up.clone(),
    );
    assert!(control.pending_turns.take_ready_steers().is_empty());

    let late = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "still accepting".to_owned(),
        steer: false,
        ..follow_up
    };
    handle
        .append_turn(late)
        .await
        .expect("non-closing steer take keeps queue open");
}

#[tokio::test]
async fn reserved_pending_turn_is_not_visible_until_its_event_is_durable() {
    let (handle, control) = agent_execution_channel(1);
    let turn = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "durable queued turn".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };
    let reservation = handle
        .reserve_turn(turn.clone())
        .await
        .expect("turn reserves capacity");
    let waiting = tokio::spawn(async move { control.pending_turns.take_or_close().await });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished());

    reservation.commit();

    assert_legacy_taken_turn(waiting.await.expect("waiter"), turn);
}

#[tokio::test]
async fn pending_turn_update_is_atomic_with_its_durable_event() {
    let (handle, control) = agent_execution_channel(1);
    let original = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "original prompt".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };
    handle
        .append_turn(original.clone())
        .await
        .expect("turn queues");

    let mut replacement = original.clone();
    replacement.content = "edited prompt".to_owned();
    let mutation = handle
        .reserve_turn_update(original.turn_id, replacement.clone())
        .expect("turn update reserves");
    let waiting = tokio::spawn(async move { control.pending_turns.take_or_close().await });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished());

    mutation.commit();
    assert_legacy_taken_turn(waiting.await.expect("waiter"), replacement);
}

#[tokio::test]
async fn dropped_pending_turn_mutations_restore_the_original_queue_entry() {
    let (handle, control) = agent_execution_channel(1);
    let original = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "keep this prompt".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };
    handle
        .append_turn(original.clone())
        .await
        .expect("turn queues");

    let mut replacement = original.clone();
    replacement.content = "discard this edit".to_owned();
    drop(
        handle
            .reserve_turn_update(original.turn_id, replacement)
            .expect("turn update reserves"),
    );
    drop(
        handle
            .reserve_turn_cancellation(original.turn_id)
            .expect("turn cancellation reserves"),
    );

    assert_legacy_taken_turn(control.pending_turns.take_or_close().await, original);
}

#[tokio::test]
async fn committed_pending_turn_cancellation_removes_the_turn() {
    let (handle, control) = agent_execution_channel(1);
    let turn = PendingAgentTurn {
        command_id: CommandId::new(),
        turn_id: TurnId::new(),
        content: "cancel this prompt".to_owned(),
        task_contract: None,
        output_schema: None,
        external_verifiers: Vec::new(),
        max_elapsed_ms: None,
        defer_external_verification: false,
        external_verifiers_require_os_sandbox: false,
        allow_network: false,
        yolo: false,
        steer: false,
    };
    handle.append_turn(turn.clone()).await.expect("turn queues");
    handle
        .reserve_turn_cancellation(turn.turn_id)
        .expect("turn cancellation reserves")
        .commit();

    assert!(control.pending_turns.take_or_close().await.is_none());
}

#[test]
fn completed_lane_allows_next_task_in_same_session() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    let actor = actor("cli");

    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor.clone(),
            1,
        )
        .expect("first task starts");
    manager
        .finish_task(session_id, TaskStatus::Completed, 2)
        .expect("first task finishes");
    let next = manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor,
            3,
        )
        .expect("next task starts");

    assert_eq!(next.lane.status, TaskStatus::Running);
}

#[test]
fn rejects_non_active_controller_input() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor("cli"),
            1,
        )
        .expect("task starts");

    let decision = manager
        .decide_busy_policy(
            session_id,
            CommandId::new(),
            &actor("web"),
            BusyPolicy::Append,
        )
        .expect("decision exists");

    assert_eq!(decision.applied_policy, BusyPolicy::Reject);
    assert!(!decision.safe_to_inject);
}

#[test]
fn takeover_transfers_the_active_controller_and_records_both_actors() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    let original = actor("original");
    let replacement = actor("replacement");
    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            original.clone(),
            1,
        )
        .expect("task");

    let transition = manager
        .takeover(session_id, replacement.clone(), 2)
        .expect("takeover");

    assert_eq!(transition.lane.active_controller, replacement);
    assert_eq!(
        transition.event.event_type,
        RuntimeEventType::ControllerChanged
    );
    assert_eq!(
        transition.event.payload["previous_controller"],
        json!(original)
    );
}

#[test]
fn abort_moves_lane_to_aborting() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor("cli"),
            1,
        )
        .expect("task starts");

    let transition = manager.abort(session_id, 2).expect("abort works");

    assert_eq!(transition.lane.status, TaskStatus::Aborting);
    assert_eq!(
        transition.event.event_type,
        RuntimeEventType::TaskAbortRequested
    );
    assert!(is_active_status(TaskStatus::Aborting));
}

#[test]
fn terminal_lane_rejects_control_transitions() {
    let mut manager = RuntimeLaneManager::new();
    let session_id = SessionId::new();
    manager
        .start_task(
            WorkspaceId::new(),
            session_id,
            TaskId::new(),
            TurnId::new(),
            actor("cli"),
            1,
        )
        .expect("task starts");
    manager
        .finish_task(session_id, TaskStatus::Completed, 2)
        .expect("task finishes");

    assert_eq!(
        manager.abort(session_id, 3),
        Err(RuntimeLaneError::LaneNotFound)
    );
    assert_eq!(
        manager.pause(session_id, 4),
        Err(RuntimeLaneError::LaneNotFound)
    );
    assert_eq!(
        manager.resume(session_id, 5),
        Err(RuntimeLaneError::LaneNotFound)
    );
    assert_eq!(
        manager.lane(session_id).map(|lane| lane.status),
        Some(TaskStatus::Completed)
    );
}

fn actor(id: &str) -> Actor {
    Actor {
        kind: ActorKind::Cli,
        id: id.to_owned(),
    }
}

#[tokio::test]
async fn agent_loop_provider_error_includes_detail() {
    let workspace = tempdir().expect("workspace");
    let provider =
        FallbackTestProvider::Failing(Box::new(MockProvider::text_response("unused").contract()));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let error = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "你好".to_owned(),
            completion_criteria: vec!["assistant response".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect_err("provider error");

    assert!(error.to_string().contains("provider call failed"));
    assert!(error.to_string().contains("primary failed"));
}

#[tokio::test]
async fn agent_harness_starts_and_settles_a_turn_through_one_public_seam() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::text_response("harness completed");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let run = AgentRun::new(AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "reply once".to_owned(),
        completion_criteria: vec!["assistant response".to_owned()],
        output_schema: None,
        touched_code: false,
        contributors: Vec::new(),
        tools: Vec::new(),
    });

    let turn = harness.start(run, |_| {});
    let outcome = turn.wait().await.expect("harness outcome");

    assert_eq!(outcome.final_message.as_deref(), Some("harness completed"));
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
}

#[tokio::test]
async fn configured_harness_preserves_recovered_iterations_through_completion() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::text_response("recovered run completed");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let run = ConfiguredAgentRun::new(AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "complete after recovery".to_owned(),
        completion_criteria: Vec::new(),
        output_schema: None,
        touched_code: false,
        contributors: Vec::new(),
        tools: Vec::new(),
    })
    .with_governor_usage(AgentGovernorUsage {
        iterations: 9,
        ..AgentGovernorUsage::default()
    });
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    harness
        .execute_configured(run, control, |event| trace.push(event))
        .await
        .expect("recovered harness outcome");

    let iterations = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::GovernorDecided(decision) => Some(decision.iteration),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!iterations.is_empty());
    assert!(iterations.iter().all(|iteration| *iteration >= 10));
}

#[tokio::test]
async fn deferred_external_verification_does_not_correct_missing_runtime_proof() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = AssistantOnlyCorrectionProvider {
        calls: calls.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor)
        .with_deferred_external_verification(true);
    let run = AgentRun::new(AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "change result.py and leave final validation to the evaluator".to_owned(),
        completion_criteria: Vec::new(),
        output_schema: None,
        touched_code: true,
        contributors: Vec::new(),
        tools: vec!["write_file".to_owned()],
    });
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = harness
        .execute(run, control, |event| trace.push(event))
        .await
        .expect("deferred candidate");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_ne!(outcome.verification.result, VerificationResult::Pass);
    assert!(outcome.candidate_ready_for_external_verification);
    assert!(
        !trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::CorrectionIssued(_)))
    );
}

#[test]
fn runtime_deadline_advisory_appears_once_the_final_budget_window_begins() {
    assert!(runtime_deadline_advisory(600_000, 479_999).is_none());

    let advisory = runtime_deadline_advisory(600_000, 480_000).expect("deadline advisory");
    assert!(advisory.contains("about 120 seconds remain"));
    assert!(advisory.contains("preserve and verify"));
    assert!(advisory.contains("return a final response"));
}

#[tokio::test]
async fn active_provider_session_reaches_verification_at_the_runtime_deadline() {
    let workspace = tempdir().expect("workspace");
    let provider = EndlessProgressProvider {
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let limits = GovernorLimits {
        max_elapsed_ms: 40,
        ..GovernorLimits::default()
    };
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .with_governor(RuntimeGovernor::new(limits));
    let mut trace = Vec::new();

    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        agent_loop.run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "return the best bounded result".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        ),
    )
    .await
    .expect("runtime deadline must bound an active provider")
    .expect("runtime deadline must produce an outcome");

    assert_eq!(outcome.loop_decision.action, LoopAction::AskUser);
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::RuntimeDeadline,
            ..
        }
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::VerificationCompleted { terminal: true, .. }
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ProviderFailed { error, .. }
            if error.contains("runtime wall-clock deadline")
    )));
}

#[tokio::test]
async fn fallback_deadline_failure_is_attributed_to_the_active_provider() {
    let workspace = tempdir().expect("workspace");
    let mut primary_contract = MockProvider::text_response("unused").contract();
    primary_contract.provider_id = "primary".to_owned();
    primary_contract.model_id = "primary-model".to_owned();
    let mut fallback_contract = primary_contract.clone();
    fallback_contract.provider_id = "fallback".to_owned();
    fallback_contract.model_id = "fallback-model".to_owned();
    let provider = FallbackTestProvider::Failing(Box::new(primary_contract));
    let fallback = FallbackTestProvider::Endless(Box::new(fallback_contract));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let limits = GovernorLimits {
        max_elapsed_ms: 40,
        ..GovernorLimits::default()
    };
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .with_fallback(fallback)
        .with_governor(RuntimeGovernor::new(limits));
    let mut trace = Vec::new();

    agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "return the best bounded fallback result".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("deadline outcome");

    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ProviderFailed {
            provider_id,
            model_id,
            error,
            ..
        } if provider_id == "fallback"
            && model_id == "fallback-model"
            && error.contains("runtime wall-clock deadline")
    )));
}

#[tokio::test]
async fn fallback_completion_and_usage_are_attributed_to_the_actual_provider() {
    let workspace = tempdir().expect("workspace");
    let mut primary_contract = MockProvider::text_response("unused").contract();
    primary_contract.provider_id = "primary".to_owned();
    primary_contract.model_id = "primary-model".to_owned();
    let provider = FallbackTestProvider::Failing(Box::new(primary_contract));
    let fallback = FallbackTestProvider::Success(Box::new(MockProvider::text_response("fallback")));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop =
        AgentLoop::new(provider, ContextBuilder::default(), executor).with_fallback(fallback);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "hello".to_owned(),
                completion_criteria: vec!["assistant response".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("fallback outcome");

    assert_eq!(outcome.final_message.as_deref(), Some("fallback"));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ProviderStarted { provider_id, model_id, .. }
            if provider_id == "mock" && model_id == "mock-model"
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ProviderCompleted { provider_id, model_id, .. }
            if provider_id == "mock" && model_id == "mock-model"
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ProviderStreamed {
            provider_id,
            model_id,
            event: ProviderStreamEvent::TextDelta { text },
            ..
        } if provider_id == "mock" && model_id == "mock-model" && text == "fallback"
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::TokenUsageRecorded(record)
            if record.provider_id == "mock" && record.model_id == "mock-model" && !record.usage_complete
    )));
    let usage_index = trace
        .iter()
        .position(|event| matches!(event, AgentLoopTraceEvent::TokenUsageRecorded(_)))
        .expect("usage event");
    let completion_index = trace
        .iter()
        .position(|event| matches!(event, AgentLoopTraceEvent::ProviderCompleted { .. }))
        .expect("completion event");
    assert!(
        usage_index < completion_index,
        "accounting must be durable before the completion boundary"
    );
}

#[tokio::test]
async fn zero_iteration_budget_disables_the_legacy_fixed_round_cap() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let governor = RuntimeGovernor::new(GovernorLimits {
        max_iterations: 0,
        ..GovernorLimits::default()
    });
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("completed without fixed cap"),
        ContextBuilder::default(),
        executor,
    )
    .with_governor(governor);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect runtime".to_owned(),
                completion_criteria: vec!["runtime inspected".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("governed outcome");

    assert!(outcome.final_message.is_some());
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::AssistantMessage { content, .. }
            if content == "completed without fixed cap"
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::UserStep(step)
            if matches!(
                &step.kind,
                golutra_agent_core::UserStepKind::AssistantText { text } if text == "completed without fixed cap"
            )
    )));
    assert!(!trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::GovernorDecided(decision)
            if decision.action == GovernorAction::Block
    )));
}

#[tokio::test]
async fn agent_loop_can_complete_more_than_four_provider_tool_rounds() {
    let workspace = tempdir().expect("workspace");
    for round in 0..6 {
        fs::write(workspace.path().join(format!("round-{round}.txt")), "ok").expect("fixture");
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = SixRoundProvider {
        calls: Arc::clone(&calls),
        contract: MockProvider::text_response("contract").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read six files and report completion".to_owned(),
                completion_criteria: vec!["all files read".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("long loop");

    assert_eq!(calls.load(Ordering::SeqCst), 7);
    assert!(outcome.final_message.is_some());
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::AssistantMessage { content, .. }
            if content == "finished six rounds"
    )));
    assert!(
        trace
            .iter()
            .filter(|event| matches!(
                event,
                AgentLoopTraceEvent::UserStep(step)
                    if matches!(step.kind, golutra_agent_core::UserStepKind::ToolBatch { .. })
            ))
            .count()
            >= 6
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::StepStarted(_)))
            .count(),
        7
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::StepCheckpointed(_)))
            .count(),
        7
    );
}

#[tokio::test]
async fn initial_context_overflow_returns_a_structured_blocked_outcome() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let context_builder = ContextBuilder::new(ContextBudgetPolicy {
        context_window: 64,
        max_output: 16,
        budget_limit: 8,
        action_if_exceeded: BudgetOverflowAction::Block,
    });
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("provider must not run"),
        context_builder,
        executor,
    );
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect runtime".to_owned(),
                completion_criteria: vec!["runtime inspected".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: vec![ContextContributor {
                    name: "objective".to_owned(),
                    role: ProviderRole::User,
                    content: "large context ".repeat(20),
                    token_budget_hint: 0,
                    source_refs: Vec::new(),
                }],
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("context guard outcome");

    assert_eq!(outcome.loop_decision.action, LoopAction::Blocked);
    assert_eq!(outcome.verification.result, VerificationResult::Unknown);
    assert!(outcome.loop_decision.budget_state.compact_recommended);
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::ContextOverflow,
            ..
        }
    )));
    assert!(
        !trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::ProviderStarted { .. }))
    );
}

#[tokio::test]
async fn accumulated_tool_messages_are_compacted_and_the_turn_continues() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("large.txt"), "x".repeat(4_096)).expect("fixture");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let contributor = ContextContributor {
        name: "objective".to_owned(),
        role: ProviderRole::User,
        content: "read large.txt".to_owned(),
        token_budget_hint: 0,
        source_refs: Vec::new(),
    };
    let tool_tokens = executor
        .registry()
        .contract("read_file")
        .map(|contract| estimate_provider_tool_tokens(std::slice::from_ref(contract)))
        .expect("read_file contract");
    let initial_tokens = estimate_tokens(&contributor.content).saturating_add(tool_tokens);
    let context_builder = ContextBuilder::new(ContextBudgetPolicy {
        context_window: initial_tokens.saturating_add(1_024),
        max_output: 64,
        // Leave enough margin for platform-specific temporary workspace path
        // lengths while keeping the first provider request within budget.
        budget_limit: initial_tokens.saturating_add(137),
        action_if_exceeded: BudgetOverflowAction::Trim,
    });
    let agent_loop = AgentLoop::new(
        MockProvider::tool_call("read_file", json!({"path": "large.txt"})),
        context_builder,
        executor,
    );
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read large.txt".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: vec![contributor],
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("compacted outcome");

    assert_eq!(outcome.tool_reports.len(), 1);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::ProviderStarted { .. }))
            .count(),
        2
    );
    assert!(
        trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::ContextAutoCompacted(_))),
    );
    assert!(!trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::ContextOverflow,
            ..
        }
    )));
}

#[tokio::test]
async fn active_working_set_uses_model_summary_with_explicit_fallback() {
    for summary in [
        Some("Preserved the ledger transaction invariants.".to_owned()),
        None,
    ] {
        let workspace = tempdir().expect("workspace");
        let executor =
            BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
        let summary_calls = Arc::new(AtomicUsize::new(0));
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let provider = ActiveWorkingSetProvider {
            summary: summary.clone(),
            summary_calls: Arc::clone(&summary_calls),
            primary_calls: Arc::clone(&primary_calls),
        };
        let context_builder = ContextBuilder::new(ContextBudgetPolicy {
            context_window: 80 * 1_024,
            max_output: 8 * 1_024,
            budget_limit: ACTIVE_WORKING_SET_MIN_HARD_BUDGET_TOKENS,
            action_if_exceeded: BudgetOverflowAction::Compact,
        });
        let contributors = (0..14)
            .map(|index| ContextContributor {
                name: "conversation_history".to_owned(),
                role: ProviderRole::User,
                content: format!(
                    "history-{index} changed_files=jobledger/model.py \
                     content_digest=sha256:abc checkpoint_checksum=sha256:def \
                     verification=python3-test-passed {}",
                    "detail token ".repeat(1_300)
                ),
                token_budget_hint: 0,
                source_refs: vec![format!("history:{index}")],
            })
            .collect();
        let agent_loop = AgentLoop::new(provider, context_builder, executor);
        let mut trace = Vec::new();

        let outcome = agent_loop
            .run_with_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "continue from the retained facts".to_owned(),
                    completion_criteria: Vec::new(),
                    output_schema: None,
                    touched_code: false,
                    contributors,
                    tools: Vec::new(),
                },
                |event| trace.push(event),
            )
            .await
            .expect("active working-set outcome");

        let record = trace
            .iter()
            .find_map(|event| match event {
                AgentLoopTraceEvent::ContextAutoCompacted(record) => Some(record),
                _ => None,
            })
            .expect("active working-set compaction");
        let envelope =
            parse_compaction_summary_envelope(&record.summary).expect("summary envelope");

        assert_eq!(outcome.final_message.as_deref(), Some("task complete"));
        assert_eq!(summary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert!(record.supports_model_summary());
        assert!(record.replacement_estimated_tokens <= record.compaction_limit);
        if let Some(summary) = summary {
            assert_eq!(record.strategy, "model_summary_tail");
            assert_eq!(envelope.summary, summary);
        } else {
            assert_eq!(record.strategy, "fallback_facts_tail");
            assert!(
                envelope
                    .summary
                    .contains("changed_files=jobledger/model.py")
            );
            assert!(envelope.summary.contains("checkpoint_checksum=sha256:def"));
        }
    }
}

#[test]
fn compaction_headroom_does_not_block_a_large_valid_static_prefix() {
    let hard_limit = 64 * 1_024;
    let context_builder = ContextBuilder::new(ContextBudgetPolicy {
        context_window: 80 * 1_024,
        max_output: 8 * 1_024,
        budget_limit: hard_limit,
        action_if_exceeded: BudgetOverflowAction::Compact,
    });
    let contributor = |name: &str, role, content| ContextContributor {
        name: name.to_owned(),
        role,
        content,
        token_budget_hint: 0,
        source_refs: Vec::new(),
    };
    let plan = context_builder
        .build(
            TaskId::new(),
            TurnId::new(),
            vec![
                contributor("system", ProviderRole::System, "s".repeat(60_000 * 4)),
                contributor("history:old", ProviderRole::User, "history ".repeat(5_000)),
                contributor("objective", ProviderRole::User, "continue".to_owned()),
            ],
        )
        .expect("oversized plan deferred to compaction");
    assert!(plan.message_estimates[0] > active_working_set_soft_limit(hard_limit).unwrap());
    assert!(plan.budget_snapshot.planned_input_tokens > hard_limit);
    let record = compact_context_with_headroom(&plan, 1, None)
        .expect("hard budget still allows compaction")
        .expect("compaction needed");
    assert_eq!(record.compaction_limit, hard_limit);
    assert_eq!(record.replacement_messages[0], plan.messages[0]);
    assert!(record.replacement_estimated_tokens <= hard_limit);
}

#[tokio::test]
async fn resume_compaction_summarizes_original_history_before_the_primary_request() {
    let system = ContextContributor {
        name: "system".to_owned(),
        role: ProviderRole::System,
        content: "Use real execution evidence.".to_owned(),
        token_budget_hint: 0,
        source_refs: Vec::new(),
    };
    let message = |role, content: String| ProviderMessage {
        role,
        content,
        tool_call_id: None,
        tool_name: None,
        tool_calls: Vec::new(),
        metadata: Default::default(),
    };
    let mut messages = vec![
        message(ProviderRole::System, system.content.clone()),
        message(
            ProviderRole::User,
            "ORIGINAL: preserve canonical checksum ordering".to_owned(),
        ),
    ];
    let mut original_plan = ContextBuilder::default()
        .build_from_messages(TaskId::new(), TurnId::new(), messages.clone())
        .unwrap();
    original_plan.message_sources[1].contributor = "objective".to_owned();
    let original_request = golutra_agent_context::provider_request_from_plan(
        &original_plan,
        TaskId::new(),
        TurnId::new(),
        "mock",
        "mock-model",
        Vec::new(),
    );
    let manifest =
        context_snapshot_from_request(SessionId::new(), &original_plan, &original_request)
            .message_manifest;
    messages.extend((0..30).map(|index| {
        message(
            ProviderRole::User,
            format!("original-history-{index} {}", "details ".repeat(200)),
        )
    }));
    let mut call = message(ProviderRole::Assistant, String::new());
    call.tool_calls.push(ProviderToolCall {
        tool_call_id: "latest-read".to_owned(),
        tool_name: "read_file".to_owned(),
        arguments: json!({"path": "src/ledger.py"}),
    });
    messages.push(call);
    let mut result = message(ProviderRole::Tool, "latest complete read".to_owned());
    result.tool_call_id = Some("latest-read".to_owned());
    result.tool_name = Some("read_file".to_owned());
    messages.push(result);
    messages.push(message(
        ProviderRole::User,
        "continue implementation".to_owned(),
    ));
    let total = estimate_message_tokens(&messages);
    for (budget, expected_summaries) in [(total * 2, 0), (total * 9 / 10, 1)] {
        let workspace = tempdir().expect("workspace");
        let executor =
            BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
        let summary_calls = Arc::new(AtomicUsize::new(0));
        let provider = ActiveWorkingSetProvider {
            summary: Some("Keep ledger ordering and checksum invariants.".to_owned()),
            summary_calls: Arc::clone(&summary_calls),
            primary_calls: Arc::new(AtomicUsize::new(0)),
        };
        let agent_loop = AgentLoop::new(
            provider,
            ContextBuilder::new(ContextBudgetPolicy {
                context_window: budget + 8_192,
                max_output: 8_192,
                budget_limit: budget,
                action_if_exceeded: BudgetOverflowAction::Compact,
            }),
            executor,
        );
        let request = AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "continue implementation".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: vec![system.clone()],
            tools: Vec::new(),
        };
        let mut replay = AgentReplayContext::for_resume(messages.clone(), Vec::new());
        replay.message_manifest = manifest.clone();
        let run = AgentRun::new(request).with_replay_context(replay);
        let (_handle, control) = agent_execution_channel(1);
        let mut trace = Vec::new();
        agent_loop
            .run_with_control_trace_contract_and_replay_context(
                run,
                control,
                |event| trace.push(event),
                AgentTurnOverrides::default(),
            )
            .await
            .expect("resumed outcome");
        assert_eq!(summary_calls.load(Ordering::SeqCst), expected_summaries);
        let primary = trace
            .iter()
            .filter_map(|event| match event {
                AgentLoopTraceEvent::ContextSnapshotCaptured { request, .. }
                    if request
                        .messages
                        .first()
                        .is_some_and(|msg| msg.content == system.content) =>
                {
                    Some(request)
                }
                _ => None,
            })
            .next_back()
            .expect("primary request");
        assert!(estimate_message_tokens(&primary.messages) <= budget);
        assert!(
            primary
                .messages
                .iter()
                .any(|message| message == &messages[1])
        );
        assert_eq!(
            &primary.messages[primary.messages.len() - 3..],
            &messages[messages.len() - 3..]
        );
        if expected_summaries == 0 {
            assert_eq!(primary.messages, messages);
        } else {
            assert!(primary.messages[1].content.contains("Keep ledger ordering"));
            let record = trace
                .iter()
                .find_map(|event| match event {
                    AgentLoopTraceEvent::ContextAutoCompacted(record) => Some(record),
                    _ => None,
                })
                .expect("compaction record");
            assert_eq!(record.summary_source_messages[0], messages[1]);
            assert!(
                record.summary_source_messages[1]
                    .content
                    .contains("original-history-0")
            );
            assert_eq!(record.strategy, "model_summary_tail");
        }
    }
}

#[tokio::test]
async fn semantic_compaction_records_usage_without_exposing_summary_stream() {
    let task = AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "continue a long task".to_owned(),
        completion_criteria: Vec::new(),
        output_schema: None,
        touched_code: false,
        contributors: Vec::new(),
        tools: Vec::new(),
    };
    let mut messages = vec![ProviderMessage {
        role: ProviderRole::System,
        content: "protected".to_owned(),
        tool_call_id: None,
        tool_name: None,
        tool_calls: Vec::new(),
        metadata: Default::default(),
    }];
    messages.extend((0..12).map(|index| ProviderMessage {
        role: ProviderRole::User,
        content: format!("history {index} {}", "detail ".repeat(80)),
        tool_call_id: None,
        tool_name: None,
        tool_calls: Vec::new(),
        metadata: Default::default(),
    }));
    let mut record = ContextWindowManager::new(512)
        .compact_if_needed(task.turn_id, 1, &messages, &[], 0)
        .expect("compaction plan")
        .expect("context exceeds budget");
    assert!(record.supports_model_summary());

    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(SemanticSummaryProvider, ContextBuilder::default(), executor);
    let (_handle, mut control) = agent_execution_channel(1);
    let mut trace = Vec::new();
    let mut cost = None;
    let cache_scope = golutra_agent_llm::PromptCacheScope::session(task.session_id, None);

    let summary = agent_loop
        .semantic_compaction_summary(
            &task,
            &cache_scope,
            task.turn_id,
            &mut record,
            None,
            &mut control,
            &mut |event| trace.push(event),
            &mut cost,
        )
        .await
        .expect("semantic summary");
    assert!(record.install_model_summary(summary));
    let envelope = parse_compaction_summary_envelope(&record.summary).expect("envelope");
    let snapshot_id = trace.iter().find_map(|event| match event {
        AgentLoopTraceEvent::ContextSnapshotCaptured { snapshot, .. } => {
            Some(snapshot.budget_snapshot.snapshot_id)
        }
        _ => None,
    });

    assert_eq!(envelope.summary, "semantic continuation summary");
    assert_eq!(record.strategy, "model_summary_tail");
    assert!(snapshot_id.is_some());
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::TokenUsageRecorded(record)
            if record.session_id == Some(task.session_id)
                && Some(record.budget_snapshot_ref) == snapshot_id
                && record.input_tokens == Some(80)
                && record.output_tokens == Some(6)
    )));
    assert!(
        trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::ProviderCompleted { .. }))
    );
    assert!(
        !trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::ProviderStreamed { .. }))
    );
}

#[test]
fn compaction_summary_request_is_structured_tool_free_and_output_bounded() {
    let messages = vec![
        ProviderMessage {
            role: ProviderRole::User,
            content: "inspect src/lib.rs without changing the public API".to_owned(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: Default::default(),
        },
        ProviderMessage {
            role: ProviderRole::Assistant,
            content: "updated parse_config and cargo test passed".to_owned(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
            metadata: Default::default(),
        },
    ];

    let session_id = SessionId::new();
    let contract = MockProvider::text_response("unused").contract();
    let mut request = compaction_summary_request(
        TaskId::new(),
        TurnId::new(),
        &contract,
        golutra_agent_llm::PromptCacheScope::session(session_id, None).compaction(),
        Some("existing checkpoint".to_owned()),
        &messages,
        512,
    )
    .expect("summary request");
    let source: serde_json::Value =
        serde_json::from_str(&request.messages[1].content).expect("summary source JSON");
    let snapshot =
        compaction_summary_context_snapshot(&ContextBuilder::default(), session_id, &mut request)
            .expect("summary context snapshot");

    assert!(request.tools.is_empty());
    assert_eq!(request.cache_policy, PromptCachePolicy::Auto);
    assert_eq!(
        request.cache_scope.as_ref().expect("cache scope").key(),
        format!("{session_id}:compaction")
    );
    assert_eq!(request.max_output_tokens, Some(1_024));
    assert_eq!(source["previous_summary"], "existing checkpoint");
    assert_eq!(source["history"][0]["role"], "user");
    assert_eq!(source["history"][1]["role"], "assistant");
    assert_eq!(
        source["history"][0]["content"],
        "inspect src/lib.rs without changing the public API"
    );
    assert!(request.messages[0].content.contains("## Remaining Work"));
    assert_eq!(snapshot.session_id, session_id);
    assert_eq!(snapshot.provider_request_id, request.request_id);
    assert_eq!(snapshot.budget_snapshot.max_output, 1_024);
    assert_eq!(
        snapshot.budget_snapshot.budget_policy,
        "auxiliary_compaction_summary"
    );

    let tiny_context = ContextBuilder::new(ContextBudgetPolicy {
        context_window: 64,
        max_output: 32,
        budget_limit: 32,
        action_if_exceeded: BudgetOverflowAction::Compact,
    });
    assert!(
        compaction_summary_context_snapshot(&tiny_context, session_id, &mut request).is_none(),
        "an oversized summary request must use the local fallback"
    );
}

#[tokio::test]
async fn agent_loop_does_not_treat_a_write_as_objective_validation() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call(
        "write_file",
        json!({"path": "result.txt", "content": "done"}),
    );
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let task_id = TaskId::new();
    let turn_id = TurnId::new();
    let session_id = SessionId::new();

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id,
            task_id,
            turn_id,
            objective: "write result".to_owned(),
            completion_criteria: vec!["file written".to_owned()],
            output_schema: None,
            touched_code: true,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    assert!(!outcome.verification.checks.iter().any(|check| {
        check.kind == golutra_agent_core::VerificationCheckKind::ObjectiveValidation
    }));
    assert_eq!(
        fs::read_to_string(workspace.path().join("result.txt")).unwrap(),
        "done"
    );
}

#[tokio::test]
async fn workspace_change_is_returned_to_the_model_until_fresh_validation_passes() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("source.txt"), "source bytes").expect("source");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_nudge = Arc::new(AtomicBool::new(false));
    let provider = ValidationGateProvider {
        calls: calls.clone(),
        saw_nudge: saw_nudge.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(4);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        agent_loop
            .run_with_control_and_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "recover source.txt into recovered.txt exactly".to_owned(),
                    completion_criteria: Vec::new(),
                    output_schema: None,
                    touched_code: true,
                    contributors: Vec::new(),
                    tools: vec!["write_file".to_owned(), "shell".to_owned()],
                },
                control,
                move |event| {
                    let _ = trace_tx.send(event);
                },
            )
            .await
    });
    let mut trace = Vec::new();
    let approval = loop {
        let event = trace_rx.recv().await.expect("approval trace");
        if let AgentLoopTraceEvent::ApprovalRequested(approval) = &event {
            trace.push(event.clone());
            break approval.clone();
        }
        trace.push(event);
    };
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: approval.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Once,
            resource_prefix: None,
            reason: "approved by test".to_owned(),
        })
        .await
        .expect("approval resolves");
    let outcome = task.await.expect("task joins").expect("loop runs");
    while let Ok(event) = trace_rx.try_recv() {
        trace.push(event);
    }

    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(saw_nudge.load(Ordering::SeqCst));
    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(outcome.verification.checks.iter().any(|check| {
        check.kind == golutra_agent_core::VerificationCheckKind::ObjectiveValidation
            && check.command.as_deref()
                == Some(
                    "python3 -c \"from pathlib import Path; assert Path('source.txt').read_bytes() == Path('recovered.txt').read_bytes()\""
                )
            && check.passed
    }));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::VerificationCompleted {
            terminal: false,
            ..
        }
    )));
    assert!(
        trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::CorrectionIssued(_)))
    );
}

#[tokio::test]
async fn code_change_without_an_objective_validation_fails() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call(
        "write_file",
        json!({"path": "src/lib.rs", "content": "pub fn answer() -> u8 { 42 }"}),
    );
    fs::create_dir_all(workspace.path().join("src")).expect("source directory");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "write Rust code".to_owned(),
            completion_criteria: vec!["tests pass".to_owned()],
            output_schema: None,
            touched_code: true,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_eq!(outcome.verification.result, VerificationResult::Fail);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    assert!(outcome.verification.checks.iter().any(|check| {
        check.kind == golutra_agent_core::VerificationCheckKind::WorkspaceChange && check.passed
    }));
    assert!(!outcome.verification.checks.iter().any(|check| {
        check.kind == golutra_agent_core::VerificationCheckKind::ObjectiveValidation && check.passed
    }));
}

#[tokio::test]
async fn caller_declared_verifier_controls_code_change_completion() {
    for (path, expected_result, expected_action) in [
        (
            "src/lib.rs",
            VerificationResult::Pass,
            LoopAction::StopSuccess,
        ),
        (
            "src/missing.rs",
            VerificationResult::Fail,
            LoopAction::StopFailed,
        ),
    ] {
        let workspace = tempdir().expect("workspace");
        fs::create_dir_all(workspace.path().join("src")).expect("source directory");
        let provider = MockProvider::tool_call(
            "write_file",
            json!({"path": "src/lib.rs", "content": "pub fn answer() -> u8 { 42 }"}),
        );
        let executor =
            BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
        let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor)
            .with_external_verifiers(vec![ExternalVerificationSpec {
                program: "test".to_owned(),
                args: vec!["-f".to_owned(), path.to_owned()],
                cwd: ".".to_owned(),
                timeout_ms: 5_000,
                expected_exit_code: 0,
                max_output_bytes: 1024,
            }]);
        let mut trace = Vec::new();

        let outcome = agent_loop
            .run_with_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "write Rust code".to_owned(),
                    completion_criteria: vec!["tests pass".to_owned()],
                    output_schema: None,
                    touched_code: true,
                    contributors: Vec::new(),
                    tools: vec!["write_file".to_owned(), "shell".to_owned()],
                },
                |event| trace.push(event),
            )
            .await
            .expect("loop runs");

        assert_eq!(outcome.verification.result, expected_result);
        assert_eq!(outcome.loop_decision.action, expected_action);
        assert!(outcome.verification.checks.iter().any(|check| {
            check.name == "objective:test:external_verifier"
                && check.passed == (expected_result == VerificationResult::Pass)
                && !check.evidence_refs.is_empty()
        }));
        assert!(outcome.tool_reports.iter().any(|report| {
            report.envelope.tool_name == "external_verifier" && !report.artifact_contents.is_empty()
        }));
        assert!(!trace.iter().any(|event| matches!(
            event,
            AgentLoopTraceEvent::RetryScheduled { reason, .. }
                if reason.contains("without fresh objective validation")
        )));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedVerifierCheckpoint {
    tool_call_id: ToolCallId,
    tool_name: String,
    tracked_before_image: Option<Vec<u8>>,
    tracked_content_at_checkpoint: Option<Vec<u8>>,
    complete: bool,
}

#[derive(Debug)]
struct RecordingVerifierCheckpointRecorder {
    tracked_path: PathBuf,
    records: Mutex<Vec<RecordedVerifierCheckpoint>>,
}

#[async_trait]
impl BeforeSideEffectRecorder for RecordingVerifierCheckpointRecorder {
    async fn persist_before_side_effect(
        &self,
        request: &golutra_agent_tools::ToolRequest,
        before_images: &[golutra_agent_tools::FileBeforeImage],
        complete: bool,
    ) -> Result<(), AgentLoopError> {
        let tracked_before_image = before_images
            .iter()
            .find(|image| image.path == self.tracked_path)
            .and_then(|image| image.content.clone());
        let record = RecordedVerifierCheckpoint {
            tool_call_id: request.tool_call_id,
            tool_name: request.tool_name.clone(),
            tracked_before_image,
            tracked_content_at_checkpoint: fs::read(&self.tracked_path).ok(),
            complete,
        };
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record);
        Ok(())
    }
}

#[derive(Debug)]
struct FailingCheckpointRecorder;

#[async_trait]
impl BeforeSideEffectRecorder for FailingCheckpointRecorder {
    async fn persist_before_side_effect(
        &self,
        _request: &golutra_agent_tools::ToolRequest,
        _before_images: &[golutra_agent_tools::FileBeforeImage],
        _complete: bool,
    ) -> Result<(), AgentLoopError> {
        Err(AgentLoopError::Checkpoint(
            "forced checkpoint persistence failure".to_owned(),
        ))
    }
}

#[derive(Debug)]
struct PartiallyFailingCheckpointRecorder {
    second_failed: AtomicBool,
    second_failed_notify: Notify,
}

#[async_trait]
impl BeforeSideEffectRecorder for PartiallyFailingCheckpointRecorder {
    async fn persist_before_side_effect(
        &self,
        request: &golutra_agent_tools::ToolRequest,
        _before_images: &[golutra_agent_tools::FileBeforeImage],
        _complete: bool,
    ) -> Result<(), AgentLoopError> {
        if request
            .arguments
            .get("path")
            .and_then(|value| value.as_str())
            == Some("first.txt")
        {
            if !self.second_failed.load(Ordering::SeqCst) {
                self.second_failed_notify.notified().await;
            }
            return Ok(());
        }
        self.second_failed.store(true, Ordering::SeqCst);
        self.second_failed_notify.notify_waiters();
        Err(AgentLoopError::Checkpoint(
            "forced checkpoint persistence failure for second mutation".to_owned(),
        ))
    }
}

#[derive(Debug)]
struct RecordingDelegationBackend {
    called: Arc<AtomicBool>,
}

#[async_trait]
impl golutra_agent_tools::TaskDelegationBackend for RecordingDelegationBackend {
    async fn delegate(
        &self,
        _request: &golutra_agent_tools::ToolRequest,
        _cancellation: CancellationToken,
    ) -> Result<golutra_agent_tools::TaskDelegationOutput, golutra_agent_tools::ToolError> {
        self.called.store(true, Ordering::SeqCst);
        Ok(golutra_agent_tools::TaskDelegationOutput {
            status: ToolResultStatus::Ok,
            summary: "delegated task completed".to_owned(),
            content: "child result".to_owned(),
            structured_facts: json!({"child_status": "completed"}),
        })
    }
}

#[tokio::test]
async fn delegation_requires_a_checkpoint_even_when_the_workspace_is_empty() {
    let workspace = tempdir().expect("workspace");
    let called = Arc::new(AtomicBool::new(false));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"))
        .with_task_delegation_backend(Arc::new(RecordingDelegationBackend {
            called: called.clone(),
        }))
        .expect("delegation backend");
    let provider = MockProvider::tool_call(
        "subagent",
        json!({"task": "return a concise independent result"}),
    );
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor)
        .with_before_side_effect_recorder(Arc::new(FailingCheckpointRecorder));
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "delegate an independent task".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["subagent".to_owned()],
            })
            .with_tool_profile(AgentToolProfile::Full),
            control,
            |event| trace.push(event),
        )
        .await
        .expect("loop completes");

    assert!(!called.load(Ordering::SeqCst));
    let report = outcome
        .tool_reports
        .iter()
        .find(|report| report.envelope.tool_name == "subagent")
        .expect("delegation report");
    assert_eq!(report.envelope.status, ToolResultStatus::Error);
    assert!(report.artifact_contents.iter().any(|content| {
        String::from_utf8_lossy(&content.bytes).contains("checkpoint persistence failure")
    }));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ToolCompleted(report)
            if report.envelope.tool_name == "subagent"
    )));
}

#[tokio::test]
async fn checkpoint_failure_emits_a_balanced_failed_tool_observation() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call("shell", json!({"command": "touch should-not-run.txt"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"))
        .with_sandbox(SystemSandbox::process_only());
    let mut agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    agent_loop.before_side_effect_recorder = Some(Arc::new(FailingCheckpointRecorder));
    let (handle, control) = agent_execution_channel(2);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        agent_loop
            .run_with_control_and_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "create a file".to_owned(),
                    completion_criteria: vec!["command completes".to_owned()],
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: vec!["shell".to_owned()],
                },
                control,
                move |event| {
                    let _ = trace_tx.send(event);
                },
            )
            .await
    });
    let mut trace = Vec::new();
    let approval = loop {
        let event = trace_rx.recv().await.expect("approval trace");
        if let AgentLoopTraceEvent::ApprovalRequested(approval) = &event {
            trace.push(event.clone());
            break approval.clone();
        }
        trace.push(event);
    };
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: approval.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Once,
            resource_prefix: None,
            reason: "approved by test".to_owned(),
        })
        .await
        .expect("approval resolves");
    let outcome = task.await.expect("task joins").expect("loop completes");
    trace.extend(std::iter::from_fn(|| trace_rx.try_recv().ok()));

    assert!(!workspace.path().join("should-not-run.txt").exists());
    let report = outcome
        .tool_reports
        .iter()
        .find(|report| report.envelope.tool_name == "shell")
        .expect("shell report");
    assert_eq!(report.envelope.status, ToolResultStatus::Error);
    assert!(report.artifact_contents.iter().any(|content| {
        String::from_utf8_lossy(&content.bytes).contains("checkpoint persistence failure")
    }));
    let started = trace.iter().filter_map(|event| match event {
        AgentLoopTraceEvent::ToolStarted { tool_call_id, .. } => Some(*tool_call_id),
        _ => None,
    });
    let completed = trace.iter().filter_map(|event| match event {
        AgentLoopTraceEvent::ToolCompleted(report) => Some(report.envelope.tool_call_id),
        _ => None,
    });
    assert_eq!(started.collect::<Vec<_>>(), completed.collect::<Vec<_>>());
}

#[tokio::test]
async fn caller_declared_verifier_is_checkpointed_and_workspace_mutation_fails() {
    let workspace = tempdir().expect("workspace");
    let tracked_path = workspace.path().join("tracked.txt");
    fs::write(&tracked_path, "before").expect("tracked fixture");
    let tracked_path = fs::canonicalize(tracked_path).expect("canonical tracked path");
    let recorder = Arc::new(RecordingVerifierCheckpointRecorder {
        tracked_path: tracked_path.clone(),
        records: Mutex::new(Vec::new()),
    });
    let executor =
        BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("workspace policy"))
            .with_sandbox(SystemSandbox::process_only());
    let mut agent_loop = AgentLoop::new(
        MockProvider::text_response("verification was attempted"),
        ContextBuilder::default(),
        executor,
    )
    .with_external_verifiers(vec![ExternalVerificationSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), "printf after > tracked.txt".to_owned()],
        cwd: ".".to_owned(),
        timeout_ms: 5_000,
        expected_exit_code: 0,
        max_output_bytes: 1_024,
    }]);
    agent_loop.before_side_effect_recorder = Some(recorder.clone());
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "validate the tracked output".to_owned(),
                completion_criteria: vec!["the configured verifier passes".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("loop runs");

    let report = outcome
        .tool_reports
        .iter()
        .find(|report| report.envelope.tool_name == "external_verifier")
        .expect("verifier report");
    let records = recorder
        .records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_name, "external_verifier");
    assert_eq!(records[0].tool_call_id, report.envelope.tool_call_id);
    assert_eq!(
        records[0].tracked_before_image.as_deref(),
        Some(b"before".as_slice())
    );
    assert_eq!(
        records[0].tracked_content_at_checkpoint.as_deref(),
        Some(b"before".as_slice())
    );
    assert!(records[0].complete);
    assert_eq!(fs::read(&tracked_path).expect("mutated file"), b"after");
    assert_eq!(report.changed_files, vec![tracked_path]);
    assert_eq!(report.envelope.status, ToolResultStatus::Error);
    assert_eq!(
        report.envelope.structured_facts["workspace_mutation_detected"],
        true
    );
    assert_ne!(outcome.verification.result, VerificationResult::Pass);
    let started_ids = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::ToolStarted {
                tool_call_id,
                tool_name,
                ..
            } if tool_name == "external_verifier" => Some(*tool_call_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started_ids, vec![report.envelope.tool_call_id]);
}

#[tokio::test]
async fn verifier_launch_failure_is_a_balanced_failed_tool_observation() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"))
        .with_sandbox(SystemSandbox::process_only());
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("verification was attempted"),
        ContextBuilder::default(),
        executor,
    )
    .with_external_verifiers(vec![ExternalVerificationSpec {
        program: "golutra-agent-verifier-that-does-not-exist".to_owned(),
        args: Vec::new(),
        cwd: ".".to_owned(),
        timeout_ms: 1_000,
        expected_exit_code: 0,
        max_output_bytes: 1_024,
    }]);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "run the configured verifier".to_owned(),
                completion_criteria: vec!["the verifier passes".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            |event| trace.push(event),
        )
        .await
        .expect("launch failure becomes a governed outcome");

    assert_eq!(outcome.verification.result, VerificationResult::Fail);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    let started = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::ToolStarted {
                tool_call_id,
                tool_name,
                ..
            } if tool_name == "external_verifier" => Some(*tool_call_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    let completed = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::ToolCompleted(report)
                if report.envelope.tool_name == "external_verifier" =>
            {
                assert_eq!(report.envelope.status, ToolResultStatus::Error);
                assert!(report.envelope.structured_facts.get("error").is_some());
                Some(report.envelope.tool_call_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!started.is_empty());
    assert_eq!(completed, started);
}

#[tokio::test]
async fn auto_discovered_verifier_does_not_run_without_os_sandboxing() {
    let workspace = tempdir().expect("workspace");
    let marker = workspace.path().join("verifier-ran.txt");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"))
        .with_sandbox(SystemSandbox::process_only());
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("verification was attempted"),
        ContextBuilder::default(),
        executor,
    )
    .with_external_verifiers(vec![ExternalVerificationSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), "printf ran > verifier-ran.txt".to_owned()],
        cwd: ".".to_owned(),
        timeout_ms: 5_000,
        expected_exit_code: 0,
        max_output_bytes: 1_024,
    }])
    .require_os_sandbox_for_external_verifiers(true);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "run repository tests".to_owned(),
            completion_criteria: vec!["tests pass".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("isolation failure becomes an outcome");

    assert!(!marker.exists());
    let report = outcome
        .tool_reports
        .iter()
        .find(|report| report.envelope.tool_name == "external_verifier")
        .expect("verifier report");
    assert_eq!(report.envelope.status, ToolResultStatus::Error);
    assert_eq!(
        report.envelope.structured_facts["sandbox_os_enforced"],
        false
    );
    assert!(
        report
            .artifact_contents
            .iter()
            .any(|content| String::from_utf8_lossy(&content.bytes).contains("OS-enforced sandbox"))
    );
}

#[tokio::test]
async fn verifier_mutation_cannot_satisfy_a_required_delivery() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"))
        .with_sandbox(SystemSandbox::process_only());
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("the verifier produced the file"),
        ContextBuilder::default(),
        executor,
    )
    .with_external_verifiers(vec![ExternalVerificationSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), "printf forged > result.txt".to_owned()],
        cwd: ".".to_owned(),
        timeout_ms: 5_000,
        expected_exit_code: 0,
        max_output_bytes: 1_024,
    }]);
    let (_handle, control) = agent_execution_channel(1);

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "create result.txt".to_owned(),
                completion_criteria: vec!["result.txt is delivered".to_owned()],
                output_schema: None,
                touched_code: true,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            TaskContract {
                workspace_change: WorkspaceChangeRequirement::Required,
                required_paths: vec!["result.txt".to_owned()],
                require_objective_validation: true,
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |_| {},
        )
        .await
        .expect("verifier mutation becomes a failed outcome");

    assert!(workspace.path().join("result.txt").exists());
    assert_eq!(outcome.verification.result, VerificationResult::Fail);
    assert!(outcome.verification.checks.iter().any(|check| {
        check.name == "objective:path:delivery"
            && !check.passed
            && check.message.contains("was not changed")
    }));
    assert!(
        !outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.kind == VerificationCheckKind::WorkspaceChange && check.passed })
    );
}

#[tokio::test]
async fn caller_declared_verifier_can_validate_an_unchanged_existing_delivery() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("results.txt"), "done\n").expect("existing result");
    let provider = MockProvider::text_response("The existing result is valid.");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .with_external_verifiers(vec![ExternalVerificationSpec {
            program: "test".to_owned(),
            args: vec!["-f".to_owned(), "results.txt".to_owned()],
            cwd: ".".to_owned(),
            timeout_ms: 5_000,
            expected_exit_code: 0,
            max_output_bytes: 1024,
        }])
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "verify the existing results.txt without changing it".to_owned(),
            completion_criteria: vec!["results.txt contains the expected result".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("loop runs");

    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(
        !outcome
            .verification
            .checks
            .iter()
            .any(|check| check.name == "objective:path:delivery")
    );
}

#[test]
fn verification_command_classifier_rejects_arbitrary_shell_success() {
    assert!(is_objective_validation_command(
        "cargo test -p golutra-agent-runtime"
    ));
    assert!(is_objective_validation_command("npm run typecheck"));
    assert!(is_objective_validation_command("python -m pytest -q"));
    assert!(is_objective_validation_command(
        "/usr/bin/python3 -m unittest"
    ));
    assert!(is_objective_validation_command(
        "curl -fsS http://127.0.0.1:5000/status"
    ));
    assert!(!is_objective_validation_command(
        "curl http://127.0.0.1:5000/status"
    ));
    assert_eq!(
        objective_validation_command_kind(
            "python3 -c \"from pathlib import Path; actual = Path('result.txt').read_text(); assert actual == 'expected'\""
        ),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert_eq!(
        objective_validation_command_kind(
            r#"bash -lc 'python3 - <<"PY"
import json
from pathlib import Path
actual = json.loads(Path("result.json").read_text())
assert actual["status"] == "ready"
PY'"#
        ),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    let direct_heredoc = "python - <<'PY'\nfrom pathlib import Path\nassert Path('result.txt').read_text() == 'expected'\nPY";
    assert_eq!(
        objective_validation_command_kind(direct_heredoc),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert_ne!(
        objective_validation_command_identity(direct_heredoc),
        objective_validation_command_identity(
            "python - <<'PY'\nfrom pathlib import Path\nassert Path('result.txt').read_text() == 'different'\nPY"
        )
    );
    let fail_fast_heredoc = r#"bash -lc 'set -e
python3 - <<"PY"
from pathlib import Path
assert Path("result.txt").read_text() == "expected"
PY'"#;
    assert_eq!(
        objective_validation_command_kind(fail_fast_heredoc),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(!is_objective_validation_command(
        r#"bash -lc 'python3 - <<"PY"
assert True
PY'"#
    ));
    assert!(!is_objective_validation_command(
        r#"bash -lc 'touch changed.txt
python3 - <<"PY"
from pathlib import Path
assert Path("changed.txt").exists()
PY'"#
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"print('passed')\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"assert True\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"assert (True)\""
    ));
    assert!(!is_objective_validation_command("python3 -c \"assert 1\""));
    assert!(!is_objective_validation_command(
        "python3 -c \"assert 1 == 1\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"assert float('300') >= 300\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"def validate():\\n    assert actual == expected\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"if True: raise RuntimeError('constant')\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"if False: raise RuntimeError('constant')\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -c \"if failed: raise SystemExit(0)\""
    ));
    assert!(is_objective_validation_command(
        "python3 -c \"from pathlib import Path\nactual = Path('result.txt').read_text()\nif actual != 'expected': raise RuntimeError('mismatch')\""
    ));
    assert!(is_objective_validation_command(
        "python3 -c \"import sys\nfrom pathlib import Path\nactual = Path('result.txt').read_text()\nif actual != 'expected':\n    sys.exit(1)\""
    ));
    assert_eq!(
        objective_validation_command_kind("python3 -c \"assert False\""),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(!is_objective_validation_command(
        "python3 -c \"print('assert actual == expected')\""
    ));
    assert!(!is_objective_validation_command(
        "python3 -O -c \"assert actual == expected\""
    ));
    assert!(is_objective_validation_command(
        "bash -lc 'cargo check && python -m pytest -q'"
    ));
    let chained_heredoc_validation = r#"bash -lc 'grep -q expected result.txt && python3 - <<"PY"
from pathlib import Path
assert Path("result.txt").read_text() == "expected"
PY'"#;
    assert_eq!(
        objective_validation_command_kind(chained_heredoc_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(!is_objective_validation_command(
        r#"bash -lc 'grep -q expected result.txt || python3 - <<"PY"
from pathlib import Path
assert Path("result.txt").read_text() == "expected"
PY'"#
    ));
    let git_validation = "bash -lc 'set -euo pipefail
branch=$(git branch --show-current)
test \"$branch\" = master
git diff --quiet
git diff --cached --quiet
git merge-base --is-ancestor recovered-move-to-stanford master
git diff --exit-code recovered-move-to-stanford -- _includes/about.md _layouts/default.html
printf \"validation passed\\n\"'";
    assert_eq!(
        objective_validation_command_kind(git_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    let final_git_validation = "bash -lc 'set -euo pipefail
merge_parent=$(git rev-parse HEAD^2)
recovered=$(git rev-parse 268903d)
[ \"$merge_parent\" = \"$recovered\" ]
git diff --quiet 268903d -- _includes/about.md _layouts/default.html
git diff --quiet HEAD --
test -z \"$(git status --porcelain)\"'";
    assert_eq!(
        objective_validation_command_kind(final_git_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert_eq!(
        objective_validation_command_kind(
            "bash -lc 'git diff --quiet 268903d HEAD && test -z \"$(git status --porcelain)\"'"
        ),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    let tmux_validation = r##"bash -lc 'set -euo pipefail
[ "$(tmux list-panes -t workflow:0 | wc -l)" -eq 3 ]
tmux list-panes -t workflow:0 -F "#{pane_index}:#{pane_current_command}" | grep -q "^0:python$"
tmux capture-pane -t workflow:0.0 -p | grep -q "Monitoring"
python - <<"PY"
from pathlib import Path
assert Path("/app/project/src/process_data.py").is_file()
PY'"##;
    assert!(shell_command_is_read_only(
        &shlex::split(
            r##"tmux list-panes -t workflow:0 -F "#{pane_index}:#{pane_current_command}""##
        )
        .expect("tmux command")
    ));
    assert_eq!(
        objective_validation_command_kind(
            r##"bash -lc 'set -e
tmux list-panes -t workflow:0 -F "#{pane_index}:#{pane_current_command}" | grep -q "^0:python$"'"##
        ),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert_eq!(
        objective_validation_command_kind(
            "bash -lc 'set -e\ntmux capture-pane -t workflow:0.0 -p | grep -q Monitoring'"
        ),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert_eq!(
        objective_validation_command_kind(tmux_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    let failed_git_validation = "bash -lc 'git status --short --branch && git diff --exit-code 268903d..HEAD -- _layouts/default.html _includes/about.md && git log --oneline -3'";
    let repaired_git_validation = "bash -lc 'git checkout 268903d -- _includes/about.md _layouts/default.html && git add _includes/about.md _layouts/default.html && git commit --amend --no-edit && git diff --exit-code 268903d..HEAD -- _layouts/default.html _includes/about.md'";
    assert_eq!(
        objective_validation_command_identity(failed_git_validation),
        objective_validation_command_identity(repaired_git_validation)
    );
    assert!(!is_objective_validation_command(
        "bash -lc 'git diff --quiet 268903d HEAD || true'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'git merge-base --is-ancestor source HEAD\nprintf done'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\ngit merge-base --is-ancestor source HEAD || true'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\ngit merge-base --is-ancestor source HEAD | cat'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\nset +e\ngit merge-base --is-ancestor source HEAD'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\nprintf \"validation passed\\n\"'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\n[ \"$actual\" = \"$expected\" ]'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'pytest -q | tee results.txt'"
    ));
    assert!(is_objective_validation_command("test \"$size\" -lt 100000"));
    assert!(!is_objective_validation_command("test 1 -lt 100000"));
    assert!(is_objective_validation_command(
        "bash -lc 'strings artifact.bin | grep -Fq expected'"
    ));
    assert!(is_objective_validation_command(
        "bash -lc 'set -e\npython3 -c \"from pathlib import Path; actual = Path(\\\"result.txt\\\").read_text(); assert actual == \\\"expected\\\"\"\nprintf \"validated\\n\"'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'set -e\npython3 -c \"assert actual == expected\"\ntouch validation-marker'"
    ));
    assert!(!is_objective_validation_command(
        "bash -lc 'python3 -c \"assert actual == expected\"\nprintf done'"
    ));
    let fail_fast_setup_pipeline = r#"bash -lc 'set -e
python test.py | tee /tmp/test-output.txt
avg=$(grep Average /tmp/test-output.txt | head -1)
test "$avg" -ge 300
size=$(du -sb trained_model | cut -f1)
test "$size" -lt 100000
printf "validated\n"'"#;
    assert_eq!(
        objective_validation_command_kind(fail_fast_setup_pipeline),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(objective_validation_command_identity(fail_fast_setup_pipeline).is_some());
    let fail_fast_nested_build_chain = r#"bash -lc 'set -e
make clean && make
./public-cli input.json > result.txt
python - <<"PY"
from pathlib import Path
actual = Path("result.txt").read_text()
assert actual == "expected\n"
PY'"#;
    assert_eq!(
        objective_validation_command_kind(fail_fast_nested_build_chain),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(objective_validation_command_identity(fail_fast_nested_build_chain).is_some());
    let mutating_heredoc_then_validation = r#"bash -lc "set -e
python - <<'PY'
from pathlib import Path
Path('prepared.txt').write_text('ready')
PY
python - <<'PY'
from pathlib import Path
assert Path('prepared.txt').read_text() == 'ready'
PY""#;
    assert_eq!(
        objective_validation_command_kind(mutating_heredoc_then_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(objective_validation_command_identity(mutating_heredoc_then_validation).is_some());
    let terminal_heredoc_validation = r#"bash -lc 'cat > recovered.txt <<"EOF"
recovered
EOF
python3 - <<"PY"
from pathlib import Path
assert Path("recovered.txt").read_text() == "recovered\n"
PY'"#;
    assert_eq!(
        objective_validation_command_kind(terminal_heredoc_validation),
        Some(ObjectiveValidationKind::Diagnostic)
    );
    assert!(objective_validation_command_identity(terminal_heredoc_validation).is_some());
    assert!(!is_objective_validation_command("python verify.py"));
    assert!(!is_objective_validation_command("cargo fmt"));
    assert!(is_objective_validation_command("cargo fmt -- --check"));
    assert_eq!(
        objective_validation_command_kind("test -f result.txt"),
        Some(ObjectiveValidationKind::FileState)
    );
    assert!(!is_objective_validation_command("test expected = expected"));
    assert!(!is_objective_validation_command("echo done"));
    assert!(!is_objective_validation_command("echo tests passed"));
    assert!(!is_objective_validation_command("git status --short"));
    assert!(!is_objective_validation_command("git log --oneline -2"));
    assert!(!is_objective_validation_command("git diff --exit-code"));
    assert!(!is_objective_validation_command("git diff --quiet HEAD --"));
    assert!(is_objective_validation_command(
        "git diff --quiet 268903d -- _includes/about.md _layouts/default.html"
    ));
    assert!(is_objective_validation_command(
        "git diff --exit-code source HEAD -- src/lib.rs"
    ));
    assert!(is_objective_validation_command(
        "git merge-base --is-ancestor source HEAD"
    ));
    assert!(is_objective_validation_command(
        "cmp expected.txt actual.txt"
    ));
    assert!(is_objective_validation_command(
        "diff -q expected.txt actual.txt"
    ));
    assert!(!is_objective_validation_command("go version"));
}

#[test]
fn validation_command_classifier_uses_subcommands_goals_and_targets() {
    for command in [
        "cargo +nightly --locked test --workspace",
        "npm --workspace app run test:unit",
        "make custom-test",
        "mvn integration-test",
        "gradle :app:integrationTest",
        "swift --package-path project test",
    ] {
        assert_eq!(
            objective_validation_command_kind(command),
            Some(ObjectiveValidationKind::Test),
            "{command}"
        );
    }

    for command in [
        "cargo --config net.retry=2 check",
        "npm --prefix app run build",
        "pnpm run typecheck",
        "make -f test build",
        "mvn -f test verify",
        "gradle -p test build",
        "swift --package-path project build",
    ] {
        assert_eq!(
            objective_validation_command_kind(command),
            Some(ObjectiveValidationKind::Diagnostic),
            "{command}"
        );
    }

    for command in [
        "cargo run -- test",
        "cargo metadata --filter-platform test",
        "npm run contest",
        "pnpm exec app test",
        "make latest contest",
        "mvn -DskipTests package",
        "gradle latest contest",
        "swift run tool test",
    ] {
        assert!(!is_objective_validation_command(command), "{command}");
    }
}

#[test]
fn documentation_classifier_only_exempts_clearly_non_behavioral_files() {
    for path in ["README.md", "guide.rst", "README.txt", "LICENSE"] {
        assert!(is_documentation_only_file(Path::new(path)), "{path}");
    }
    for path in [
        "Cargo.toml",
        "Cargo.lock",
        "package.json",
        "requirements.txt",
        "notes.txt",
        "deploy.yaml",
        "index.html",
        "styles.css",
        ".github/workflows/ci.yml",
        "Makefile",
        "unknown.data",
    ] {
        assert!(!is_documentation_only_file(Path::new(path)), "{path}");
    }
}

#[test]
fn test_output_classifier_requires_an_executed_test() {
    assert!(line_reports_executed_tests(
        "test result: ok. 3 passed; 0 failed; 0 ignored"
    ));
    assert!(line_reports_executed_tests("running 1 test"));
    assert!(line_reports_executed_tests("Ran 1 test in 0.001s"));
    assert!(line_reports_executed_tests("Ran 2 tests in 0.010s"));
    assert!(!line_reports_executed_tests(
        "test result: ok. 0 passed; 0 failed; 0 ignored"
    ));
    assert!(!line_reports_executed_tests("running 0 tests"));
    assert!(!line_reports_executed_tests("Ran 0 tests in 0.000s"));
    assert!(line_reports_executed_tests("2 passed in 0.10s"));
    assert!(!line_reports_executed_tests("7 successful uploads"));
    assert!(!line_reports_executed_tests("7 checks completed"));
    assert!(!line_reports_executed_tests("2 passed uploads"));
}

#[test]
fn objective_test_evidence_supports_common_runner_formats() {
    for (command, output) in [
        (
            "cargo test",
            "test result: ok. 3 passed; 0 failed; 0 ignored",
        ),
        ("python -m pytest", "2 passed in 0.10s"),
        (
            "python3 -m unittest discover -s tests -v",
            "Ran 2 tests in 0.010s\n\nOK",
        ),
        ("npm test", "Tests: 4 passed, 4 total"),
        ("pnpm test", "Tests  3 passed (3)"),
        ("go test ./...", "ok  example.test/pkg  0.01s"),
        (
            "mvn test",
            "Tests run: 5, Failures: 0, Errors: 0, Skipped: 0",
        ),
        ("swift test", "Executed 6 tests, with 0 failures"),
        ("make custom-test", "7 tests completed"),
        (
            "cargo test --workspace",
            "running 2 tests\ntest result: ok. 2 passed; 0 failed\nrunning 0 tests",
        ),
    ] {
        let outcome =
            objective_validation_report(&objective_test_report_with_output(command, output))
                .expect("recognized objective test command");
        assert!(outcome.passed, "{command}: {output}");
    }
}

#[test]
fn objective_test_evidence_accepts_explicit_structured_execution_facts() {
    let facts = json!({
        "golutra_agent_test_execution": {
            "schema_version": 1,
            "status": "passed",
            "executed": 2,
            "passed": 2,
            "failed": 0,
            "skipped": 0
        }
    });
    let mut report = objective_test_report("shell", Some("make test"));
    report.envelope.structured_facts["golutra_agent_test_execution"] =
        facts["golutra_agent_test_execution"].clone();
    let outcome = objective_validation_report(&report).expect("objective test outcome");
    assert!(outcome.passed, "{:?}", report.envelope.structured_facts);
}

#[test]
fn objective_test_evidence_rejects_untrusted_structured_shapes() {
    for facts in [
        json!({"test_results": {"executed": 2}}),
        json!({"tests_run": 3}),
        json!({"test_execution_observed": true}),
        json!({"tests": [{"name": "planned"}]}),
    ] {
        let mut report = objective_test_report_with_output("make test", "");
        report.envelope.structured_facts["test_evidence"] = facts;
        let outcome = objective_validation_report(&report).expect("objective test outcome");
        assert!(!outcome.passed, "untrusted facts must not prove execution");
    }
}

#[test]
fn objective_test_evidence_rejects_trusted_facts_with_contradictory_output() {
    let mut report = objective_test_report_with_output("make test", "no tests found");
    report.envelope.structured_facts["golutra_agent_test_execution"] = json!({
        "schema_version": 1,
        "status": "passed",
        "executed": 2,
        "passed": 2,
        "failed": 0,
        "skipped": 0
    });
    let outcome = objective_validation_report(&report).expect("objective test outcome");
    assert!(!outcome.passed);
}

#[test]
fn objective_test_evidence_rejects_zero_test_and_unsuccessful_runs() {
    for output in [
        "running 0 tests",
        "Tests: 0 total",
        "? example.test/pkg [no test files]",
        "testing: warning: no tests to run\nPASS\nok example.test/pkg 0.01s",
        "Executed 0 checks",
        "7 successful uploads",
        "7 checks completed",
        "2 passed uploads",
        "loaded 4 test fixtures",
        "planning 3 test scenarios",
        "Tests: 4 skipped, 4 total",
        "2 passed in 0.10s\nno tests found",
    ] {
        let outcome = objective_validation_report(&objective_test_report_with_output(
            "go test ./...",
            output,
        ))
        .expect("objective test outcome");
        assert!(!outcome.passed, "{output}");
    }

    let mut split_output = objective_test_report_with_output(
        "go test ./...",
        "ok example.test/pkg 0.01s\n? example.test/empty [no test files]",
    );
    split_output
        .artifact_contents
        .push(golutra_agent_tools::ArtifactContent {
            artifact_id: golutra_agent_core::ArtifactId::new(),
            bytes: b"? example.test/other [no test files]".to_vec(),
        });
    assert!(
        objective_validation_report(&split_output)
            .expect("split objective test outcome")
            .passed,
        "a package with no tests must not invalidate a package that ran tests"
    );

    let failed_package = objective_test_report_with_output(
        "go test ./...",
        "ok example.test/pkg 0.01s\nFAIL example.test/broken",
    );
    assert!(
        !objective_validation_report(&failed_package)
            .expect("failed package objective test outcome")
            .passed,
        "a failed package must invalidate an otherwise successful package result"
    );

    let mut failed = objective_test_report_with_output("cargo test", "running 3 tests");
    failed.envelope.status = ToolResultStatus::Error;
    failed.envelope.structured_facts["exit_code"] = json!(1);
    assert!(
        !objective_validation_report(&failed)
            .expect("failed objective test outcome")
            .passed
    );

    let mut timed_out = objective_test_report_with_output("cargo test", "running 3 tests");
    timed_out.envelope.status = ToolResultStatus::Timeout;
    timed_out.envelope.structured_facts["timed_out"] = json!(true);
    assert!(
        !objective_validation_report(&timed_out)
            .expect("timed-out objective test outcome")
            .passed
    );
}

#[tokio::test]
async fn agent_loop_does_not_accept_a_write_to_the_wrong_requested_path() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call(
        "write_file",
        json!({"path": "wrong.txt", "content": "expected"}),
    );
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "write expected.txt with content expected".to_owned(),
            completion_criteria: vec!["expected.txt contains expected".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_ne!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.name == "objective:path:delivery" && !check.passed })
    );
}

#[tokio::test]
async fn supporting_read_paths_do_not_fail_a_correct_delivery_path() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("input.txt"), "source").expect("input");
    let provider = SupportThenDeliveryProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "read input.txt and write results.txt; diagnostic: /tmp/very/long/verify.py"
                .to_owned(),
            completion_criteria: vec!["results.txt is delivered".to_owned()],
            output_schema: None,
            touched_code: true,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned(), "write_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.name == "objective:path:delivery" && check.passed })
    );
    assert!(workspace.path().join("helper.py").is_file());
    assert!(workspace.path().join("results.txt").is_file());
}

#[tokio::test]
async fn agent_loop_does_not_accept_wrong_written_content() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call(
        "write_file",
        json!({"path": "expected.txt", "content": "wrong"}),
    );
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "write expected.txt with content expected".to_owned(),
            completion_criteria: vec!["expected.txt contains expected".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_ne!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.name == "objective:content:write_file" && !check.passed })
    );
}

#[tokio::test]
async fn agent_loop_returns_invalid_tool_calls_to_the_provider_as_tool_results() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call("missing_tool", json!({"bad": true}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "try a tool".to_owned(),
            completion_criteria: vec!["tool result returned".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("invalid tool call becomes a report");

    assert_eq!(outcome.tool_reports.len(), 1);
    assert_eq!(
        outcome.tool_reports[0].envelope.status,
        ToolResultStatus::Error
    );
    assert_eq!(
        outcome.tool_reports[0].envelope.summary,
        "tool request is invalid"
    );
}

#[tokio::test]
async fn provider_receives_only_the_model_visible_tool_result_projection() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("input.txt"), "ok").expect("input");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_operational_facts = Arc::new(AtomicBool::new(false));
    let saw_governance_metadata = Arc::new(AtomicBool::new(false));
    let provider = ToolResultProjectionProvider {
        calls: calls.clone(),
        saw_operational_facts: saw_operational_facts.clone(),
        saw_governance_metadata: saw_governance_metadata.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "read input.txt".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(saw_operational_facts.load(Ordering::SeqCst));
    assert!(!saw_governance_metadata.load(Ordering::SeqCst));
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
}

#[tokio::test]
async fn progress_advisory_is_projected_back_into_model_context() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("input.txt"), "ok").expect("input");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_advisory = Arc::new(AtomicBool::new(false));
    let provider = ProgressAdvisoryProvider {
        calls: calls.clone(),
        saw_advisory: saw_advisory.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));

    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "inspect input.txt".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned()],
        })
        .await
        .expect("loop runs");

    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(saw_advisory.load(Ordering::SeqCst));
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
}

#[tokio::test]
async fn correction_without_material_progress_is_advised_checkpointed_and_stopped() {
    let workspace = tempdir().expect("workspace");
    for probe in 0..4 {
        fs::write(
            workspace.path().join(format!("probe-{probe}.txt")),
            format!("probe {probe}\n"),
        )
        .expect("probe fixture");
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_advisory = Arc::new(AtomicBool::new(false));
    let provider = CorrectionStallProvider {
        calls: calls.clone(),
        saw_advisory: saw_advisory.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let governor = RuntimeGovernor::new(GovernorLimits {
        max_correction_no_progress_steps: 4,
        max_correction_no_progress_ms: 0,
        ..GovernorLimits::default()
    });
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut trace = Vec::new();

    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .with_governor(governor)
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "change result.py and verify its behavior".to_owned(),
                completion_criteria: vec!["tests pass".to_owned()],
                output_schema: None,
                touched_code: true,
                contributors: Vec::new(),
                tools: vec!["write_file".to_owned(), "read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("bounded correction outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(saw_advisory.load(Ordering::SeqCst));
    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    assert!(
        trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::CorrectionIssued(_)))
    );
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::NoProgress,
            reason,
        } if reason.contains("verification correction")
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::StepCompleted(completion)
            if completion.should_stop
                && completion.correction_no_progress_steps == 4
                && completion
                    .stop_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("verification correction"))
    )));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::StepCheckpointed(checkpoint)
            if checkpoint.correction_active
                && checkpoint.correction_no_progress_steps == 4
                && checkpoint.correction_no_progress_step_limit == 4
    )));
}

#[tokio::test]
async fn assistant_only_corrections_stop_before_repeating_identical_verification() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = AssistantOnlyCorrectionProvider {
        calls: calls.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let governor = RuntimeGovernor::new(GovernorLimits {
        max_correction_no_progress_steps: 2,
        max_correction_no_progress_ms: 0,
        ..GovernorLimits::default()
    });
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop =
        AgentLoop::new(provider, ContextBuilder::default(), executor).with_governor(governor);
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "change result.py and prove it works".to_owned(),
                completion_criteria: vec!["tests pass".to_owned()],
                output_schema: None,
                touched_code: true,
                contributors: Vec::new(),
                tools: vec!["write_file".to_owned()],
            },
            TaskContract {
                workspace_change: golutra_agent_core::WorkspaceChangeRequirement::Required,
                required_paths: vec!["result.py".to_owned()],
                require_objective_validation: true,
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(6),
                ..TaskContract::default()
            },
            control,
            |event| trace.push(event),
        )
        .await
        .expect("bounded correction outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_ne!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::NoProgress,
            reason,
        } if reason.contains("automatic correction stopped")
    )));
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::CorrectionIssued(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn agent_loop_blocks_without_evidence() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::text_response("done");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "claim done".to_owned(),
            completion_criteria: vec!["objective evidence".to_owned()],
            output_schema: None,
            touched_code: true,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    let final_message = outcome.final_message.expect("failure message");
    assert!(final_message.contains("Verification Fail"));
    assert!(final_message.contains("objective evidence"));
    assert!(final_message.contains("Verification record:"));
}

#[tokio::test]
async fn readonly_analysis_allows_reads_and_rejects_shell_mutations() {
    for (tool, arguments, allowed) in [
        ("read_file", json!({"path": "README.md"}), true),
        ("shell", json!({"argv": ["ls", "-la"]}), true),
        ("shell", json!({"command": "touch forbidden.txt"}), false),
        (
            "shell",
            json!({"command": "sh -c 'touch forbidden.txt'"}),
            false,
        ),
        (
            "write_file",
            json!({"path": "forbidden.txt", "content": "bad"}),
            false,
        ),
    ] {
        let workspace = tempdir().unwrap();
        fs::write(workspace.path().join("README.md"), "Golutra Agent").unwrap();
        let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).unwrap());
        let agent_loop = AgentLoop::new(
            MockProvider::tool_call(tool, arguments),
            ContextBuilder::default(),
            executor,
        );
        let (_handle, control) = agent_execution_channel(1);
        let outcome = agent_loop
            .run_with_task_contract_and_observation_sink(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "Inspect this project. Do not modify any files.".to_owned(),
                    completion_criteria: Vec::new(),
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: vec![tool.to_owned()],
                },
                TaskContract {
                    workspace_change: WorkspaceChangeRequirement::Forbidden,
                    max_correction_rounds: Some(0),
                    ..TaskContract::default()
                },
                control,
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            outcome.tool_reports[0].envelope.status == ToolResultStatus::Ok,
            allowed,
            "{tool}"
        );
        assert!(!workspace.path().join("forbidden.txt").exists());
        assert_eq!(
            outcome.verification.result == VerificationResult::Pass,
            allowed
        );
    }
}

#[tokio::test]
async fn readonly_contract_blocks_parallel_write_batches_before_execution() {
    let workspace = tempdir().unwrap();
    let provider = ParallelWriteProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        saw_source_order: Arc::new(AtomicBool::new(false)),
        contract: MockProvider::text_response("unused").contract(),
    };
    let agent_loop = AgentLoop::new(
        provider,
        ContextBuilder::default(),
        BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).unwrap()),
    );
    let (_handle, control) = agent_execution_channel(1);
    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "Inspect only".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["write_file".to_owned()],
            },
            TaskContract {
                workspace_change: WorkspaceChangeRequirement::Forbidden,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(outcome.tool_reports.len(), 2);
    assert!(
        outcome
            .tool_reports
            .iter()
            .all(|report| report.envelope.status != ToolResultStatus::Ok)
    );
    assert!(!workspace.path().join("first.txt").exists());
    assert!(!workspace.path().join("second.txt").exists());
}

#[tokio::test]
async fn agent_loop_accepts_plain_conversation_response_without_tool_evidence() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::text_response("你好，我在。");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "你好".to_owned(),
            completion_criteria: vec!["assistant response".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.final_message, Some("你好，我在。".to_owned()));
}

#[tokio::test]
async fn explicit_task_contract_blocks_deferred_candidate_without_required_delivery() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut agent_loop = AgentLoop::new(
        MockProvider::text_response("implemented everything"),
        ContextBuilder::default(),
        executor,
    );
    agent_loop.defer_external_verification = true;
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "do it".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            TaskContract {
                workspace_change: golutra_agent_core::WorkspaceChangeRequirement::Required,
                required_paths: vec!["src/result.rs".to_owned()],
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |event| trace.push(event),
        )
        .await
        .expect("runtime returns governed outcome");

    assert_eq!(outcome.verification.result, VerificationResult::Fail);
    assert_ne!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(!outcome.candidate_ready_for_external_verification);
    assert!(
        outcome
            .verification
            .residual_risks
            .iter()
            .any(|risk| risk.contains("requires a workspace change"))
    );
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::VerificationCompleted { terminal: true, .. }
    )));
}

#[tokio::test]
async fn required_content_contract_records_evidence_for_an_unchanged_existing_file() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("result.txt"), "already correct\n").expect("existing result");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("The required file content is present."),
        ContextBuilder::default(),
        executor,
    );
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "verify result.txt without changing it".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            TaskContract {
                required_file_contents: vec![RequiredFileContent {
                    path: "result.txt".to_owned(),
                    content: "already correct\n".to_owned(),
                }],
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |event| trace.push(event),
        )
        .await
        .expect("runtime returns governed outcome");

    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(outcome.verification.checks.iter().any(|check| {
        check.name == "objective:content:write_file"
            && check.passed
            && !check.evidence_refs.is_empty()
    }));
    assert!(outcome.tool_reports.iter().any(|report| {
        report.envelope.tool_name == "contract_file_content_verifier"
            && !report.artifact_contents.is_empty()
            && !report.evidence.is_empty()
    }));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ToolCompleted(report)
            if report.envelope.tool_name == "contract_file_content_verifier"
    )));
}

#[tokio::test]
async fn required_path_contract_records_evidence_for_an_unchanged_existing_file() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("result.txt"), "already present\n").expect("existing result");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("The required path is present."),
        ContextBuilder::default(),
        executor,
    );
    let (_handle, control) = agent_execution_channel(1);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "verify result.txt without changing it".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            TaskContract {
                required_paths: vec!["result.txt".to_owned()],
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |event| trace.push(event),
        )
        .await
        .expect("runtime returns governed outcome");

    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(outcome.verification.checks.iter().any(|check| {
        check.name == "objective:path:delivery" && check.passed && !check.evidence_refs.is_empty()
    }));
    assert!(outcome.tool_reports.iter().any(|report| {
        report.envelope.tool_name == "contract_path_verifier"
            && !report.artifact_contents.is_empty()
            && !report.evidence.is_empty()
    }));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ToolCompleted(report)
            if report.envelope.tool_name == "contract_path_verifier"
    )));
}

#[tokio::test]
async fn output_schema_is_verified_by_the_runtime_before_success() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response(r#"{"answer":"ok"}"#),
        ContextBuilder::default(),
        executor,
    );

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "return a structured answer".to_owned(),
            completion_criteria: vec!["assistant response".to_owned()],
            output_schema: Some(json!({
                "type": "object",
                "required": ["answer"],
                "properties": {"answer": {"type": "string"}},
                "additionalProperties": false
            })),
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("schema-valid response");

    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.kind == VerificationCheckKind::Schema && check.passed })
    );
}

#[tokio::test]
async fn output_schema_failure_is_a_runtime_turn_failure() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response(r#"{"answer":42}"#),
        ContextBuilder::default(),
        executor,
    );

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "return a structured answer".to_owned(),
            completion_criteria: vec!["assistant response".to_owned()],
            output_schema: Some(json!({
                "type": "object",
                "required": ["answer"],
                "properties": {"answer": {"type": "string"}},
                "additionalProperties": false
            })),
            touched_code: false,
            contributors: Vec::new(),
            tools: Vec::new(),
        })
        .await
        .expect("schema failure is represented in the outcome");

    assert_ne!(outcome.verification.result, VerificationResult::Pass);
    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.kind == VerificationCheckKind::Schema && !check.passed })
    );
}

#[derive(Debug)]
struct ParallelCapabilityBackend {
    contracts: Vec<ToolContract>,
    capabilities: HashMap<String, ToolCapabilities>,
}

#[async_trait]
impl ExternalToolBackend for ParallelCapabilityBackend {
    fn contracts(&self) -> Vec<ToolContract> {
        self.contracts.clone()
    }

    fn capabilities(&self) -> HashMap<String, ToolCapabilities> {
        self.capabilities.clone()
    }

    async fn call(
        &self,
        _request: &ToolRequest,
        _cancellation: CancellationToken,
    ) -> Result<ExternalToolOutput, ToolError> {
        Ok(ExternalToolOutput {
            images: Vec::new(),
            summary: "capability fixture completed".to_owned(),
            content: String::new(),
            structured_facts: json!({}),
            is_error: false,
        })
    }
}

#[test]
fn parallel_read_candidate_uses_registry_capabilities_and_read_contracts() {
    let read = |id: &str, name: &str| ProviderToolCall {
        tool_call_id: id.to_owned(),
        tool_name: name.to_owned(),
        arguments: json!({}),
    };
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut opted_in_contract = executor
        .registry()
        .contract("read_file")
        .expect("read contract")
        .clone();
    opted_in_contract.tool_name = "external_workspace_inspect".to_owned();
    let mut default_serial_contract = opted_in_contract.clone();
    default_serial_contract.tool_name = "external_workspace_inspect_serial".to_owned();
    let executor = executor
        .with_external_backend(Arc::new(ParallelCapabilityBackend {
            contracts: vec![opted_in_contract, default_serial_contract],
            capabilities: HashMap::from([(
                "external_workspace_inspect".to_owned(),
                ToolCapabilities {
                    available_in_coding_profile: true,
                    parallel_read_safe: true,
                    coding_profile_hidden_arguments: Vec::new(),
                },
            )]),
        }))
        .expect("external capability fixtures register");
    let registry = executor.registry();

    assert!(!provider_batch_is_parallel_read_candidate(
        &[
            read("read", "read_file"),
            read("external", "external_workspace_inspect"),
        ],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[read("only", "read_file")],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[read("read", "read_file"), read("write", "write_file")],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[read("read", "read_file"), read("process", "process_poll"),],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[
            read("read", "read_file"),
            read("external", "external_workspace_inspect_serial"),
        ],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[read("first", "read_file"), read("second", "list_dir")],
        true,
        AgentToolProfile::Coding,
        registry,
    ));
    assert!(provider_batch_is_parallel_read_candidate(
        &[read("first", "read_file"), read("second", "read_file")],
        false,
        AgentToolProfile::Coding,
        registry,
    ));
}

#[test]
fn parallel_read_candidate_allows_only_strict_read_only_shell_requests() {
    let registry = ToolRegistry::p0_default();
    let call = |id: &str, arguments| ProviderToolCall {
        tool_call_id: id.to_owned(),
        tool_name: "shell".to_owned(),
        arguments,
    };
    let read_file = ProviderToolCall {
        tool_call_id: "read".to_owned(),
        tool_name: "read_file".to_owned(),
        arguments: json!({"path": "README.md"}),
    };

    assert!(provider_batch_is_parallel_read_candidate(
        &[
            call("shell", json!({"command": "cat README.md"})),
            read_file.clone(),
        ],
        false,
        AgentToolProfile::Coding,
        &registry,
    ));
    assert!(provider_batch_is_parallel_read_candidate(
        &[
            call("shell", json!({"argv": ["rg", "token", "src"]})),
            read_file.clone(),
        ],
        false,
        AgentToolProfile::Coding,
        &registry,
    ));

    for arguments in [
        json!({"command": "bash -lc 'cat README.md'"}),
        json!({"command": "git status --short"}),
        json!({"command": "sort -o result.txt"}),
    ] {
        assert!(!provider_batch_is_parallel_read_candidate(
            &[call("shell", arguments), read_file.clone()],
            false,
            AgentToolProfile::Coding,
            &registry,
        ));
    }
}

#[tokio::test]
async fn terminal_batches_keep_same_process_interactions_and_foreground_writes_ordered() {
    let root = tempdir().unwrap();
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(root.path()).unwrap());
    let call = |name: &str, arguments| ProviderToolCall {
        tool_call_id: "test".to_owned(),
        tool_name: name.to_owned(),
        arguments,
    };
    let first = provider_parallel_batch_kind(
        &call("shell_session", json!({"action":"wait","process_id":"one"})),
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    let same = provider_parallel_batch_kind(
        &call("shell_session", json!({"action":"wait","process_id":"one"})),
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    let other = provider_parallel_batch_kind(
        &call("shell_session", json!({"action":"wait","process_id":"two"})),
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    assert!(!extend_parallel_batch(&mut first.clone(), same));
    assert!(extend_parallel_batch(&mut first.clone(), other));
    for (process_id, can_parallel) in [("one", false), ("two", true)] {
        let read = provider_parallel_batch_kind(
            &call(
                "shell_session",
                json!({"action":"read","process_id":process_id}),
            ),
            AgentToolProfile::Coding,
            executor.registry(),
            &executor,
        )
        .await;
        assert_eq!(
            extend_parallel_batch(&mut first.clone(), read),
            can_parallel
        );
    }
    for action in ["write", "terminate"] {
        let kind = provider_parallel_batch_kind(
            &call("shell_session", json!({"action":action,"process_id":"one"})),
            AgentToolProfile::Coding,
            executor.registry(),
            &executor,
        )
        .await;
        assert_eq!(kind, ParallelBatchKind::Exclusive);
    }
    let background = provider_parallel_batch_kind(
        &call("shell", json!({"command":"sh job.sh","background":true})),
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    assert_eq!(background, ParallelBatchKind::ProcessStart);
    assert!(extend_parallel_batch(&mut background.clone(), background));
    let foreground = provider_parallel_batch_kind(
        &call("shell", json!({"command":"sh job.sh"})),
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    assert_eq!(foreground, ParallelBatchKind::Exclusive);
}

#[cfg(unix)]
#[tokio::test]
async fn background_terminal_batch_crosses_a_process_barrier_and_reports_actual_dispatch() {
    #[derive(Debug)]
    struct TerminalProvider(AtomicUsize);
    #[async_trait]
    impl LlmProvider for TerminalProvider {
        async fn complete(
            &self,
            request: ProviderRequest,
        ) -> Result<ProviderResponse, ProviderError> {
            let mut response = MockProvider::text_response("Both commands completed.")
                .complete(request)
                .await?;
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                response.message = None;
                response.finish_reason = ProviderFinishReason::ToolCalls;
                response.tool_calls = [("a","b"), ("b","a")].into_iter().map(|(own, other)| ProviderToolCall {
                    tool_call_id: own.to_owned(), tool_name:"shell".to_owned(),
                    arguments: json!({"argv":["sh","barrier.sh",own,other],"background":true,"yield_time_ms":2000}),
                }).collect();
            }
            Ok(response)
        }
        fn contract(&self) -> golutra_agent_core::ProviderContract {
            MockProvider::text_response("unused").contract()
        }
    }
    let root = tempdir().unwrap();
    fs::write(root.path().join("barrier.sh"), "touch \"$1\"\ni=0\nwhile ! test -e \"$2\"; do\n  i=$((i + 1))\n  test \"$i\" -lt 100 || exit 42\n  sleep 0.01\ndone\nprintf '%s\\n' \"$1\"\n").unwrap();
    let executor = BasicToolExecutor::new(
        WorkspacePolicy::new(root.path())
            .unwrap()
            .with_unrestricted_access(true),
    );
    let agent = AgentLoop::new(
        TerminalProvider(AtomicUsize::new(0)),
        ContextBuilder::default(),
        executor,
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(8),
        agent.run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "Run two independent terminal jobs".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["shell".to_owned(), "shell_session".to_owned()],
            },
            |_| {},
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let reports = outcome
        .tool_reports
        .iter()
        .filter(|report| report.envelope.tool_name == "shell")
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 2);
    for (report, expected) in reports.iter().zip(["a\n", "b\n"]) {
        assert_eq!(report.envelope.status, ToolResultStatus::Ok);
        assert_eq!(report.envelope.structured_facts["exit_code"], 0);
        assert_eq!(
            report.envelope.structured_facts["execution_mode"],
            "parallel_tool_batch"
        );
        assert_eq!(report.envelope.structured_facts["dispatch_batch_size"], 2);
        assert_eq!(
            report.envelope.model_visible_excerpt.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn parallel_read_candidate_enforces_the_active_tool_profile() {
    let workspace = tempdir().expect("workspace");
    let base = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut full_only = base
        .registry()
        .contract("read_file")
        .expect("read contract")
        .clone();
    full_only.tool_name = "external_full_only_read".to_owned();
    let mut hidden_argument = full_only.clone();
    hidden_argument.tool_name = "external_hidden_read".to_owned();
    hidden_argument.input_schema["properties"]["owner_control"] = json!({"type": "boolean"});
    hidden_argument.input_schema["required"] = json!(["owner_control"]);
    let executor = base
        .with_external_backend(Arc::new(ParallelCapabilityBackend {
            contracts: vec![full_only, hidden_argument],
            capabilities: HashMap::from([
                (
                    "external_full_only_read".to_owned(),
                    ToolCapabilities {
                        available_in_coding_profile: false,
                        parallel_read_safe: true,
                        coding_profile_hidden_arguments: Vec::new(),
                    },
                ),
                (
                    "external_hidden_read".to_owned(),
                    ToolCapabilities {
                        available_in_coding_profile: true,
                        parallel_read_safe: true,
                        coding_profile_hidden_arguments: vec!["owner_control".to_owned()],
                    },
                ),
            ]),
        }))
        .expect("profile fixtures register");
    let call = |id: &str, name: &str, arguments| ProviderToolCall {
        tool_call_id: id.to_owned(),
        tool_name: name.to_owned(),
        arguments,
    };

    assert!(!provider_batch_is_parallel_read_candidate(
        &[
            call("builtin", "read_file", json!({"path": "README.md"})),
            call("full", "external_full_only_read", json!({})),
        ],
        false,
        AgentToolProfile::Coding,
        executor.registry(),
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[
            call("builtin", "read_file", json!({"path": "README.md"})),
            call(
                "hidden",
                "external_hidden_read",
                json!({"owner_control": true}),
            ),
        ],
        false,
        AgentToolProfile::Coding,
        executor.registry(),
    ));
    assert!(!provider_batch_is_parallel_read_candidate(
        &[
            call("builtin", "read_file", json!({"path": "README.md"})),
            call("full", "external_full_only_read", json!({})),
        ],
        false,
        AgentToolProfile::Full,
        executor.registry(),
    ));

    let coding_tools = provider_tools_for_turn(
        &executor
            .registry()
            .contracts()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>(),
        &TaskContract::conversational(Vec::new()),
        AgentToolProfile::Coding,
        executor.registry(),
        "update files and run tests",
    );
    assert!(
        !coding_tools
            .iter()
            .any(|tool| tool.tool_name == "external_hidden_read")
    );
    assert_eq!(coding_tools.len(), 9);

    let none_tools = provider_tools_for_turn(
        &executor
            .registry()
            .contracts()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>(),
        &TaskContract::conversational(Vec::new()),
        AgentToolProfile::None,
        executor.registry(),
        "update files",
    );
    assert!(none_tools.is_empty());
}

#[test]
fn coding_tool_surface_is_stable_across_objectives() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let all_tools = executor
        .registry()
        .provider_contracts()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let contract = TaskContract::conversational(Vec::new());
    let expected = vec![
        "read_file",
        "shell",
        "edit_file",
        "write_file",
        "apply_patch",
        "shell_session",
        "subagent",
        "runtime_status",
        "open_browser",
    ];
    let selected = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "update several files",
    );
    assert_eq!(
        selected
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    let selected_digest = provider_tool_snapshot(&selected).2;
    let shell = selected
        .iter()
        .find(|tool| tool.tool_name == "shell")
        .unwrap();
    let wire = golutra_agent_llm::provider_tool_schema_projection(&shell.input_schema);
    assert!(wire["properties"].get("argv").is_none());
    assert_eq!(wire["required"], json!(["command"]));
    let mut reversed = selected.clone();
    reversed.reverse();
    assert_ne!(
        provider_tool_snapshot(&reversed).2,
        selected_digest,
        "provider wire digest must include the stable tool order",
    );

    let next_objective = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "search the web and delegate a check in a background process session",
    );
    assert_eq!(
        next_objective
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        expected
    );

    let full = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Full,
        executor.registry(),
        "an ambiguous coding task",
    );
    assert!(!full.iter().any(|tool| matches!(
        tool.tool_name.as_str(),
        "web_search" | "golutra_agent_web_search"
    )));
    assert!(full.iter().any(|tool| tool.tool_name == "subagent"));
    assert!(full.iter().any(|tool| tool.tool_name == "shell_session"));
}

#[test]
fn coding_tool_surface_retains_declared_capabilities_without_keyword_matching() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let all_tools = executor
        .registry()
        .provider_contracts()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let contract = TaskContract::conversational(Vec::new());

    let generic = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "implement the task and keep the code maintainable",
    );
    assert_eq!(generic.len(), 9);

    let long_task = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "complete this long-running task and keep the code maintainable",
    );
    assert_eq!(long_task.len(), 9);

    let explicit = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "run the test suite as a background process and wait for the process state",
    );
    assert_eq!(explicit.len(), 9);

    let server = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "start a long-running server and wait for the process state",
    );
    assert_eq!(server.len(), 9);

    let read_only = provider_tools_for_turn(
        &all_tools,
        &TaskContract {
            workspace_change: WorkspaceChangeRequirement::Forbidden,
            ..contract
        },
        AgentToolProfile::Coding,
        executor.registry(),
        "inspect the workspace without changing it",
    );
    assert_eq!(read_only.len(), 3);
    assert_eq!(read_only[0].tool_name, "read_file");
}

#[test]
fn stable_tool_surface_expands_once_and_does_not_shrink_with_objective_text() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let all_tools = executor
        .registry()
        .provider_contracts()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let contract = TaskContract::conversational(Vec::new());

    let initial = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "update the ledger files",
    );
    assert_eq!(initial.len(), 9);

    let expanded_candidate = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "search the web, delegate a check, and wait for a background process",
    );
    let expanded = stable_provider_tools_for_turn(
        &initial,
        expanded_candidate,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        true,
    );
    assert_eq!(expanded.len(), 9);
    let expanded_digest = provider_tool_snapshot(&expanded).2;

    let narrowed_candidate = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "continue the implementation",
    );
    let retained = stable_provider_tools_for_turn(
        &expanded,
        narrowed_candidate,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        true,
    );
    assert_eq!(retained.len(), 9);
    assert_eq!(provider_tool_snapshot(&retained).2, expanded_digest);

    let forbidden = TaskContract {
        workspace_change: WorkspaceChangeRequirement::Forbidden,
        ..contract
    };
    let read_only = stable_provider_tools_for_turn(
        &expanded,
        provider_tools_for_turn(
            &all_tools,
            &forbidden,
            AgentToolProfile::Coding,
            executor.registry(),
            "inspect the workspace",
        ),
        &forbidden,
        AgentToolProfile::Coding,
        executor.registry(),
        true,
    );
    assert!(read_only.iter().all(|tool| {
        tool.side_effect_type == SideEffectType::None || tool.tool_name == "shell"
    }));
    assert!(read_only.iter().any(|tool| tool.tool_name == "shell"));
}

#[test]
fn tool_surface_only_resume_preserves_previous_optional_tools_without_history() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let all_tools = executor
        .registry()
        .provider_contracts()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let contract = TaskContract::conversational(Vec::new());
    let previous = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "run the test suite as a background process and wait for the process state",
    );
    assert!(
        previous
            .iter()
            .any(|tool| tool.tool_name == "shell_session")
    );

    let resume = AgentReplayContext::for_resume_tool_surface(previous.clone());
    assert!(resume.initial_messages.is_empty());
    assert!(resume.allow_parallel_reads);

    let next_candidate = provider_tools_for_turn(
        &all_tools,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        "continue the implementation",
    );
    let retained = stable_provider_tools_for_turn(
        &resume.tools,
        next_candidate,
        &contract,
        AgentToolProfile::Coding,
        executor.registry(),
        true,
    );
    assert_eq!(retained, previous);
    assert!(
        retained
            .iter()
            .any(|tool| tool.tool_name == "shell_session")
    );
}

#[test]
fn coding_profile_keeps_builtin_coding_capabilities_and_hides_undeclared_extensions() {
    let workspace = tempdir().expect("workspace");
    let base = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut extension_contract = base
        .registry()
        .contract("read_file")
        .expect("read contract")
        .clone();
    extension_contract.tool_name = "external_full_only".to_owned();
    let executor = base
        .with_external_backend(Arc::new(ParallelCapabilityBackend {
            contracts: vec![extension_contract],
            capabilities: HashMap::new(),
        }))
        .expect("extension registers");
    let all_tools = executor
        .registry()
        .contracts()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let coding = provider_tools_for_turn(
        &all_tools,
        &TaskContract::conversational(Vec::new()),
        AgentToolProfile::Coding,
        executor.registry(),
        "update files",
    );
    let full = provider_tools_for_turn(
        &all_tools,
        &TaskContract::conversational(Vec::new()),
        AgentToolProfile::Full,
        executor.registry(),
        "update files",
    );

    assert!(!coding.iter().any(|tool| tool.tool_name == "process_list"));
    assert!(!full.iter().any(|tool| tool.tool_name == "process_list"));
    assert!(
        !coding
            .iter()
            .any(|tool| tool.tool_name == "external_full_only")
    );
    assert!(
        !full
            .iter()
            .any(|tool| tool.tool_name == "external_full_only")
    );
    let coding_shell = coding
        .iter()
        .find(|tool| tool.tool_name == "shell")
        .expect("coding shell");
    assert!(
        coding_shell.input_schema["properties"]
            .get("background")
            .is_some()
    );
    let full_shell = full
        .iter()
        .find(|tool| tool.tool_name == "shell")
        .expect("full shell");
    assert!(
        full_shell.input_schema["properties"]
            .get("background")
            .is_some()
    );

    let request = |tool_name: &str, arguments| ToolRequest {
        tool_call_id: ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: SessionId::new(),
        turn_id: None,
        tool_name: tool_name.to_owned(),
        arguments,
    };
    for request in [
        request(
            "shell_session",
            json!({"action": "wait", "process_id": "p"}),
        ),
        request(
            "shell",
            json!({"command": "cargo test", "background": true}),
        ),
        request(
            "shell",
            json!({"command": "cargo test", "yield_time_ms": 100}),
        ),
    ] {
        assert_eq!(
            tool_profile_rejection_reason(&request, AgentToolProfile::Coding, executor.registry(),),
            None
        );
    }
    assert!(
        tool_profile_rejection_reason(
            &request("external_full_only", json!({})),
            AgentToolProfile::Coding,
            executor.registry(),
        )
        .is_some()
    );
    assert_eq!(
        tool_profile_rejection_reason(
            &request("shell", json!({"command": "cargo test"})),
            AgentToolProfile::Coding,
            executor.registry(),
        ),
        None
    );
    assert_eq!(
        tool_profile_rejection_reason(
            &request("process_list", json!({})),
            AgentToolProfile::Full,
            executor.registry(),
        ),
        Some("tool is not part of the active provider surface")
    );
    assert_eq!(
        tool_profile_rejection_reason(
            &request("read_file", json!({"path": "README.md"})),
            AgentToolProfile::None,
            executor.registry(),
        ),
        Some("the active tool profile disables provider tools")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn parallel_read_progress_releases_slow_sibling_before_ordered_commit() {
    #[derive(Debug)]
    struct GatedReads(Arc<Notify>);

    #[async_trait]
    impl golutra_agent_tools::ToolReplayBackend for GatedReads {
        async fn replay(&self, request: &ToolRequest) -> Result<ToolResultEnvelope, ToolError> {
            if request.arguments["path"] == "first.txt" {
                self.0.notified().await;
            }
            Ok(objective_test_report("read_file", None).envelope)
        }
    }

    let workspace = tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).unwrap())
        .with_replay_backend(Arc::new(GatedReads(gate.clone())));
    let provider = ParallelReadProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        saw_source_order: Arc::new(AtomicBool::new(false)),
        mixed_batch: false,
        contract: MockProvider::text_response("unused").contract(),
    };
    let ordered = provider.saw_source_order.clone();
    let agent = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut ids = Vec::new();
    let mut ready = Vec::new();
    let run = agent.run_with_trace(
        AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "inspect both files".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned()],
        },
        |event| match event {
            AgentLoopTraceEvent::ToolStarted { tool_call_id, .. } => ids.push(tool_call_id),
            AgentLoopTraceEvent::ToolProgress(progress)
                if progress.phase == ToolProgressPhase::Completed =>
            {
                ready.push(progress.tool_call_id);
                // 只有第二个读取的进度已送达，才允许第一个读取结束。
                if ids.get(1) == Some(&progress.tool_call_id) {
                    gate.notify_one();
                }
            }
            _ => {}
        },
    );
    tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .expect("fast read progress must not wait for its sibling")
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ready, [ids[1], ids[0]]);
    assert!(ordered.load(Ordering::SeqCst));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pure_read_batch_executes_concurrently_and_commits_results_in_source_order() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("first.txt"), "first\n").expect("first fixture");
    fs::write(workspace.path().join("second.txt"), "second\n").expect("second fixture");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_source_order = Arc::new(AtomicBool::new(false));
    let provider = ParallelReadProvider {
        calls: calls.clone(),
        saw_source_order: saw_source_order.clone(),
        mixed_batch: false,
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let governor = RuntimeGovernor::new(GovernorLimits {
        max_failed_tool_calls: 1,
        ..GovernorLimits::default()
    });
    let agent_loop =
        AgentLoop::new(provider, ContextBuilder::default(), executor).with_governor(governor);
    let mut trace = Vec::new();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        agent_loop.run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read both streams".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        ),
    )
    .await
    .expect("parallel reads must not deadlock")
    .expect("parallel read outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(saw_source_order.load(Ordering::SeqCst));
    assert_eq!(
        outcome.final_message.as_deref(),
        Some("parallel inspection complete")
    );
    let started = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::ToolStarted {
                provider_tool_call_id,
                ..
            } => provider_tool_call_id.as_deref(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started, ["parallel-read-first", "parallel-read-second"]);
    let first_completion = trace
        .iter()
        .position(|event| matches!(event, AgentLoopTraceEvent::ToolCompleted(_)))
        .expect("first tool completion");
    let starts_before_completion = trace[..first_completion]
        .iter()
        .filter(|event| matches!(event, AgentLoopTraceEvent::ToolStarted { .. }))
        .count();
    assert_eq!(
        starts_before_completion, 2,
        "failure limits must not serialize a valid read batch"
    );
    assert_eq!(
        outcome
            .tool_reports
            .iter()
            .map(|report| report.envelope.model_visible_excerpt.as_deref())
            .collect::<Vec<_>>(),
        [Some("first\n"), Some("second\n")]
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_tool_batch_parallelizes_adjacent_reads_around_side_effects() {
    let workspace = tempdir().expect("workspace");
    for (name, content) in [
        ("first.txt", "first\n"),
        ("second.txt", "second\n"),
        ("third.txt", "third\n"),
        ("fourth.txt", "fourth\n"),
    ] {
        fs::write(workspace.path().join(name), content).expect("fixture");
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_source_order = Arc::new(AtomicBool::new(false));
    let provider = ParallelReadProvider {
        calls: calls.clone(),
        saw_source_order: saw_source_order.clone(),
        mixed_batch: true,
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut trace = Vec::new();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        agent_loop.run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect files and run the middle command".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "write_file".to_owned()],
            },
            |event| trace.push(event),
        ),
    )
    .await
    .expect("mixed tool batch must not deadlock")
    .expect("mixed tool batch outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(saw_source_order.load(Ordering::SeqCst));
    assert_eq!(
        outcome
            .tool_reports
            .iter()
            .map(|report| report.envelope.tool_name.as_str())
            .collect::<Vec<_>>(),
        [
            "read_file",
            "read_file",
            "write_file",
            "read_file",
            "read_file"
        ]
    );
    let started = trace
        .iter()
        .filter_map(|event| match event {
            AgentLoopTraceEvent::ToolStarted {
                provider_tool_call_id,
                ..
            } => provider_tool_call_id.as_deref(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        started,
        [
            "mixed-read-first",
            "mixed-read-second",
            "mixed-mutation",
            "mixed-read-third",
            "mixed-read-fourth",
        ]
    );
    let first_completed = trace
        .iter()
        .position(|event| matches!(event, AgentLoopTraceEvent::ToolCompleted(_)))
        .expect("first tool completion");
    let second_read_start = trace
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentLoopTraceEvent::ToolStarted {
                    provider_tool_call_id: Some(id),
                    ..
                } if id == "mixed-read-third"
            )
        })
        .expect("second read group start");
    assert!(
        first_completed < second_read_start,
        "the side-effect boundary must follow the first read group"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disjoint_file_mutations_are_batched_and_replayed_in_source_order() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_source_order = Arc::new(AtomicBool::new(false));
    let provider = ParallelWriteProvider {
        calls: calls.clone(),
        saw_source_order: saw_source_order.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        agent_loop.run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "write both independent files".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        }),
    )
    .await
    .expect("parallel writes must not deadlock")
    .expect("parallel write outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(saw_source_order.load(Ordering::SeqCst));
    assert_eq!(
        fs::read_to_string(workspace.path().join("first.txt")).expect("first output"),
        "first\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("second.txt")).expect("second output"),
        "second\n"
    );
    assert_eq!(
        outcome
            .tool_reports
            .iter()
            .map(|report| report.envelope.tool_name.as_str())
            .collect::<Vec<_>>(),
        ["write_file", "write_file"]
    );
}

#[tokio::test]
async fn keyed_write_batch_converges_lexical_aliases_and_keeps_distinct_paths_parallel() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("same.txt"), "before\n").expect("fixture");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let first = ProviderToolCall {
        tool_call_id: "first".to_owned(),
        tool_name: "write_file".to_owned(),
        arguments: json!({"path": "same.txt", "content": "one\n"}),
    };
    let alias = ProviderToolCall {
        tool_call_id: "alias".to_owned(),
        tool_name: "write_file".to_owned(),
        arguments: json!({"path": "./same.txt", "content": "two\n"}),
    };
    let distinct = ProviderToolCall {
        tool_call_id: "distinct".to_owned(),
        tool_name: "write_file".to_owned(),
        arguments: json!({"path": "other.txt", "content": "other\n"}),
    };
    let first_kind = provider_parallel_batch_kind(
        &first,
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    let alias_kind = provider_parallel_batch_kind(
        &alias,
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    let distinct_kind = provider_parallel_batch_kind(
        &distinct,
        AgentToolProfile::Coding,
        executor.registry(),
        &executor,
    )
    .await;
    let (
        ParallelBatchKind::KeyedWrite(first_paths),
        ParallelBatchKind::KeyedWrite(alias_paths),
        ParallelBatchKind::KeyedWrite(distinct_paths),
    ) = (first_kind, alias_kind, distinct_kind)
    else {
        panic!("file writes should use keyed scheduling");
    };
    assert_eq!(first_paths, alias_paths);
    assert!(first_paths.is_disjoint(&distinct_paths));
}

#[test]
fn parallel_batch_accepts_only_compatible_disjoint_operations() {
    let path = PathBuf::from("workspace/file.txt");
    let mut same_path = ParallelBatchKind::KeyedWrite(BTreeSet::from([path.clone()]));
    assert!(!extend_parallel_batch(
        &mut same_path,
        ParallelBatchKind::KeyedWrite(BTreeSet::from([path.clone()])),
    ));
    assert_eq!(
        same_path,
        ParallelBatchKind::KeyedWrite(BTreeSet::from([path.clone()])),
        "an overlapping write must remain an ordering boundary"
    );

    let mut disjoint = ParallelBatchKind::KeyedWrite(BTreeSet::from([path]));
    assert!(extend_parallel_batch(
        &mut disjoint,
        ParallelBatchKind::KeyedWrite(BTreeSet::from([PathBuf::from("workspace/other.txt")])),
    ));
    assert!(matches!(disjoint, ParallelBatchKind::KeyedWrite(paths) if paths.len() == 2));

    let mut reads = ParallelBatchKind::SharedRead;
    assert!(extend_parallel_batch(
        &mut reads,
        ParallelBatchKind::SharedRead,
    ));
    assert!(!extend_parallel_batch(
        &mut reads,
        ParallelBatchKind::Exclusive,
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_mutation_checkpoint_failure_prevents_all_writes() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = ParallelWriteProvider {
        calls: calls.clone(),
        saw_source_order: Arc::new(AtomicBool::new(false)),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    agent_loop.before_side_effect_recorder = Some(Arc::new(FailingCheckpointRecorder));

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        agent_loop.run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "checkpoint both writes before execution".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        }),
    )
    .await
    .expect("parallel checkpoint failure must not hang")
    .expect("parallel checkpoint failure is reported as a tool result");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!workspace.path().join("first.txt").exists());
    assert!(!workspace.path().join("second.txt").exists());
    assert_eq!(
        outcome
            .tool_reports
            .iter()
            .filter(|report| report.envelope.tool_name == "write_file")
            .count(),
        2
    );
    assert!(
        outcome
            .tool_reports
            .iter()
            .filter(|report| report.envelope.tool_name == "write_file")
            .all(|report| report.envelope.status == ToolResultStatus::Error)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_parallel_checkpoint_failure_prevents_successful_sibling_write() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = ParallelWriteProvider {
        calls: calls.clone(),
        saw_source_order: Arc::new(AtomicBool::new(false)),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    agent_loop.before_side_effect_recorder = Some(Arc::new(PartiallyFailingCheckpointRecorder {
        second_failed: AtomicBool::new(false),
        second_failed_notify: Notify::new(),
    }));

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        agent_loop.run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "abort the write batch when one checkpoint fails".to_owned(),
            completion_criteria: Vec::new(),
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["write_file".to_owned()],
        }),
    )
    .await
    .expect("partial checkpoint failure must not hang")
    .expect("partial checkpoint failure is reported as tool results");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!workspace.path().join("first.txt").exists());
    assert!(!workspace.path().join("second.txt").exists());
    let write_reports = outcome
        .tool_reports
        .iter()
        .filter(|report| report.envelope.tool_name == "write_file")
        .collect::<Vec<_>>();
    assert_eq!(write_reports.len(), 2);
    assert!(
        write_reports
            .iter()
            .all(|report| report.envelope.status == ToolResultStatus::Error)
    );
}

#[tokio::test]
async fn steering_turn_is_injected_after_the_complete_tool_batch() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("README.md"), "public API\n").expect("fixture");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_steer_after_tool_result = Arc::new(AtomicBool::new(false));
    let saw_managed_tool_after_steer = Arc::new(AtomicBool::new(false));
    let provider = SteeringBoundaryProvider {
        calls: calls.clone(),
        saw_steer_after_tool_result: saw_steer_after_tool_result.clone(),
        saw_managed_tool_after_steer: saw_managed_tool_after_steer.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let steering_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: steering_turn_id,
            content: "focus on the public API".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: true,
        })
        .await
        .expect("steer queues");
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect the repository and wait for a background process".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "shell_session".to_owned()],
            },
            TaskContract {
                required_paths: vec!["README.md".to_owned()],
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |event| trace.push(event),
        )
        .await
        .expect("steered outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(saw_steer_after_tool_result.load(Ordering::SeqCst));
    assert!(saw_managed_tool_after_steer.load(Ordering::SeqCst));
    assert_eq!(outcome.final_turn_id, steering_turn_id);
    assert_eq!(
        outcome.final_message.as_deref(),
        Some("public API reviewed")
    );
    assert!(outcome.verification.checks.iter().any(|check| {
        check.name == "objective:path:delivery" && check.passed && !check.evidence_refs.is_empty()
    }));
    let tool_completed = trace
        .iter()
        .position(|event| matches!(event, AgentLoopTraceEvent::ToolCompleted(_)))
        .expect("tool completion trace");
    let steer_started = trace
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentLoopTraceEvent::PendingTurnStarted(turn) if turn.steer
                    || matches!(
                        event,
                        AgentLoopTraceEvent::PendingTurnStartedWithExecution(configured)
                            if configured.turn.steer
                    )
            )
        })
        .expect("steer start trace");
    assert!(tool_completed < steer_started);
}

#[tokio::test]
async fn queued_turn_applies_its_own_tool_profile() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let process_tool_visibility = Arc::new(Mutex::new(Vec::new()));
    let provider = ToolProfileBoundaryProvider {
        calls: calls.clone(),
        process_tool_visibility: process_tool_visibility.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_configured_turn(
            ConfiguredPendingAgentTurn::new(PendingAgentTurn {
                command_id: CommandId::new(),
                turn_id: queued_turn_id,
                content: "use managed process tools".to_owned(),
                task_contract: Some(TaskContract::conversational(Vec::new())),
                output_schema: None,
                external_verifiers: Vec::new(),
                max_elapsed_ms: None,
                defer_external_verification: false,
                external_verifiers_require_os_sandbox: false,
                allow_network: false,
                yolo: false,
                steer: false,
            })
            .with_execution_options(PendingTurnExecutionOptions {
                execution_mode: Some(AgentExecutionMode::Open),
                tool_profile: Some(AgentToolProfile::Full),
            }),
        )
        .await
        .expect("queued turn");

    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect with core tools".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "shell_session".to_owned()],
            })
            .with_tool_profile(AgentToolProfile::Coding),
            control,
            |_| {},
        )
        .await
        .expect("profiled turns complete");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *process_tool_visibility
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![true, true]
    );
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(
        handle.active_execution_surface(),
        super::ActiveExecutionSurface {
            execution_mode: Some(AgentExecutionMode::Open),
            tool_profile: AgentToolProfile::Full,
        }
    );
}

#[tokio::test]
async fn appended_turn_uses_the_default_coding_surface() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let process_tool_visibility = Arc::new(Mutex::new(Vec::new()));
    let provider = ToolProfileBoundaryProvider {
        calls: calls.clone(),
        process_tool_visibility: process_tool_visibility.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "continue with the default tool surface".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("legacy turn queues");
    let mut trace = Vec::new();

    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "start with the coding profile".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "shell_session".to_owned()],
            })
            .with_execution_surface(AgentExecutionMode::Open, AgentToolProfile::Coding),
            control,
            |event| trace.push(event),
        )
        .await
        .expect("legacy follow-up completes");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *process_tool_visibility
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![true, true]
    );
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::PendingTurnStarted(turn) if turn.turn_id == queued_turn_id
    )));
    assert_eq!(
        handle.active_execution_surface(),
        super::ActiveExecutionSurface {
            execution_mode: None,
            tool_profile: AgentToolProfile::Coding,
        }
    );
}

#[tokio::test]
async fn provider_next_round_is_previous_request_prefix_and_keeps_static_surface() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("README.md"), "stable prefix fixture").expect("README fixture");
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = PrefixContractProvider {
        calls: calls.clone(),
        requests: requests.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "continue inspecting README.md".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");
    let session_id = SessionId::new();
    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id,
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect README.md".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: vec![
                    ContextContributor {
                        name: "system".to_owned(),
                        role: ProviderRole::System,
                        content: "You inspect files.".to_owned(),
                        token_budget_hint: 0,
                        source_refs: vec!["test:system".to_owned()],
                    },
                    ContextContributor {
                        name: "objective".to_owned(),
                        role: ProviderRole::User,
                        content: "inspect README.md".to_owned(),
                        token_budget_hint: 0,
                        source_refs: vec!["test:objective".to_owned()],
                    },
                ],
                tools: vec!["read_file".to_owned()],
            })
            .with_execution_surface(AgentExecutionMode::Open, AgentToolProfile::Coding),
            control,
            |_| {},
        )
        .await
        .expect("context segment completes");

    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].cache_policy,
        golutra_agent_core::PromptCachePolicy::Long,
        "the runtime must use the provider's preferred policy for main rounds"
    );
    for pair in requests.windows(2) {
        let previous = &pair[0];
        let next = &pair[1];
        assert!(next.messages.len() >= previous.messages.len());
        assert_eq!(
            &next.messages[..previous.messages.len()],
            previous.messages.as_slice()
        );
        assert!(
            next.messages.len() > previous.messages.len(),
            "a continuing provider round must append its dynamic history after the prior request"
        );
        assert_eq!(next.tools, previous.tools);
        assert_eq!(next.cache_scope, previous.cache_scope);
        assert_eq!(next.cache_policy, previous.cache_policy);
        assert_eq!(next.provider_id, previous.provider_id);
        assert_eq!(next.model_id, previous.model_id);
        assert_eq!(next.max_output_tokens, previous.max_output_tokens);
    }
    assert_eq!(
        requests[0].cache_scope.as_ref().expect("cache scope").key(),
        session_id.to_string()
    );
}

#[tokio::test]
async fn configured_pending_turn_without_a_mode_uses_the_default_surface() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let process_tool_visibility = Arc::new(Mutex::new(Vec::new()));
    let provider = ToolProfileBoundaryProvider {
        calls: calls.clone(),
        process_tool_visibility: process_tool_visibility.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_configured_turn(ConfiguredPendingAgentTurn::new(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "start a default-surface turn".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        }))
        .await
        .expect("configured follow-up queues");

    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "inspect with the default profile".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "shell_session".to_owned()],
            })
            .with_execution_surface(AgentExecutionMode::Open, AgentToolProfile::Full),
            control,
            |_| {},
        )
        .await
        .expect("default-surface follow-up completes");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *process_tool_visibility
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![true, true]
    );
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(
        handle.active_execution_surface(),
        super::ActiveExecutionSurface {
            execution_mode: None,
            tool_profile: AgentToolProfile::Coding,
        }
    );
}

#[tokio::test]
async fn configured_pending_turn_explicit_surface_overrides_the_active_surface() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let process_tool_visibility = Arc::new(Mutex::new(Vec::new()));
    let provider = ToolProfileBoundaryProvider {
        calls: calls.clone(),
        process_tool_visibility: process_tool_visibility.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_configured_turn(
            ConfiguredPendingAgentTurn::new(PendingAgentTurn {
                command_id: CommandId::new(),
                turn_id: queued_turn_id,
                content: "switch to the coding profile".to_owned(),
                task_contract: Some(TaskContract::conversational(Vec::new())),
                output_schema: None,
                external_verifiers: Vec::new(),
                max_elapsed_ms: None,
                defer_external_verification: false,
                external_verifiers_require_os_sandbox: false,
                allow_network: false,
                yolo: false,
                steer: false,
            })
            .with_execution_options(PendingTurnExecutionOptions {
                execution_mode: Some(AgentExecutionMode::Strict),
                tool_profile: Some(AgentToolProfile::Coding),
            }),
        )
        .await
        .expect("configured follow-up queues");

    let outcome = harness
        .execute_configured(
            ConfiguredAgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "start with all managed tools".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned(), "shell_session".to_owned()],
            })
            .with_execution_surface(AgentExecutionMode::Open, AgentToolProfile::Full),
            control,
            |_| {},
        )
        .await
        .expect("configured follow-up completes");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *process_tool_visibility
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![true, true]
    );
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(
        handle.active_execution_surface(),
        super::ActiveExecutionSurface {
            execution_mode: Some(AgentExecutionMode::Strict),
            tool_profile: AgentToolProfile::Coding,
        }
    );
}

#[tokio::test]
async fn queued_plain_turn_does_not_inherit_workspace_or_verifier_requirements() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("plain response"),
        ContextBuilder::default(),
        executor,
    )
    .with_external_verifiers(vec![ExternalVerificationSpec {
        program: "rustc".to_owned(),
        args: vec!["--version".to_owned()],
        cwd: ".".to_owned(),
        timeout_ms: 5_000,
        expected_exit_code: 0,
        max_output_bytes: 4_096,
    }]);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "hello".to_owned(),
            task_contract: None,
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");

    let outcome = agent_loop
        .run_with_control_and_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "write a file".to_owned(),
                completion_criteria: vec!["assistant response".to_owned()],
                output_schema: None,
                touched_code: true,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            control,
            |_| {},
        )
        .await
        .expect("queued turn outcome");

    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.final_message.as_deref(), Some("plain response"));
    assert!(outcome.tool_reports.is_empty());
}

#[tokio::test]
async fn queued_turn_uses_its_own_schema_and_completion_criteria() {
    let workspace = tempdir().expect("workspace");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(
        MockProvider::text_response("plain response"),
        ContextBuilder::default(),
        executor,
    );
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "return structured output".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: Some(json!({
                "type": "object",
                "required": ["answer"]
            })),
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");

    let outcome = agent_loop
        .run_with_control_and_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "initial prompt".to_owned(),
                completion_criteria: vec!["initial criterion".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            },
            control,
            |_| {},
        )
        .await
        .expect("queued turn outcome");

    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert!(outcome.verification.completion_criteria.is_empty());
    assert!(
        outcome
            .verification
            .checks
            .iter()
            .any(|check| { check.kind == VerificationCheckKind::Schema && !check.passed })
    );
    assert_ne!(outcome.verification.result, VerificationResult::Pass);
}

#[tokio::test]
async fn queued_turn_uses_its_own_elapsed_budget() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = SequencedTextProvider {
        calls: calls.clone(),
        delay: Duration::ZERO,
        block_from_call: Some(1),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness =
        AgentHarness::new(provider, ContextBuilder::default(), executor).with_max_elapsed_ms(1_000);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "finish within the queued budget".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: Some(40),
            defer_external_verification: true,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");
    let mut trace = Vec::new();

    let outcome = tokio::time::timeout(
        Duration::from_millis(500),
        harness.execute(
            AgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "complete the initial turn".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: Vec::new(),
            }),
            control,
            |event| trace.push(event),
        ),
    )
    .await
    .expect("queued budget must bound the active provider")
    .expect("deadline outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert!(trace.iter().any(|event| match event {
        AgentLoopTraceEvent::PendingTurnStarted(turn) => {
            turn.max_elapsed_ms == Some(40) && turn.defer_external_verification
        }
        AgentLoopTraceEvent::PendingTurnStartedWithExecution(configured) => {
            configured.turn.max_elapsed_ms == Some(40)
                && configured.turn.defer_external_verification
        }
        _ => false,
    }));
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::RuntimeDeadline,
            ..
        }
    )));
}

#[tokio::test]
async fn queued_turn_without_override_restores_the_runtime_elapsed_budget() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = SequencedTextProvider {
        calls: calls.clone(),
        delay: Duration::from_millis(60),
        block_from_call: None,
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness =
        AgentHarness::new(provider, ContextBuilder::default(), executor).with_max_elapsed_ms(500);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "use the default runtime budget".to_owned(),
            task_contract: Some(TaskContract::conversational(Vec::new())),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");
    let run = AgentRun::new(AgentTaskRequest {
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        objective: "complete the initial turn".to_owned(),
        completion_criteria: Vec::new(),
        output_schema: None,
        touched_code: false,
        contributors: Vec::new(),
        tools: Vec::new(),
    })
    .with_max_elapsed_ms(100);
    let mut trace = Vec::new();

    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        harness.execute(run, control, |event| trace.push(event)),
    )
    .await
    .expect("queued turn must receive a fresh default budget")
    .expect("queued turn outcome");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(!trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::RuntimeDeadline,
            ..
        }
    )));
}

#[tokio::test]
async fn queued_turn_resets_deferred_external_verification() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = QueuedWriteCorrectionProvider {
        calls: calls.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor)
        .with_deferred_external_verification(true);
    let (handle, control) = agent_execution_channel(2);
    let queued_turn_id = TurnId::new();
    let queued_contract = TaskContract {
        workspace_change: WorkspaceChangeRequirement::Required,
        require_objective_validation: true,
        max_correction_rounds: Some(1),
        ..TaskContract::default()
    };
    handle
        .append_turn(PendingAgentTurn {
            command_id: CommandId::new(),
            turn_id: queued_turn_id,
            content: "write and verify result.py".to_owned(),
            task_contract: Some(queued_contract),
            output_schema: None,
            external_verifiers: Vec::new(),
            max_elapsed_ms: None,
            defer_external_verification: false,
            external_verifiers_require_os_sandbox: false,
            allow_network: false,
            yolo: false,
            steer: false,
        })
        .await
        .expect("queued turn");
    let mut trace = Vec::new();

    let outcome = harness
        .execute(
            AgentRun::new(AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "complete the initial turn".to_owned(),
                completion_criteria: Vec::new(),
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["write_file".to_owned()],
            })
            .with_deferred_external_verification(true),
            control,
            |event| trace.push(event),
        )
        .await
        .expect("queued turn outcome");

    assert_eq!(outcome.final_turn_id, queued_turn_id);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(
        trace
            .iter()
            .any(|event| matches!(event, AgentLoopTraceEvent::CorrectionIssued(_)))
    );
}

#[tokio::test]
async fn explicit_read_contract_requires_objective_evidence() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::text_response("README looks fine.");
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let (_handle, control) = agent_execution_channel(1);
    let outcome = agent_loop
        .run_with_task_contract_and_observation_sink(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read README.md".to_owned(),
                completion_criteria: vec!["file read evidence".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            TaskContract {
                require_objective_validation: true,
                verification: golutra_agent_core::VerificationRequirement::Required,
                max_correction_rounds: Some(0),
                ..TaskContract::default()
            },
            control,
            |_| {},
        )
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    assert_eq!(outcome.verification.result, VerificationResult::Fail);
}

#[tokio::test]
async fn failed_required_read_is_not_hidden_by_unrelated_successful_evidence() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("required.bin"), [0xff]).expect("binary fixture");
    fs::write(workspace.path().join("available.txt"), "available\n").expect("readable fixture");
    let provider = RequiredReadProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "read required.bin and report its contents".to_owned(),
            completion_criteria: vec!["required.bin contents are reported".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned()],
        })
        .await
        .expect("read failures become a verification outcome");

    assert!(outcome.tool_reports.iter().any(|report| {
        report.envelope.tool_name == "read_file" && report.envelope.status == ToolResultStatus::Ok
    }));
    assert!(outcome.verification.checks.iter().any(|check| {
        check
            .name
            .starts_with("objective:diagnostic:read_file:identity:")
            && !check.passed
    }));
    assert_eq!(outcome.verification.result, VerificationResult::Fail);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
}

#[tokio::test]
async fn corrected_nested_read_recovers_a_transient_short_path_failure() {
    let workspace = tempdir().expect("workspace");
    let nested = workspace.path().join("jobledger/model.py");
    fs::create_dir_all(nested.parent().expect("nested parent")).expect("parent");
    fs::write(&nested, "value = 1\n").expect("nested file");
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = CorrectedReadProvider {
        calls: calls.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);

    let outcome = agent_loop
        .run(AgentTaskRequest {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            turn_id: TurnId::new(),
            objective: "inspect model.py and report its contents".to_owned(),
            completion_criteria: vec!["model.py is inspected".to_owned()],
            output_schema: None,
            touched_code: false,
            contributors: Vec::new(),
            tools: vec!["read_file".to_owned()],
        })
        .await
        .expect("corrected read run");

    assert!(calls.load(Ordering::SeqCst) >= 3);
    assert_eq!(outcome.verification.result, VerificationResult::Pass);
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert!(
        outcome.tool_reports.iter().any(|report| {
            report.envelope.tool_name == "read_file"
                && report.envelope.status != ToolResultStatus::Ok
        }),
        "reports: {:?}",
        outcome
            .tool_reports
            .iter()
            .map(|report| (
                &report.envelope.tool_name,
                report.envelope.status,
                report.envelope.summary.clone()
            ))
            .collect::<Vec<_>>()
    );
    assert!(outcome.verification.checks.iter().any(|check| {
        check.kind == VerificationCheckKind::ToolExecution
            && check.passed
            && check.message.contains("original error evidence retained")
    }));
}

#[tokio::test]
async fn agent_loop_returns_recoverable_tool_failure_to_the_provider() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call("read_file", json!({"path": "missing.md"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read missing file".to_owned(),
                completion_criteria: vec!["file read evidence".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::StopFailed);
    assert!(
        !outcome
            .loop_decision
            .reason
            .contains("security or policy boundary rejected"),
        "{:?}",
        outcome.loop_decision
    );
    assert_eq!(
        outcome.tool_reports[0].policy_evaluation.block_disposition,
        Some(PolicyBlockDisposition::Recoverable)
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::ProviderCompleted { .. }))
            .count(),
        2,
        "the blocked tool result must reach a follow-up provider turn"
    );
    assert_eq!(outcome.verification.result, VerificationResult::Fail);
}

#[tokio::test]
async fn duplicate_failures_in_one_provider_round_can_recover_on_the_next_round() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("expected.txt"), "recovered\n").expect("expected result");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_duplicate_results = Arc::new(AtomicBool::new(false));
    let provider = DuplicateFailureRecoveryProvider {
        calls: calls.clone(),
        saw_duplicate_results: saw_duplicate_results.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let mut trace = Vec::new();

    let outcome = AgentLoop::new(provider, ContextBuilder::default(), executor)
        .with_external_verifiers(vec![ExternalVerificationSpec {
            program: "cmp".to_owned(),
            args: vec!["expected.txt".to_owned(), "result.txt".to_owned()],
            cwd: ".".to_owned(),
            timeout_ms: 5_000,
            expected_exit_code: 0,
            max_output_bytes: 1024,
        }])
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "write the recovered delivery to result.txt".to_owned(),
                completion_criteria: vec!["result.txt is delivered".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["shell".to_owned(), "write_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("loop recovers");

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(saw_duplicate_results.load(Ordering::SeqCst));
    assert_eq!(
        fs::read_to_string(workspace.path().join("result.txt")).expect("result"),
        "recovered\n"
    );
    assert_eq!(
        outcome.verification.result,
        VerificationResult::Pass,
        "verification={:#?}\nplan={:#?}\nreports={:#?}",
        outcome.verification,
        outcome.verification_plan,
        outcome.tool_reports
    );
    assert_eq!(outcome.loop_decision.action, LoopAction::StopSuccess);
    assert_eq!(
        outcome.final_message.as_deref(),
        Some("recovered after duplicate failures")
    );
    assert!(
        outcome
            .tool_reports
            .iter()
            .filter(|report| {
                report.envelope.tool_name == "shell"
                    && report.envelope.status != ToolResultStatus::Ok
            })
            .count()
            >= 1,
        "the original failed attempts must remain in the report"
    );
    assert!(!trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::LoopGuardTriggered {
            trigger: golutra_agent_core::LoopGuardTrigger::RepeatedToolFailure,
            ..
        }
    )));
}

#[tokio::test]
async fn agent_loop_stops_after_a_terminal_sensitive_path_block() {
    let workspace = tempdir().expect("workspace");
    fs::create_dir(workspace.path().join(".git")).expect("git directory");
    fs::write(workspace.path().join(".git/config"), "secret").expect("git config");
    let provider = MockProvider::tool_call("read_file", json!({"path": ".git/config"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read internal git configuration".to_owned(),
                completion_criteria: vec!["git configuration returned".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("loop runs");

    assert_eq!(outcome.loop_decision.action, LoopAction::Blocked);
    assert!(
        outcome
            .loop_decision
            .reason
            .contains("security or policy boundary rejected")
    );
    assert_eq!(
        outcome.tool_reports[0].policy_evaluation.block_disposition,
        Some(PolicyBlockDisposition::Terminal)
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| matches!(event, AgentLoopTraceEvent::ProviderCompleted { .. }))
            .count(),
        1,
        "terminal policy blocks must not start another provider turn"
    );
    assert_eq!(outcome.verification.result, VerificationResult::Fail);
}

#[tokio::test]
async fn hard_tool_execution_errors_still_emit_a_terminal_report() {
    let workspace = tempdir().expect("workspace");
    fs::write(workspace.path().join("binary.txt"), [0xff]).expect("binary fixture");
    let provider = MockProvider::tool_call("read_file", json!({"path": "binary.txt"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let mut trace = Vec::new();

    let outcome = agent_loop
        .run_with_trace(
            AgentTaskRequest {
                session_id: SessionId::new(),
                task_id: TaskId::new(),
                turn_id: TurnId::new(),
                objective: "read binary.txt".to_owned(),
                completion_criteria: vec!["file read evidence".to_owned()],
                output_schema: None,
                touched_code: false,
                contributors: Vec::new(),
                tools: vec!["read_file".to_owned()],
            },
            |event| trace.push(event),
        )
        .await
        .expect("execution error becomes a terminal report");

    assert_eq!(outcome.tool_reports.len(), 1);
    assert_eq!(
        outcome.tool_reports[0].envelope.status,
        ToolResultStatus::Error
    );
    assert_eq!(
        outcome.tool_reports[0].envelope.summary,
        "tool execution failed"
    );
    assert!(trace.iter().any(|event| matches!(
        event,
        AgentLoopTraceEvent::ToolCompleted(report)
            if report.envelope.status == ToolResultStatus::Error
    )));
}

#[tokio::test]
async fn agent_loop_waits_for_approval_before_process_execution() {
    let workspace = tempdir().expect("workspace");
    let provider = MockProvider::tool_call("shell", json!({"command": "echo approved"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(4);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        agent_loop
            .run_with_control_and_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "run approved command".to_owned(),
                    completion_criteria: vec!["command evidence".to_owned()],
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: vec!["shell".to_owned()],
                },
                control,
                move |event| {
                    let _ = trace_tx.send(event);
                },
            )
            .await
    });
    let approval = loop {
        let event = trace_rx.recv().await.expect("approval trace");
        if let AgentLoopTraceEvent::ApprovalRequested(approval) = event {
            break approval;
        }
    };

    assert!(!task.is_finished());
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: approval.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Once,
            resource_prefix: None,
            reason: "approved by test".to_owned(),
        })
        .await
        .expect("approval resolves");
    let outcome = task.await.expect("task joins").expect("loop completes");

    assert_eq!(outcome.tool_reports.len(), 1);
    assert_eq!(
        outcome.tool_reports[0].envelope.status,
        ToolResultStatus::Ok,
        "{:?}",
        outcome.tool_reports[0]
    );
}

fn approval_request(tool_name: &str, resource: &str) -> ApprovalRequest {
    ApprovalRequest {
        approval_id: ApprovalId::new(),
        task_id: TaskId::new(),
        turn_id: TurnId::new(),
        tool_call_id: ToolCallId::new(),
        tool_name: tool_name.to_owned(),
        resource: resource.to_owned(),
        reason: "test approval".to_owned(),
    }
}

#[tokio::test]
async fn approval_scope_once_never_creates_a_grant() {
    let (handle, mut control) = agent_execution_channel(4);
    let request = approval_request("shell", "cargo test");
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: request.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Once,
            resource_prefix: None,
            reason: "once".to_owned(),
        })
        .await
        .expect("resolution queued");

    let resolution = control
        .wait_for_approval(&request)
        .await
        .expect("resolution accepted");
    assert_eq!(resolution.scope, ApprovalScope::Once);
    assert!(control.approval_grants.is_empty());
    assert!(
        control
            .scoped_approval(&approval_request("shell", "cargo test"))
            .is_none()
    );
}

#[tokio::test]
async fn resource_approval_only_matches_the_same_tool_and_prefix() {
    let (handle, mut control) = agent_execution_channel(4);
    let request = approval_request("shell", "cargo test -p golutra-agent-runtime");
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: request.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::ResourcePrefix,
            resource_prefix: Some("cargo test".to_owned()),
            reason: "cargo tests".to_owned(),
        })
        .await
        .expect("resolution queued");
    control
        .wait_for_approval(&request)
        .await
        .expect("resolution accepted");

    assert!(
        control
            .scoped_approval(&approval_request(
                "shell",
                "cargo test -p golutra-agent-client"
            ))
            .is_some()
    );
    assert!(
        control
            .scoped_approval(&approval_request(
                "write_file",
                "cargo test -p golutra-agent-client"
            ))
            .is_none()
    );
    assert!(
        control
            .scoped_approval(&approval_request("shell", "cargo check"))
            .is_none()
    );
    assert!(
        control
            .scoped_approval(&approval_request("shell", "cargo test; rm -rf /"))
            .is_none()
    );
}

#[tokio::test]
async fn session_approval_matches_later_requests_in_the_same_execution() {
    let (handle, mut control) = agent_execution_channel(4);
    let request = approval_request("shell", "cargo test");
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: request.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Session,
            resource_prefix: None,
            reason: "task scope".to_owned(),
        })
        .await
        .expect("resolution queued");
    control
        .wait_for_approval(&request)
        .await
        .expect("resolution accepted");

    assert!(
        control
            .scoped_approval(&approval_request("write_file", "outside.txt"))
            .is_some()
    );
    let (_, fresh_control) = agent_execution_channel(4);
    assert!(
        fresh_control
            .scoped_approval(&approval_request("shell", "cargo test"))
            .is_none()
    );
}

#[tokio::test]
async fn invalid_prefixes_and_denials_never_create_grants() {
    for (decision, prefix) in [
        (ApprovalDecision::Approved, Some("outside/".to_owned())),
        (ApprovalDecision::Denied, Some("src/".to_owned())),
    ] {
        let (handle, mut control) = agent_execution_channel(4);
        let request = approval_request("read_file", "src/runtime.rs");
        handle
            .resolve_approval(ApprovalResolution {
                approval_id: request.approval_id,
                decision,
                scope: ApprovalScope::ResourcePrefix,
                resource_prefix: prefix,
                reason: "invalid grant".to_owned(),
            })
            .await
            .expect("resolution queued");
        let resolution = control
            .wait_for_approval(&request)
            .await
            .expect("resolution accepted");

        assert_eq!(resolution.scope, ApprovalScope::Once);
        assert_eq!(resolution.resource_prefix, None);
        assert!(control.approval_grants.is_empty());
    }
}

#[tokio::test]
async fn structured_question_round_trip_is_validated_and_model_visible() {
    let workspace = tempdir().expect("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_answer = Arc::new(AtomicBool::new(false));
    let provider = StructuredQuestionProvider {
        calls,
        saw_answer: saw_answer.clone(),
        contract: MockProvider::text_response("unused").contract(),
    };
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let harness = AgentHarness::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(4);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        harness
            .execute_configured(
                ConfiguredAgentRun::new(AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "ask for an output format".to_owned(),
                    completion_criteria: Vec::new(),
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: vec!["ask_user".to_owned()],
                })
                .with_tool_profile(AgentToolProfile::Full),
                control,
                move |event| {
                    let _ = trace_tx.send(event);
                },
            )
            .await
    });
    let question = loop {
        let event = trace_rx.recv().await.expect("question trace");
        if let AgentLoopTraceEvent::UserQuestionRequested(question) = event {
            break question;
        }
    };
    assert!(!task.is_finished());
    handle
        .resolve_question(UserQuestionResolution {
            question_id: question.question_id,
            answers: vec![UserQuestionAnswer {
                question_id: "format".to_owned(),
                selected_option_ids: vec!["json".to_owned()],
                free_text: Some("Pretty-print with two-space indentation".to_owned()),
            }],
            reason: "test answer".to_owned(),
        })
        .await
        .expect("answer queued");

    let outcome = task.await.expect("task joins").expect("loop completes");
    assert!(saw_answer.load(Ordering::SeqCst));
    assert_eq!(outcome.final_message.as_deref(), Some("JSON selected"));
    assert!(outcome.tool_reports.iter().any(|report| {
        report.envelope.tool_name == "ask_user"
            && report.envelope.structured_facts["answers"][0]["selected_option_ids"][0] == "json"
            && report.envelope.structured_facts["answers"][0]["free_text"]
                == "Pretty-print with two-space indentation"
    }));
}

#[cfg(unix)]
#[tokio::test]
async fn paused_approval_does_not_execute_tool_until_resume() {
    let workspace = tempdir().expect("workspace");
    let output = workspace.path().join("paused.txt");
    let provider = MockProvider::tool_call("shell", json!({"command": "touch paused.txt"}));
    let executor = BasicToolExecutor::new(WorkspacePolicy::new(workspace.path()).expect("policy"));
    let agent_loop = AgentLoop::new(provider, ContextBuilder::default(), executor);
    let (handle, control) = agent_execution_channel(4);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        agent_loop
            .run_with_control_and_trace(
                AgentTaskRequest {
                    session_id: SessionId::new(),
                    task_id: TaskId::new(),
                    turn_id: TurnId::new(),
                    objective: "run command after resume".to_owned(),
                    completion_criteria: vec!["command evidence".to_owned()],
                    output_schema: None,
                    touched_code: false,
                    contributors: Vec::new(),
                    tools: vec!["shell".to_owned()],
                },
                control,
                move |event| {
                    let _ = trace_tx.send(event);
                },
            )
            .await
    });
    let approval = loop {
        let event = trace_rx.recv().await.expect("approval trace");
        if let AgentLoopTraceEvent::ApprovalRequested(approval) = event {
            break approval;
        }
    };

    handle.pause();
    handle
        .resolve_approval(ApprovalResolution {
            approval_id: approval.approval_id,
            decision: ApprovalDecision::Approved,
            scope: ApprovalScope::Once,
            resource_prefix: None,
            reason: "approved while paused".to_owned(),
        })
        .await
        .expect("approval resolves");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(!output.exists());
    assert!(!task.is_finished());
    handle.resume();
    let outcome = task.await.expect("task joins").expect("loop completes");
    assert!(output.exists(), "{:?}", outcome.tool_reports);
    assert_eq!(
        outcome.tool_reports[0].envelope.status,
        ToolResultStatus::Ok
    );
}

#[test]
fn checkpoint_restores_file_before_image_without_touching_git() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let source = workspace.path().join("src/lib.rs");
    fs::create_dir_all(source.parent().unwrap()).expect("parent");
    fs::write(&source, "pub fn value() -> u8 { 1 }").expect("source");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());

    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[FileBeforeImage {
                path: PathBuf::from("src/lib.rs"),
                content: Some(b"pub fn value() -> u8 { 1 }".to_vec()),
                unix_mode: Some(0o755),
                metadata: None,
            }],
            ToolCallId::new(),
        )
        .expect("checkpoint");

    fs::write(&source, "pub fn value() -> u8 { 2 }").expect("updated source");
    manager
        .restore_checkpoint(checkpoint.checkpoint_id)
        .expect("checkpoint restores");

    assert_eq!(checkpoint.changed_files, vec!["src/lib.rs"]);
    assert!(checkpoint_fingerprint(&checkpoint).starts_with("sha256:"));
    assert_eq!(
        fs::read_to_string(&source).expect("restored source"),
        "pub fn value() -> u8 { 1 }"
    );
    assert!(!workspace.path().join(".git").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let checkpoint_dir = checkpoint_root
            .path()
            .join(checkpoint.checkpoint_id.to_string());
        let mode = |path: &Path| {
            fs::metadata(path)
                .expect("checkpoint metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(checkpoint_root.path()), 0o700);
        assert_eq!(mode(&checkpoint_dir), 0o700);
        assert_eq!(mode(&checkpoint_dir.join("manifest.json")), 0o600);
        assert_eq!(mode(&checkpoint_dir.join("files/src/lib.rs")), 0o600);
        assert_eq!(mode(&source), 0o755);
    }
}

#[cfg(unix)]
#[test]
fn checkpoints_hard_link_identical_before_images() {
    use std::os::unix::fs::MetadataExt;

    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    fs::write(workspace.path().join("shared.txt"), "same baseline").expect("baseline");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());
    let before_image = FileBeforeImage {
        path: PathBuf::from("shared.txt"),
        content: Some(b"same baseline".to_vec()),
        unix_mode: Some(0o644),
        metadata: None,
    };
    let first = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            std::slice::from_ref(&before_image),
            ToolCallId::new(),
        )
        .expect("first checkpoint");
    let second = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            std::slice::from_ref(&before_image),
            ToolCallId::new(),
        )
        .expect("second checkpoint");

    let first_path = checkpoint_root
        .path()
        .join(first.checkpoint_id.to_string())
        .join("files/shared.txt");
    let second_path = checkpoint_root
        .path()
        .join(second.checkpoint_id.to_string())
        .join("files/shared.txt");
    let first_metadata = fs::metadata(first_path).expect("first checkpoint file");
    let second_metadata = fs::metadata(second_path).expect("second checkpoint file");

    assert_eq!(first_metadata.ino(), second_metadata.ino());
    assert!(first_metadata.nlink() >= 3);
}

#[test]
fn checkpoint_retention_keeps_only_the_latest_bounded_set() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());
    for _ in 0..3 {
        manager
            .create_checkpoint(
                WorkspaceId::new(),
                TaskId::new(),
                TurnId::new(),
                &[],
                ToolCallId::new(),
            )
            .expect("checkpoint");
    }

    assert_eq!(manager.checkpoint_count().expect("count"), 3);
    assert_eq!(manager.prune_checkpoints(1).expect("prune"), 2);
    assert_eq!(manager.checkpoint_count().expect("count"), 1);
}

#[test]
fn checkpoint_restore_removes_file_created_by_task() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let source = workspace.path().join("created.txt");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());

    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[FileBeforeImage {
                path: PathBuf::from("created.txt"),
                content: None,
                unix_mode: None,
                metadata: None,
            }],
            ToolCallId::new(),
        )
        .expect("checkpoint");

    fs::write(&source, "created by task").expect("created source");
    manager
        .restore_checkpoint(checkpoint.checkpoint_id)
        .expect("checkpoint restores");

    assert!(!source.exists());
}

#[test]
fn checkpoint_supports_missing_nested_parent_without_creating_workspace_dirs() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let source = workspace.path().join("nested/deep/created.txt");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());

    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[FileBeforeImage {
                path: source.clone(),
                content: None,
                unix_mode: None,
                metadata: None,
            }],
            ToolCallId::new(),
        )
        .expect("checkpoint records a new nested file");

    assert_eq!(checkpoint.changed_files, vec!["nested/deep/created.txt"]);
    assert!(!source.parent().expect("source parent").exists());

    fs::create_dir_all(source.parent().expect("source parent")).expect("create task parent");
    fs::write(&source, "created by task").expect("created source");
    manager
        .restore_checkpoint(checkpoint.checkpoint_id)
        .expect("checkpoint restores");
    assert!(!source.exists());
}

#[test]
fn checkpoint_rejects_parent_directory_escape() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, "secret").expect("outside file");
    let checkpoint_root = tempdir().expect("checkpoint");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());

    let result = manager.create_checkpoint(
        WorkspaceId::new(),
        TaskId::new(),
        TurnId::new(),
        &[FileBeforeImage {
            path: outside_file,
            content: Some(b"secret".to_vec()),
            unix_mode: None,
            metadata: None,
        }],
        ToolCallId::new(),
    );

    assert!(matches!(result, Err(CheckpointError::OutsideWorkspace(_))));
}

#[test]
fn checkpoint_restore_rejects_traversal_in_a_tampered_manifest() {
    let root = tempdir().expect("root");
    let workspace = root.path().join("workspace");
    let checkpoint_root = root.path().join("checkpoints");
    fs::create_dir(&workspace).expect("workspace");
    let outside = root.path().join("outside.txt");
    fs::write(&outside, "keep").expect("outside file");
    let manager = WorkspaceCheckpointManager::new(&workspace, &checkpoint_root);
    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[FileBeforeImage {
                path: PathBuf::from("created.txt"),
                content: None,
                unix_mode: None,
                metadata: None,
            }],
            ToolCallId::new(),
        )
        .expect("checkpoint");
    let manifest = checkpoint_root
        .join(checkpoint.checkpoint_id.to_string())
        .join("manifest.json");
    fs::write(
        manifest,
        serde_json::to_vec(&json!({
            "entries": [{
                "path": "../outside.txt",
                "existed": false,
                "checksum": null
            }]
        }))
        .expect("manifest"),
    )
    .expect("tamper manifest");

    let error = manager
        .restore_checkpoint(checkpoint.checkpoint_id)
        .expect_err("traversal must be rejected");

    assert!(matches!(error, CheckpointError::InvalidManifest(_)));
    assert_eq!(
        fs::read_to_string(outside).expect("outside remains"),
        "keep"
    );
}

#[test]
fn checkpoint_validates_every_entry_before_restoring_any_file() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let first = workspace.path().join("first.txt");
    let second = workspace.path().join("second.txt");
    fs::write(&first, "first before").expect("first before");
    fs::write(&second, "second before").expect("second before");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());
    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[
                FileBeforeImage {
                    path: PathBuf::from("first.txt"),
                    content: Some(b"first before".to_vec()),
                    unix_mode: None,
                    metadata: None,
                },
                FileBeforeImage {
                    path: PathBuf::from("second.txt"),
                    content: Some(b"second before".to_vec()),
                    unix_mode: None,
                    metadata: None,
                },
            ],
            ToolCallId::new(),
        )
        .expect("checkpoint");
    fs::write(&first, "first after").expect("first after");
    fs::write(&second, "second after").expect("second after");
    let manifest = checkpoint_root
        .path()
        .join(checkpoint.checkpoint_id.to_string())
        .join("manifest.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("manifest")).expect("manifest JSON");
    value["entries"][1]["checksum"] = json!("sha256:tampered");
    fs::write(
        &manifest,
        serde_json::to_vec(&value).expect("manifest JSON"),
    )
    .expect("tamper manifest");

    assert!(matches!(
        manager.restore_checkpoint(checkpoint.checkpoint_id),
        Err(CheckpointError::InvalidManifest(_))
    ));
    assert_eq!(fs::read_to_string(first).unwrap(), "first after");
    assert_eq!(fs::read_to_string(second).unwrap(), "second after");
}

#[test]
fn checkpoint_rejects_gitignored_before_images() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    fs::write(workspace.path().join(".gitignore"), "ignored/\n*.secret\n").expect("gitignore");
    fs::create_dir(workspace.path().join("ignored")).expect("ignored directory");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());

    for path in ["ignored/new.txt", "token.secret"] {
        let result = manager.create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &[FileBeforeImage {
                path: workspace.path().join(path),
                content: None,
                unix_mode: None,
                metadata: None,
            }],
            ToolCallId::new(),
        );

        assert!(
            matches!(result, Err(CheckpointError::Excluded(_))),
            "{path}"
        );
    }
}

#[test]
fn partial_checkpoint_filter_omits_ignored_images_but_keeps_safe_files() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let checkpoint_root = tempdir().expect("checkpoint");
    fs::write(
        workspace.path().join(".gitignore"),
        ".gitignore\n*.secret\n",
    )
    .expect("gitignore");
    fs::write(workspace.path().join("safe.txt"), "safe").expect("safe file");
    fs::write(workspace.path().join("token.secret"), "secret").expect("ignored file");
    fs::write(outside.path().join("external.txt"), "external").expect("outside file");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());
    let before_images = [
        FileBeforeImage {
            path: workspace.path().join(".gitignore"),
            content: Some(b".gitignore\n*.secret\n".to_vec()),
            unix_mode: None,
            metadata: None,
        },
        FileBeforeImage {
            path: workspace.path().join("safe.txt"),
            content: Some(b"safe".to_vec()),
            unix_mode: None,
            metadata: None,
        },
        FileBeforeImage {
            path: workspace.path().join("token.secret"),
            content: Some(b"secret".to_vec()),
            unix_mode: None,
            metadata: None,
        },
        FileBeforeImage {
            path: outside.path().join("external.txt"),
            content: Some(b"external".to_vec()),
            unix_mode: None,
            metadata: None,
        },
    ];

    let (retained, excluded_count) = manager
        .filter_checkpointable_before_images(&before_images)
        .expect("partial selection");
    let checkpoint = manager
        .create_checkpoint(
            WorkspaceId::new(),
            TaskId::new(),
            TurnId::new(),
            &retained,
            ToolCallId::new(),
        )
        .expect("partial checkpoint");

    assert_eq!(excluded_count, 3);
    assert_eq!(retained.len(), 1);
    assert_eq!(checkpoint.changed_files, vec!["safe.txt"]);
}

#[test]
fn partial_checkpoint_filter_bounds_large_workspace_snapshots() {
    let workspace = tempdir().expect("workspace");
    let checkpoint_root = tempdir().expect("checkpoint");
    let manager = WorkspaceCheckpointManager::new(workspace.path(), checkpoint_root.path());
    let before_images = (0..130)
        .map(|index| {
            let path = workspace.path().join(format!("file-{index:03}.txt"));
            fs::write(&path, index.to_string()).expect("workspace file");
            FileBeforeImage {
                path,
                content: Some(index.to_string().into_bytes()),
                unix_mode: None,
                metadata: None,
            }
        })
        .collect::<Vec<_>>();

    let (retained, excluded_count) = manager
        .filter_checkpointable_before_images(&before_images)
        .expect("bounded partial selection");

    assert_eq!(retained.len(), 128);
    assert_eq!(excluded_count, 2);
    assert_eq!(
        retained.first().map(|image| &image.path),
        Some(&before_images[0].path)
    );
    assert_eq!(
        retained.last().map(|image| &image.path),
        Some(&before_images[127].path)
    );
}
