//! Durable post-task worker.
//!
//! Task execution and post-task evaluation have different lifetimes.  This
//! coordinator owns the worker loop and lease transitions while the host
//! remains the owner of event serialization and evaluation policy.

use std::sync::{Arc, Weak};

use super::*;

/// 终态事件提交后的轻量调度请求。请求本身不携带工具产物，避免在主执行路径复制大对象；
/// worker 会从 durable 事件重建完整评估输入。
#[derive(Debug)]
pub(crate) struct PostTaskScheduleRequest {
    pub(crate) task: HostedAgentTask,
    pub(crate) objective: String,
    pub(crate) task_status: TaskStatus,
    pub(crate) verification: Option<golutra_agent_core::VerificationRecord>,
    pub(crate) tool_count: usize,
    pub(crate) artifact_count: usize,
    pub(crate) failure_summary: Option<String>,
    pub(crate) latency: Duration,
}

#[derive(Debug, Clone)]
pub struct PostTaskCoordinator {
    host: Weak<RuntimeHost>,
}

impl PostTaskCoordinator {
    #[must_use]
    pub(crate) fn for_host(host: Arc<RuntimeHost>) -> Self {
        Self {
            host: Arc::downgrade(&host),
        }
    }

    pub(crate) fn start(
        host: &Arc<RuntimeHost>,
        schedule_rx: mpsc::UnboundedReceiver<PostTaskScheduleRequest>,
    ) -> tokio::task::JoinHandle<()> {
        let coordinator = Self {
            host: Arc::downgrade(host),
        };
        let worker_id = format!("{}:{}", host.instance_id, std::process::id());
        let shutdown = host.execution.shutdown.clone();
        tokio::spawn(async move {
            coordinator.run(worker_id, shutdown, schedule_rx).await;
        })
    }

    pub async fn status(&self, task_id: TaskId) -> Result<Option<PostTaskJob>, ClientError> {
        let Some(host) = self.host.upgrade() else {
            return Err(ClientError::TaskExecution(
                "runtime host is no longer available".to_owned(),
            ));
        };
        let job = host.storage.repositories.jobs.get_for_task(task_id).await?;
        ensure_job_in_workspace(&host, job.as_ref(), task_id)?;
        Ok(job)
    }

    pub async fn wait_for_terminal(
        &self,
        task_id: TaskId,
    ) -> Result<Option<PostTaskJob>, ClientError> {
        let Some(host) = self.host.upgrade() else {
            return Err(ClientError::TaskExecution(
                "runtime host is no longer available".to_owned(),
            ));
        };
        let current = host.storage.repositories.jobs.get_for_task(task_id).await?;
        ensure_job_in_workspace(&host, current.as_ref(), task_id)?;
        host.wait_for_deep_task_evaluation(task_id).await;
        let job = host.storage.repositories.jobs.get_for_task(task_id).await?;
        ensure_job_in_workspace(&host, job.as_ref(), task_id)?;
        Ok(job)
    }

    async fn run(
        self,
        worker_id: String,
        shutdown: tokio_util::sync::CancellationToken,
        mut schedule_rx: mpsc::UnboundedReceiver<PostTaskScheduleRequest>,
    ) {
        loop {
            // 新建 host 已在启动边界恢复过过期租约。先等本地调度或周期检查，
            // 避免空 worker 与首个 provider 上下文同时争抢单连接 SQLite。
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                request = schedule_rx.recv() => {
                    match request {
                        Some(request) => self.process_schedule(request).await,
                        None => return,
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(POST_TASK_JOB_IDLE_POLL_MILLIS)) => {}
            }
            let Some(host) = self.host.upgrade() else {
                return;
            };
            if host
                .storage
                .repositories
                .jobs
                .recover_expired(&host.workspace_id.to_string(), chrono::Utc::now())
                .await
                .is_err()
            {
                continue;
            }
            let workspace_id = host.workspace_id.to_string();
            let claimed = host
                .storage
                .repositories
                .jobs
                .claim(
                    &worker_id,
                    &workspace_id,
                    chrono::Utc::now(),
                    chrono::Duration::minutes(POST_TASK_JOB_LEASE_MINUTES),
                )
                .await;
            if let Ok(Some(job)) = claimed {
                self.process(job, &worker_id).await;
            }
        }
    }

