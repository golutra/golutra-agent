//! 评估、回归与演进命令共用调用方的运行时连接，统一由入口负责关闭。

use std::path::Path;

use golutra_agent_client::{RunBundleExporter, RuntimeTransport, TaskTraceClient};
use golutra_agent_core::{SessionId, TraceView};
use golutra_agent_eval::{ExternalEvaluationRecord, external_evaluation_result_digest};
use golutra_agent_protocol::{
    RuntimeQueryKind, SessionCommand, SessionCommandKind, TaskTraceRequest,
};
use serde_json::json;

use super::{
    CampaignCommand, EvalCommand, EvaluationPartitionArg, EvolutionCommand, EvolutionSkillCommand,
    command, parse_task_id, print_command_ack, print_runtime_query,
};

pub(super) async fn run_eval(
    transport: &RuntimeTransport,
    session_id: SessionId,
    evaluation: EvalCommand,
    opened_run_bundle: Option<&Path>,
) -> miette::Result<()> {
    let request = match evaluation {
        EvalCommand::Results => {
            return print_runtime_query(transport, session_id, RuntimeQueryKind::EvaluationResults)
                .await;
        }
        EvalCommand::Improvements => {
            return print_runtime_query(
                transport,
                session_id,
                RuntimeQueryKind::ImprovementCandidates,
            )
            .await;
        }
        EvalCommand::Candidates => {
            return print_runtime_query(
                transport,
                session_id,
                RuntimeQueryKind::AutomationCandidates,
            )
            .await;
        }
        EvalCommand::Regress {
            candidate_id,
            candidate_files,
            candidate_digest,
        } => {
            let files = read_candidate_files(&candidate_files)?;
            command(
                session_id,
                SessionCommandKind::RunRegression,
                json!({
                    "candidate_id": candidate_id,
                    "candidate_files": files,
                    "candidate_digest": candidate_digest,
                }),
            )
        }
        EvalCommand::Review {
            candidate_id,
            decision,
            reason,
        } => command(
            session_id,
            SessionCommandKind::ReviewCandidate,
            json!({
                "candidate_id": candidate_id,
                "decision": decision.as_str(),
                "reason": reason,
            }),
        ),
        EvalCommand::Apply { candidate_id } => command(
            session_id,
            SessionCommandKind::ApplyCandidate,
            json!({"candidate_id": candidate_id}),
        ),
        EvalCommand::Rollback {
            candidate_id,
            reason,
        } => command(
            session_id,
            SessionCommandKind::RollbackCandidate,
            json!({
                "candidate_id": candidate_id,
                "reason": reason,
            }),
        ),
        EvalCommand::RecordBenchmark { file } => {
            let content = std::fs::read_to_string(&file).map_err(|error| {
                miette::miette!("failed to read benchmark {}: {error}", file.display())
            })?;
            let run: golutra_agent_eval::BenchmarkRun = serde_json::from_str(&content)
                .map_err(|error| miette::miette!("benchmark JSON is invalid: {error}"))?;
            command(
                session_id,
                SessionCommandKind::RecordBenchmark,
                json!({"run": run}),
            )
        }
        EvalCommand::Ingest {
            file,
            artifact_base,
        } => {
            return ingest(
                transport,
                session_id,
                &file,
                artifact_base.as_deref(),
                opened_run_bundle,
            )
            .await;
        }
        EvalCommand::CompareCounterfactual { group_id } => command(
            session_id,
            SessionCommandKind::CompareCounterfactual,
            json!({"group_id": group_id}),
        ),
    };
    print_command_ack(transport, request).await
}

