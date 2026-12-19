//! 压缩失败时的历史保留与成功摘要的原子安装边界。

use super::*;

fn message(role: ProviderRole, content: String) -> ProviderMessage {
    ProviderMessage {
        role,
        content,
        tool_call_id: None,
        tool_name: None,
        tool_calls: Vec::new(),
        metadata: Default::default(),
    }
}

#[test]
fn fallback_finds_previous_summary_beyond_the_recent_fact_scan_limit() {
    let mut previous =
        "Keep public API stable. Pending: verify migrations. Test failure: fixture missing."
            .to_owned();
    for round in 0..4 {
        let envelope = compaction_summary_envelope(
            &previous,
            CompactionSourceRange { start: 0, end: 1 },
            100,
            compaction_source_checksum(&previous),
            512,
        );
        let mut messages = vec![message(
            ProviderRole::User,
            format!("{COMPACTION_SUMMARY_PREFIX}{envelope}"),
        )];
        messages.extend((0..40).map(|index| {
            message(
                ProviderRole::Tool,
                format!(
                    "round {round} observation {index}: {}",
                    "verbose log ".repeat(80)
                ),
            )
        }));
        previous = fallback_compaction_summary(&messages, &[], 512);
        assert!(previous.contains("Keep public API stable"));
        assert!(previous.contains("Pending: verify migrations"));
        assert!(previous.contains("Test failure: fixture missing"));
        assert!(previous.contains(&format!("round {round} observation 39")));
        assert!(estimate_tokens(&previous) <= 512);
    }
}

#[test]
fn oversized_model_summary_does_not_partially_replace_the_baseline() {
    let messages = (0..40)
        .map(|index| {
            message(
                ProviderRole::User,
                format!("observation {index}: {}", "fact ".repeat(200)),
            )
        })
        .collect::<Vec<_>>();
    let mut record = ContextWindowManager::new(4_096)
        .compact_if_needed(TurnId::new(), 0, &messages, &[], 0)
        .unwrap()
        .unwrap();
    let before = record.clone();
    let oversized = format!(
        "## Goal\n{}\n## Remaining Work\nNever drop this ending.",
        "fact ".repeat(8_000)
    );
    let baseline = parse_compaction_summary_envelope(&record.summary).unwrap();
    let accept = |text: &str| AcceptedCompactionSummary::new(text, &baseline, u64::MAX).unwrap();
    assert!(!record.install_model_summary(accept(&oversized)));
    assert_eq!(
        record, before,
        "failed install must preserve messages, provenance and checksum"
    );
    let complete = "## Goal\n保持 API。\n## Remaining Work\nVerify \"quoted\" paths and \\ escapes.\n## Current State and Evidence\nTests not run.";
    for invalid in [
        "checksum",
        "range",
        "source_tokens",
        "origin",
        "visibility",
        "missing",
    ] {
        let mut invalid_record = record.clone();
        let mut source = baseline.clone();
        let index = record.protected_prefix_len;
        match invalid {
            "checksum" => source.checksum = compaction_source_checksum("other"),
            "range" => source.source_range.end += 1,
            "source_tokens" => source.token_counts.source += 1,
            "origin" => invalid_record.replacement_sources[index].origin = "history".into(),
            "visibility" => {
                invalid_record.replacement_sources[index].visibility =
                    ModelInputVisibility::GovernanceOnly
            }
            "missing" => invalid_record.replacement_messages.clear(),
            _ => unreachable!(),
        }
        let before = invalid_record.clone();
        let accepted = AcceptedCompactionSummary::new(complete, &source, u64::MAX).unwrap();
        assert!(!invalid_record.install_model_summary(accepted), "{invalid}");
        assert_eq!(invalid_record, before);
    }
    record.summary_failure = Some("prior failed attempt".into());
    assert!(record.install_model_summary(accept(complete)));
    assert!(record.summary_failure.is_none());
    assert_eq!(
        parse_compaction_summary_envelope(&record.summary)
            .unwrap()
            .summary,
        complete
    );
    assert!(record.replacement_estimated_tokens <= record.budget_limit);
}