    async fn process_schedule(&self, request: PostTaskScheduleRequest) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let task = request.task.clone();
        let result = host.schedule_task_evaluation_now(request).await;
        if let Err(error) = result {
            host.record_post_task_governance_failure(&task, "evaluation_scheduling", true, &error)
                .await;
        }
        host.execution
            .post_task_schedule_pending
            .fetch_sub(1, Ordering::SeqCst);
        host.signal_active_work_change();
    }

    async fn process(&self, job: PostTaskJob, worker_id: &str) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        if job.workspace_id != host.workspace_id.to_string() {
            return;
        }
        let context = host.reconstruct_post_task_context(&job).await;
        let mut started = host_event(
            0,
            job.session_id.parse().unwrap_or(host.default_session_id),
            Some(job.task_id),
            RuntimeEventType::PostTaskJobStarted,
            RuntimeEventSource::Evaluator,
            json!({"summary": "durable post-task evaluation started", "job_id": job.job_id, "attempt": job.attempt}),
        );
        started.turn_id = context.as_ref().ok().map(|(task, _)| task.turn_id);
        if !matches!(
            host.commit_job_events(&job, worker_id, vec![started], None, None)
                .await,
            Ok(true)
        ) {
            return;
        }
        let (task, input) = match context {
            Ok(value) => value,
            Err(error) => {
                self.finish_or_retry(&host, &job, worker_id, error.to_string())
                    .await;
                return;
            }
        };
        let bundle = host.storage.governance.evaluate_deep(input.clone());
        match host
            .commit_deep_evaluation(&job, worker_id, &task, &bundle)
            .await
        {
            Ok(false) => {}
            Ok(true) => {
                host.project_deep_evaluation(&job, &task, &input, Some(bundle))
                    .await
            }
            Err(error) => {
                self.finish_or_retry(&host, &job, worker_id, error.to_string())
                    .await
            }
        }
    }

    async fn finish_or_retry(
        &self,
        host: &RuntimeHost,
        job: &PostTaskJob,
        worker_id: &str,
        error: String,
    ) {
        let error = compact_event_summary(&error);
        let (kind, payload) = if job.attempt < job.max_attempts {
            (
                RuntimeEventType::RetryScheduled,
                json!({
                    "summary": "post-task evaluation retry scheduled", "job_id": job.job_id,
                    "error": error, "attempt": job.attempt,
                }),
            )
        } else {
            (
                RuntimeEventType::PostTaskJobFailed,
                json!({
                    "summary": "post-task evaluation exhausted its retry budget", "job_id": job.job_id,
                    "phase": "deep_evaluation", "terminal": true, "execution_outcome_unchanged": true,
                    "error": error, "attempt": job.attempt,
                }),
            )
        };
        let event = host_event(
            0,
            job.session_id.parse().unwrap_or(host.default_session_id),
            Some(job.task_id),
            kind,
            RuntimeEventSource::Evaluator,
            payload,
        );
        let _ = host
            .commit_job_events(job, worker_id, vec![event], None, Some(&error))
            .await;
    }
}