async fn ingest(
    transport: &RuntimeTransport,
    session_id: SessionId,
    file: &Path,
    artifact_base: Option<&Path>,
    opened_run_bundle: Option<&Path>,
) -> miette::Result<()> {
    let artifact_base_path =
        evaluation_artifact_base_path(file, artifact_base).map_err(|error| {
            miette::miette!(
                "failed to resolve evaluation artifact base for {}: {error}",
                file.display()
            )
        })?;
    let content = std::fs::read_to_string(file).map_err(|error| {
        miette::miette!(
            "failed to read external evaluation {}: {error}",
            file.display()
        )
    })?;
    let mut value: serde_json::Value = serde_json::from_str(&content)
        .map_err(|error| miette::miette!("evaluation JSON is invalid: {error}"))?;
    let task_id = value
        .get("source_task_id")
        .and_then(serde_json::Value::as_str)
        .map(parse_task_id)
        .transpose()?
        .ok_or_else(|| miette::miette!("external evaluation source_task_id is required"))?;
    let trace = transport
        .complete_task_trace(TaskTraceRequest {
            session_id,
            task_id,
            view: TraceView::Full,
            cursor: None,
            limit: 512,
            wait_for_evaluation: true,
        })
        .await
        .map_err(|error| miette::miette!("{error}"))?;
    let existing_binding = value
        .get("evaluation_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|evaluation_id| {
            trace
                .evaluation
                .external_evaluations
                .iter()
                .find(|record| record.evaluation_id == evaluation_id)
        })
        .map(|record| {
            (
                record.base_trace_digest.as_str(),
                record.runtime_identity.as_str(),
            )
        });
    apply_external_evaluation_binding_defaults(
        &mut value,
        &trace.integrity.event_chain_digest,
        &trace.runtime_identity,
        existing_binding,
    );
    if value.get("trust").is_none() {
        value["trust"] = serde_json::Value::String("owner_local".to_owned());
    }
    value["ingested_at"] = serde_json::Value::String(chrono::Utc::now().to_rfc3339());
    if value.get("result_digest").is_none() {
        value["result_digest"] = serde_json::Value::String(String::new());
    }
    let mut record: ExternalEvaluationRecord = serde_json::from_value(value)
        .map_err(|error| miette::miette!("evaluation record is invalid: {error}"))?;
    if record.result_digest.is_empty() || record.result_digest == "auto" {
        record.result_digest = external_evaluation_result_digest(&record);
    }
    print_command_ack(
        transport,
        command(
            session_id,
            SessionCommandKind::IngestExternalEvaluation,
            json!({
                "record": record,
                "artifact_base_path": artifact_base_path,
            }),
        ),
    )
    .await?;
    if let Some(destination) = opened_run_bundle {
        let receipt = RunBundleExporter::new(transport)
            .refresh(destination)
            .await
            .map_err(|error| {
                miette::miette!(
                    "external evaluation was ingested but run bundle refresh failed: {error}"
                )
            })?;
        eprintln!(
            "golutra run bundle observations refreshed at {}; complete: {}",
            destination.display(),
            receipt.complete
        );
    }
    Ok(())
}

pub(super) fn campaign_request(
    session_id: SessionId,
    campaign: CampaignCommand,
) -> miette::Result<SessionCommand> {
    let CampaignCommand::Run {
        candidate_id,
        candidate_files,
        candidate_digest,
        case_refs,
        required_partitions,
        provider_matrix,
        seeds,
        minimum_trusted_external_pairs,
    } = campaign;
    let files = read_candidate_files(&candidate_files)?;
    Ok(command(
        session_id,
        SessionCommandKind::RunRegressionCampaign,
        json!({
            "candidate_id": candidate_id,
            "candidate_files": files,
            "candidate_digest": candidate_digest,
            "case_refs": case_refs,
            "required_partitions": required_partitions
                .into_iter()
                .map(EvaluationPartitionArg::as_str)
                .collect::<Vec<_>>(),
            "provider_matrix": provider_matrix,
            "seeds": seeds,
            "minimum_trusted_external_pairs": minimum_trusted_external_pairs,
        }),
    ))
}

pub(super) async fn run_evolution(
    transport: &RuntimeTransport,
    session_id: SessionId,
    evolution: EvolutionCommand,
) -> miette::Result<()> {
    let request = match evolution {
        EvolutionCommand::Status => {
            return print_runtime_query(transport, session_id, RuntimeQueryKind::EvolutionState)
                .await;
        }
        EvolutionCommand::Plan {
            objective,
            max_generated_tasks,
            max_selected_tasks,
            max_tool_calls_per_task,
            max_runtime_ms_per_task,
        } => command(
            session_id,
            SessionCommandKind::PlanEvolution,
            json!({
                "objective": objective,
                "budget": {
                    "max_generated_tasks": max_generated_tasks,
                    "max_selected_tasks": max_selected_tasks,
                    "max_tool_calls_per_task": max_tool_calls_per_task,
                    "max_runtime_ms_per_task": max_runtime_ms_per_task,
                },
            }),
        ),
        EvolutionCommand::Run { run_id } => command(
            session_id,
            SessionCommandKind::RunEvolution,
            json!({"run_id": run_id}),
        ),
        EvolutionCommand::Skill { command: skill } => match skill {
            EvolutionSkillCommand::Stage { candidate_id } => command(
                session_id,
                SessionCommandKind::StageSkill,
                json!({"candidate_id": candidate_id}),
            ),
            EvolutionSkillCommand::Review {
                skill_id,
                decision,
                reason,
                regression_refs,
            } => command(
                session_id,
                SessionCommandKind::ReviewSkill,
                json!({
                    "skill_id": skill_id,
                    "decision": decision.as_str(),
                    "reason": reason,
                    "regression_refs": regression_refs,
                }),
            ),
            EvolutionSkillCommand::Install { skill_id } => command(
                session_id,
                SessionCommandKind::InstallSkill,
                json!({"skill_id": skill_id}),
            ),
            EvolutionSkillCommand::Rollback { skill_id, reason } => command(
                session_id,
                SessionCommandKind::RollbackSkill,
                json!({"skill_id": skill_id, "reason": reason}),
            ),
        },
    };
    print_command_ack(transport, request).await
}