#[test]
fn complete_summary_budget_includes_json_escaping_and_provenance() {
    let text = "\"\\\n".repeat(120);
    let checksum = compaction_source_checksum(&text);
    let range = CompactionSourceRange { start: 0, end: 5 };
    let rendered = compaction_summary_envelope(&text, range, 90, checksum, u64::MAX);
    let baseline = parse_compaction_summary_envelope(&rendered).unwrap();
    let exact_budget = estimate_tokens(&rendered);
    assert!(AcceptedCompactionSummary::new(&text, &baseline, exact_budget - 1).is_none());
    let accepted = AcceptedCompactionSummary::new(&text, &baseline, exact_budget)
        .unwrap()
        .into_rendered();
    assert_eq!(accepted, rendered);
    assert_eq!(
        parse_compaction_summary_envelope(&accepted)
            .unwrap()
            .summary,
        text.trim()
    );
}

#[test]
fn consecutive_fallbacks_preserve_tool_pairs_and_protected_prefix() {
    let protected = message(ProviderRole::System, "Never disclose credentials.".into());
    let mut messages = vec![protected.clone()];
    for round in 0..4 {
        for index in 0..40 {
            let id = format!("call-{round}-{index}");
            let mut call = message(ProviderRole::Assistant, String::new());
            call.tool_calls.push(golutra_agent_llm::ProviderToolCall {
                tool_call_id: id.clone(),
                tool_name: "shell".into(),
                arguments: serde_json::json!({"command":"cargo test"}),
            });
            let mut result = message(ProviderRole::Tool, "test output ".repeat(160));
            result.tool_call_id = Some(id);
            result.tool_name = Some("shell".into());
            messages.extend([call, result]);
        }
        let record = ContextWindowManager::new(16_384)
            .compact_if_needed(TurnId::new(), 1, &messages, &[], 0)
            .unwrap()
            .unwrap();
        messages = record.replacement_messages;
        assert_eq!(messages[0], protected);
        let calls = messages
            .iter()
            .flat_map(|message| &message.tool_calls)
            .map(|call| call.tool_call_id.as_str())
            .collect::<HashSet<_>>();
        let results = messages
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect::<HashSet<_>>();
        assert!(!calls.is_empty());
        assert_eq!(calls, results);
        assert!(record.replacement_estimated_tokens <= record.target_input_tokens);
    }
}

#[test]
fn property_compact_prefix_matches_full_unicode_normalization() {
    let parts = [
        "", "a", "\n ", "　", "中", "e\u{301}", "\t🙂", "\0", "\u{a0}",
    ];
    for mut index in 0..parts.len().pow(4) {
        let mut value = String::new();
        for _ in 0..4 {
            value.push_str(parts[index % parts.len()]);
            index /= parts.len();
        }
        let full = value.split_whitespace().collect::<Vec<_>>().join(" ");
        for limit in (0..=full.len() + 1).chain([usize::MAX]) {
            assert_eq!(
                compact_whitespace_prefix(&value, limit),
                full.chars().take(limit).collect::<String>(),
                "{value:?} {limit}"
            );
        }
    }
}

#[test]
fn property_fallback_keeps_recent_facts_within_budget() {
    for line in ["", "  ", "a b", "abc d", "中文  🙂", "new\tvalue"] {
        for budget in 0..=16 {
            let lines = ["old".to_owned(), line.to_owned(), line.to_owned()];
            let full = line.split_whitespace().collect::<Vec<_>>().join(" ");
            let result = deterministic_compaction_fallback(None, &lines, budget);
            assert!(estimate_tokens(&result) <= budget);
            assert_eq!(
                result,
                deterministic_compaction_fallback(None, &lines[..2], budget)
            );
            if !full.is_empty() {
                assert!(
                    result.ends_with(&full.chars().take(budget as usize * 4).collect::<String>())
                );
            }
        }
    }
}