impl RuntimeHost {
    async fn commit_job_events(
        &self,
        job: &PostTaskJob,
        worker: &str,
        events: Vec<RuntimeEvent>,
        projection: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool, ClientError> {
        let _writer = self.execution.event_writer.lock().await;
        let mut previous = None;
        let mut prepared = Vec::with_capacity(events.len());
        for mut event in events {
            event.parent_event_id = previous;
            previous = Some(event.id);
            prepared.push(self.prepare_canonical_event(event).await?);
        }
        let committed = self
            .storage
            .repositories
            .jobs
            .transition_with_events(job, worker, prepared, projection, error)
            .await?;
        if committed.is_empty() {
            return Ok(false);
        }
        for event in committed {
            self.execution
                .next_sequence_no
                .fetch_max(event.sequence_no.saturating_add(1), Ordering::SeqCst);
            self.publish_committed_event(event).await?;
        }
        Ok(true)
    }

    async fn commit_deep_evaluation(
        &self,
        job: &PostTaskJob,
        worker: &str,
        task: &HostedAgentTask,
        bundle: &TaskEvaluationBundle,
    ) -> Result<bool, ClientError> {
        let projection = serde_json::to_string(bundle)?;
        let mut events = Self::evaluation_events(
            task,
            &bundle.review,
            &bundle.result,
            bundle.improvement_candidate.as_ref(),
            &bundle.automation_candidates,
        );
        events.push(agent_event(
            0,
            task,
            RuntimeEventType::PostTaskJobCompleted,
            RuntimeEventSource::Evaluator,
            json!({
                "summary": "durable post-task evaluation completed", "job_id": job.job_id,
                "result_refs": [format!("evaluation:{}", task.task_id)],
            }),
        ));
        self.commit_job_events(job, worker, events, Some(&projection), None)
            .await
    }

    /// 文件与 SQLite 无法共用事务。只有已提交的赢家可以投影，重启按作业互斥补写。
    async fn project_deep_evaluation(
        &self,
        job: &PostTaskJob,
        task: &HostedAgentTask,
        input: &TaskEvaluationInput,
        bundle: Option<TaskEvaluationBundle>,
    ) {
        let jobs = &self.storage.repositories.jobs;
        // 若其它宿主正在投影，由持锁者负责确认，不覆盖它的状态。
        let Ok(lease) = tokio::time::timeout(
            TASK_CONTROL_CLEANUP_TIMEOUT,
            self.acquire_command_lease(&format!("post-task-projection:{}", job.job_id)),
        )
        .await
        else {
            return;
        };
        let project = async {
            if let Err(error) = &lease {
                return Err(ClientError::Io(error.to_string()));
            }
            let bundle = match bundle {
                Some(bundle) if jobs.has_pending_projection(job).await? => bundle,
                Some(_) => return Ok::<(), ClientError>(()),
                None => {
                    let Some(json) = jobs.pending_projection(job).await? else {
                        return Ok(());
                    };
                    serde_json::from_str(&json)?
                }
            };
            let recorded = self.storage.governance.persist_evaluation(bundle).await?;
            if let Err(error) = self.promote_reconstructed_task_memory(task, input).await {
                self.record_post_task_governance_failure(task, "memory_quarantine", false, &error)
                    .await;
            }
            self.finish_evaluation_products(task, &recorded).await?;
            jobs.finish_projection(job, None).await?;
            Ok(())
        };
        if let Err(error) = project.await {
            let detail = compact_event_summary(&error.to_string());
            let _ = jobs.finish_projection(job, Some(&detail)).await;
            self.record_post_task_governance_failure(task, "evaluation_projection", false, &error)
                .await;
        }
        self.signal_active_work_change();
    }

    pub(super) async fn recover_evaluation_projections(&self) -> Result<(), ClientError> {
        for job in self
            .storage
            .repositories
            .jobs
            .pending_projections(&self.workspace_id.to_string())
            .await?
        {
            let (task, input) = self.reconstruct_post_task_context(&job).await?;
            self.project_deep_evaluation(&job, &task, &input, None)
                .await;
        }
        Ok(())
    }
}

pub(crate) fn ensure_job_in_workspace(
    host: &RuntimeHost,
    job: Option<&PostTaskJob>,
    task_id: TaskId,
) -> Result<(), ClientError> {
    if job.is_some_and(|job| job.workspace_id != host.workspace_id.to_string()) {
        return Err(ClientError::InvalidSession(format!(
            "task `{task_id}` was not found in the attached workspace"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    async fn running_job(host: &RuntimeHost, expires: chrono::DateTime<Utc>) -> PostTaskJob {
        let job = PostTaskJob {
            job_id: PostTaskJobId::new(),
            kind: PostTaskJobKind::DeepEvaluation,
            workspace_id: host.workspace_id.to_string(),
            session_id: host.default_session_id.to_string(),
            task_id: TaskId::new(),
            input_refs: Vec::new(),
            status: PostTaskJobStatus::Running,
            attempt: 1,
            max_attempts: 3,
            lease_owner: Some("worker".into()),
            lease_expires_at: Some(expires),
            result_refs: Vec::new(),
            last_error: None,
            created_at: Utc::now(),
            started_at: Some(Utc::now()),
            completed_at: None,
        };
        host.storage
            .store
            .enqueue_post_task_job(&job)
            .await
            .unwrap();
        job
    }

    #[tokio::test]
    async fn post_task_expired_or_reclaimed_attempt_cannot_write_results() {
        let host = RuntimeHost::in_memory().await.unwrap();
        let job = running_job(&host, Utc::now() - chrono::Duration::seconds(1)).await;
        let (task, input) = host.reconstruct_post_task_context(&job).await.unwrap();
        let bundle = host.storage.governance.evaluate_deep(input);
        assert!(
            !host
                .commit_deep_evaluation(&job, "worker", &task, &bundle)
                .await
                .unwrap()
        );
        let jobs = &host.storage.repositories.jobs;
        jobs.recover_expired(&job.workspace_id, Utc::now())
            .await
            .unwrap();
        let claimed = jobs
            .claim(
                "worker",
                &job.workspace_id,
                Utc::now(),
                chrono::Duration::minutes(1),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(jobs.start(job.job_id, "worker", Utc::now()).await.unwrap());
        // 即便同一个 worker 再次领取，旧 attempt 也不能越过条件更新。
        let mut stale = claimed.clone();
        stale.attempt = job.attempt;
        assert!(
            !host
                .commit_deep_evaluation(&stale, "worker", &task, &bundle)
                .await
                .unwrap()
        );
        assert!(
            !host
                .commit_deep_evaluation(&claimed, "other", &task, &bundle)
                .await
                .unwrap()
        );
        assert!(
            host.storage
                .evaluation_store
                .snapshot()
                .unwrap()
                .results
                .is_empty()
        );
        assert!(host.storage.memory_store.list().unwrap().is_empty());
        assert!(
            host.storage
                .store
                .load_events(task.session_id, Some(task.task_id), None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            host.commit_deep_evaluation(&claimed, "worker", &task, &bundle)
                .await
                .unwrap()
        );
        assert!(
            !host
                .commit_deep_evaluation(&claimed, "worker", &task, &bundle)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn post_task_completion_rolls_back_on_event_conflict_and_recovers_projection_on_restart()
    {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let host = RuntimeHost::from_home_and_cwd(home.path(), workspace.path())
            .await
            .unwrap();
        let job = running_job(&host, Utc::now() + chrono::Duration::minutes(1)).await;
        let (task, input) = host.reconstruct_post_task_context(&job).await.unwrap();
        let bundle = host.storage.governance.evaluate_deep(input);
        let result = agent_event(
            0,
            &task,
            RuntimeEventType::EvaluationCompleted,
            RuntimeEventSource::Evaluator,
            json!({}),
        );
        let mut completion = agent_event(
            0,
            &task,
            RuntimeEventType::PostTaskJobCompleted,
            RuntimeEventSource::Evaluator,
            json!({"job_id":job.job_id}),
        );
        completion.id = result.id;
        assert!(
            host.commit_job_events(&job, "worker", vec![result, completion], Some("{}"), None)
                .await
                .is_err()
        );
        let jobs = &host.storage.repositories.jobs;
        assert_eq!(
            jobs.by_id(job.job_id).await.unwrap().unwrap().status,
            PostTaskJobStatus::Running
        );
        assert!(!jobs.has_pending_projection(&job).await.unwrap());
        assert!(
            host.storage
                .store
                .load_events(task.session_id, Some(task.task_id), None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            host.commit_deep_evaluation(&job, "worker", &task, &bundle)
                .await
                .unwrap()
        );
        assert_eq!(
            jobs.by_id(job.job_id).await.unwrap().unwrap().status,
            PostTaskJobStatus::Succeeded
        );
        assert!(jobs.has_pending_projection(&job).await.unwrap());
        jobs.finish_projection(&job, Some("interrupted"))
            .await
            .unwrap();
        assert!(
            !jobs
                .has_nonterminal_for_workspace(&job.workspace_id)
                .await
                .unwrap()
        );
        assert!(
            host.storage
                .evaluation_store
                .snapshot()
                .unwrap()
                .results
                .is_empty()
        );
        drop(host);
        let restored = RuntimeHost::from_home_and_cwd(home.path(), workspace.path())
            .await
            .unwrap();
        restored.recover_evaluation_projections().await.unwrap();
        assert!(
            !restored
                .storage
                .repositories
                .jobs
                .has_pending_projection(&job)
                .await
                .unwrap()
        );
        let snapshot = restored.storage.evaluation_store.snapshot().unwrap();
        assert_eq!(snapshot.results.len(), 1);
        assert_eq!(snapshot.results[0].result_id, bundle.result.result_id);
        let events = restored
            .storage
            .store
            .load_events(task.session_id, Some(task.task_id), None)
            .await
            .unwrap();
        for kind in [
            RuntimeEventType::EvaluationCompleted,
            RuntimeEventType::PostTaskJobCompleted,
        ] {
            assert_eq!(events.iter().filter(|e| e.event_type == kind).count(), 1);
        }
        let end = events
            .iter()
            .position(|e| e.event_type == RuntimeEventType::PostTaskJobCompleted)
            .unwrap();
        for pair in events[..=end].windows(2) {
            assert_eq!(pair[1].parent_event_id, Some(pair[0].id));
        }
    }
}