fn read_candidate_files(path: &Path) -> miette::Result<serde_json::Map<String, serde_json::Value>> {
    let content = std::fs::read_to_string(path).map_err(|error| {
        miette::miette!("failed to read candidate files {}: {error}", path.display())
    })?;
    serde_json::from_str(&content)
        .map_err(|error| miette::miette!("candidate files JSON is invalid: {error}"))
}

fn evaluation_artifact_base_path(
    file: &Path,
    explicit_base: Option<&Path>,
) -> std::io::Result<std::path::PathBuf> {
    let base = explicit_base.unwrap_or_else(|| {
        file.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    });
    let canonical = base.canonicalize()?;
    if !canonical.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "evaluation artifact base must be a directory",
        ));
    }
    Ok(canonical)
}

fn apply_external_evaluation_binding_defaults(
    value: &mut serde_json::Value,
    current_trace_digest: &str,
    current_runtime_identity: &str,
    existing_binding: Option<(&str, &str)>,
) {
    let (trace_digest, runtime_identity) =
        existing_binding.unwrap_or((current_trace_digest, current_runtime_identity));
    if value
        .get("base_trace_digest")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|value| value.is_empty() || value == "auto")
    {
        value["base_trace_digest"] = serde_json::Value::String(trace_digest.to_owned());
    }
    if value
        .get("runtime_identity")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|value| value.is_empty() || value == "auto")
    {
        value["runtime_identity"] = serde_json::Value::String(runtime_identity.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn campaign_preserves_candidate_partitions_and_execution_budget() {
        let root = tempfile::tempdir().unwrap();
        let candidate_files = root.path().join("candidate.json");
        std::fs::write(&candidate_files, r#"{"src/lib.rs":"fn changed() {}"}"#).unwrap();
        let session = SessionId::new();
        let request = campaign_request(
            session,
            CampaignCommand::Run {
                candidate_id: "candidate".into(),
                candidate_files,
                candidate_digest: Some("digest".into()),
                case_refs: vec!["fixture".into()],
                required_partitions: vec![
                    EvaluationPartitionArg::Holdout,
                    EvaluationPartitionArg::Source,
                ],
                provider_matrix: vec!["isolated-mock".into()],
                seeds: vec![0, 42],
                minimum_trusted_external_pairs: 3,
            },
        )
        .unwrap();
        assert_eq!(request.session_id, Some(session));
        assert_eq!(request.kind, SessionCommandKind::RunRegressionCampaign);
        assert_eq!(
            request.payload,
            json!({
                "candidate_id":"candidate", "candidate_files":{"src/lib.rs":"fn changed() {}"},
                "candidate_digest":"digest", "case_refs":["fixture"], "required_partitions":["holdout","source"],
                "provider_matrix":["isolated-mock"], "seeds":[0,42], "minimum_trusted_external_pairs":3
            })
        );
    }

    #[test]
    fn repeated_external_evaluation_uses_its_original_trace_binding() {
        let mut value = serde_json::json!({
            "base_trace_digest": "auto",
            "runtime_identity": "auto",
        });

        apply_external_evaluation_binding_defaults(
            &mut value,
            "sha256:current-overlay-trace",
            "build:current",
            Some(("sha256:original-source-trace", "build:original")),
        );

        assert_eq!(value["base_trace_digest"], "sha256:original-source-trace");
        assert_eq!(value["runtime_identity"], "build:original");

        let mut first_ingest = serde_json::json!({});
        apply_external_evaluation_binding_defaults(
            &mut first_ingest,
            "sha256:current-source-trace",
            "build:current",
            None,
        );
        assert_eq!(
            first_ingest["base_trace_digest"],
            "sha256:current-source-trace"
        );
        assert_eq!(first_ingest["runtime_identity"], "build:current");
    }

    #[test]
    fn evaluation_artifact_base_accepts_a_bare_relative_filename() {
        let base = evaluation_artifact_base_path(std::path::Path::new("evaluation.json"), None)
            .expect("relative evaluation base");

        assert_eq!(
            base,
            std::env::current_dir()
                .expect("current directory")
                .canonicalize()
                .expect("canonical current directory")
        );
    }

    #[test]
    fn evaluation_artifact_base_prefers_the_explicit_directory() {
        let directory = tempfile::tempdir().expect("artifact base");
        let base = evaluation_artifact_base_path(
            std::path::Path::new("/unrelated/evaluation.json"),
            Some(directory.path()),
        )
        .expect("explicit artifact base");

        assert_eq!(
            base,
            directory
                .path()
                .canonicalize()
                .expect("canonical artifact base")
        );
    }
}
