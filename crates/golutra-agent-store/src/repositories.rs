//! Explicit repository boundaries over the canonical SQLite store.
//!
//! `RuntimeStore` remains the migration and connection owner.  These small
//! handles make the fact-plane dependencies visible to application services:
//! event/projection/artifact/job/thread access can be passed independently and
//! can later be backed by separate physical stores without changing use cases.

use std::collections::HashSet;

use golutra_agent_core::{
    ArtifactId, ArtifactRecord, BackgroundResult, CommandId, ContextSnapshot, EvidenceId,
    EvidenceRecord, PostTaskJob, PostTaskJobId, PostTaskJobStatus, SessionId, TaskId, ThreadId,
    TurnId, VerificationPlan,
};
use golutra_agent_protocol::{
    ArtifactReadRequest, CommandAck, RuntimeEvent, SessionCursor, SessionRangeDirection,
};

use super::{
    ArtifactRange, CommandClaim, EventIntegrity, RuntimeStore, StateProjection, StoreResult,
    ThreadRecord,
};

/// The five logical repository seams used by the Runtime OS application layer.
#[derive(Debug, Clone)]
pub struct RuntimeRepositories {
    pub events: EventRepository,
    pub projections: ProjectionRepository,
    pub artifacts: ArtifactRepository,
    pub jobs: DurableJobRepository,
    pub threads: ThreadRepository,
}

impl RuntimeStore {
    #[must_use]
    pub fn repositories(&self) -> RuntimeRepositories {
        RuntimeRepositories {
            events: EventRepository {
                store: self.clone(),
            },
            projections: ProjectionRepository {
                store: self.clone(),
            },
            artifacts: ArtifactRepository {
                store: self.clone(),
            },
            jobs: DurableJobRepository {
                store: self.clone(),
            },
            threads: ThreadRepository {
                store: self.clone(),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventRepository {
    store: RuntimeStore,
}

impl EventRepository {
    pub async fn append(&self, event: &RuntimeEvent) -> StoreResult<()> {
        self.store.append_event(event).await
    }

    pub async fn append_assigning_sequence(
        &self,
        event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        self.store.append_event_assigning_sequence(event).await
    }

    pub async fn append_tool_completed_bundle(
        &self,
        event: RuntimeEvent,
        artifacts: &[(ArtifactRecord, Vec<u8>)],
        evidence: &[EvidenceRecord],
    ) -> StoreResult<RuntimeEvent> {
        self.store
            .append_tool_completed_bundle(event, artifacts, evidence)
            .await
    }

    pub async fn append_background_completed_bundle(
        &self,
        event: RuntimeEvent,
        artifacts: &[(ArtifactRecord, Vec<u8>)],
        evidence: &[EvidenceRecord],
        result: &BackgroundResult,
    ) -> StoreResult<RuntimeEvent> {
        self.store
            .append_background_completed_bundle(event, artifacts, evidence, result)
            .await
    }

    pub async fn max_sequence(&self) -> StoreResult<u64> {
        self.store.max_sequence_no().await
    }

    pub async fn load(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .load_events(session_id, task_id, after_sequence_no)
            .await
    }

    /// 排队状态只由最后一条入队、编辑、开始或取消事件决定。
    pub async fn latest_turn_queue_event(
        &self,
        session_id: SessionId,
        task_id: TaskId,
        turn_id: TurnId,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let row = sqlx::query_scalar::<_, String>(
            r#"
            SELECT event_json FROM runtime_events
            WHERE session_id = ? AND task_id = ? AND turn_id = ?
              AND event_type IN ('TurnQueued', 'TurnUpdated', 'TurnStarted', 'TurnCancelled')
            ORDER BY sequence_no DESC LIMIT 1
            "#,
        )
        .bind(session_id.to_string())
        .bind(task_id.to_string())
        .bind(turn_id.to_string())
        .fetch_optional(&self.store.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let event: RuntimeEvent = serde_json::from_str(&row)?;
        if event.session_id != session_id
            || event.task_id != Some(task_id)
            || event.turn_id != Some(turn_id)
        {
            return Err(super::StoreError::InvalidId(event.id.to_string()));
        }
        Ok(Some(event))
    }

    /// 序号全局递增，跨会话跳号时只检查区间内是否有本会话的遗漏。
    pub async fn has_events_between(
        &self,
        session: SessionId,
        after: u64,
        before: u64,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE session_id=? AND sequence_no>? AND sequence_no<?)"
        )
        .bind(session.to_string())
        .bind(i64::try_from(after).unwrap_or(i64::MAX))
        .bind(i64::try_from(before).unwrap_or(i64::MAX))
        .fetch_one(&self.store.pool).await?)
    }

    pub async fn latest_model_history(
        &self,
        session_id: SessionId,
    ) -> StoreResult<Option<RuntimeEvent>> {
        self.store.load_latest_model_history_event(session_id).await
    }

    pub async fn session_for_task(&self, task_id: TaskId) -> StoreResult<Option<SessionId>> {
        self.store.session_for_task(task_id).await
    }

    pub async fn load_page(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .load_events_page(session_id, task_id, after_sequence_no, limit)
            .await
    }

    pub async fn load_before(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        before_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .load_events_before(session_id, task_id, before_sequence_no, limit)
            .await
    }

    pub async fn integrity(
        &self,
        session_id: SessionId,
        task_id: TaskId,
    ) -> StoreResult<EventIntegrity> {
        self.store.event_integrity(session_id, task_id).await
    }

    pub async fn integrity_before(
        &self,
        session_id: SessionId,
        task_id: TaskId,
        before_sequence_no: u64,
    ) -> StoreResult<EventIntegrity> {
        self.store
            .event_integrity_before(session_id, task_id, Some(before_sequence_no))
            .await
    }

    pub async fn load_by_sequence(
        &self,
        session_id: SessionId,
        sequence_no: u64,
    ) -> StoreResult<Option<RuntimeEvent>> {
        self.store
            .load_event_by_sequence(session_id, sequence_no)
            .await
    }

    pub async fn load_recent(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .load_recent_events(session_id, task_id, after_sequence_no, limit)
            .await
    }

    pub async fn active_context_window(
        &self,
        session_id: SessionId,
        leaf_event_id: golutra_agent_core::EventId,
        recent_limit: u32,
        max_depth: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .load_active_context_window(session_id, leaf_event_id, recent_limit, max_depth)
            .await
    }

    pub async fn claim_command(
        &self,
        idempotency_key: &str,
        command_id: CommandId,
        provisional_ack: &CommandAck,
        receipt_event: RuntimeEvent,
    ) -> StoreResult<CommandClaim> {
        self.store
            .claim_command(idempotency_key, command_id, provisional_ack, receipt_event)
            .await
    }

    pub async fn complete_command(
        &self,
        idempotency_key: &str,
        command_id: CommandId,
        ack: &CommandAck,
        completion_event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        self.store
            .complete_command(idempotency_key, command_id, ack, completion_event)
            .await
    }
}

#[derive(Debug, Clone)]
pub struct ProjectionRepository {
    store: RuntimeStore,
}

impl ProjectionRepository {
    pub async fn state(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<StateProjection> {
        self.store.query_state(session_id, task_id).await
    }

    pub async fn user(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<golutra_agent_protocol::UserProjection> {
        self.store.user_projection(session_id, task_id).await
    }

    pub async fn debug(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<golutra_agent_protocol::DebugProjection> {
        self.store.debug_projection(session_id, task_id).await
    }

    pub async fn all_states(&self) -> StoreResult<Vec<StateProjection>> {
        self.store.list_session_states().await
    }

    pub async fn workspace_states(
        &self,
        workspace_root: &str,
    ) -> StoreResult<Vec<StateProjection>> {
        self.store
            .list_workspace_session_states(workspace_root)
            .await
    }
}

#[derive(Debug, Clone)]
pub struct ArtifactRepository {
    store: RuntimeStore,
}

impl ArtifactRepository {
    pub async fn store(&self, artifact: &ArtifactRecord, bytes: &[u8]) -> StoreResult<()> {
        self.store.store_artifact(artifact, bytes).await
    }

    pub async fn get(&self, artifact_id: ArtifactId) -> StoreResult<Option<ArtifactRecord>> {
        self.store.load_artifact(artifact_id).await
    }

    pub async fn find_by_content(
        &self,
        session_id: SessionId,
        artifact_type: &str,
        checksum: &str,
        size_bytes: u64,
    ) -> StoreResult<Option<ArtifactRecord>> {
        self.store
            .find_artifact_by_content(session_id, artifact_type, checksum, size_bytes)
            .await
    }

    pub async fn bytes(&self, artifact_id: ArtifactId) -> StoreResult<Option<Vec<u8>>> {
        self.store.load_artifact_bytes(artifact_id).await
    }

    pub async fn range(&self, request: &ArtifactReadRequest) -> StoreResult<Option<ArtifactRange>> {
        self.store.read_artifact_range(request).await
    }

    pub async fn store_context(&self, snapshot: &ContextSnapshot) -> StoreResult<()> {
        self.store.store_context_snapshot(snapshot).await
    }

    pub async fn contexts(&self, task_id: TaskId) -> StoreResult<Vec<ContextSnapshot>> {
        self.store.load_context_snapshots(task_id).await
    }

    pub async fn latest_context(
        &self,
        session_id: SessionId,
    ) -> StoreResult<Option<ContextSnapshot>> {
        self.store.load_latest_context_snapshot(session_id).await
    }

    pub async fn store_verification(&self, plan: &VerificationPlan) -> StoreResult<()> {
        self.store.store_verification_plan(plan).await
    }

    pub async fn verification(&self, task_id: TaskId) -> StoreResult<Option<VerificationPlan>> {
        self.store.load_verification_plan(task_id).await
    }

    pub async fn evidence_by_ids(
        &self,
        evidence_ids: &HashSet<EvidenceId>,
    ) -> StoreResult<Vec<EvidenceRecord>> {
        self.store.load_evidence_by_ids(evidence_ids).await
    }

    pub async fn evidence_for_artifacts(
        &self,
        artifact_ids: &HashSet<ArtifactId>,
    ) -> StoreResult<Vec<EvidenceRecord>> {
        self.store.load_evidence_records(artifact_ids).await
    }

    pub async fn store_evidence(&self, evidence: &EvidenceRecord) -> StoreResult<()> {
        self.store.store_evidence(evidence).await
    }
}

#[derive(Debug, Clone)]
pub struct DurableJobRepository {
    store: RuntimeStore,
}

impl DurableJobRepository {
    /// 领取记录同时是栅栏。拿到 SQLite 写锁后才读时钟，避免排队期间已过期的
    /// 执行者在恢复或再次领取前写入结果。事件与状态始终在同一事务内提交。
    pub async fn transition_with_events(
        &self,
        job: &PostTaskJob,
        worker_id: &str,
        mut events: Vec<RuntimeEvent>,
        projection: Option<&str>,
        error: Option<&str>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        use golutra_agent_protocol::RuntimeEventType as Kind;
        let Some(last) = events.last() else {
            return Ok(Vec::new());
        };
        let (status, previous) = match last.event_type {
            Kind::PostTaskJobStarted => ("running", "leased"),
            Kind::PostTaskJobCompleted
                if projection.is_some()
                    && events
                        .iter()
                        .any(|e| e.event_type == Kind::EvaluationCompleted) =>
            {
                ("succeeded", "running")
            }
            Kind::RetryScheduled if job.attempt < job.max_attempts => ("queued", "running"),
            Kind::PostTaskJobFailed if job.attempt >= job.max_attempts => ("failed", "running"),
            _ => {
                return Err(super::StoreError::InvalidBackgroundOperation(
                    "invalid evaluation transition".into(),
                ));
            }
        };
        if events
            .iter()
            .any(|e| e.task_id != Some(job.task_id) || e.session_id.to_string() != job.session_id)
            || (projection.is_some() != (status == "succeeded"))
            || last.payload.get("job_id").and_then(|value| value.as_str())
                != Some(job.job_id.to_string().as_str())
        {
            return Err(super::StoreError::InvalidBackgroundOperation(
                "mismatched evaluation event".into(),
            ));
        }
        let Some(expires) = job.lease_expires_at else {
            return Ok(Vec::new());
        };
        let mut tx = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now();
        if expires <= now {
            tx.rollback().await?;
            return Ok(Vec::new());
        }
        let refs = if status == "succeeded" {
            vec![format!("evaluation:{}", job.task_id)]
        } else {
            vec![]
        };
        let changed = sqlx::query(
            "UPDATE post_task_jobs SET status=?1, result_refs_json=?2, last_error=?3,
                pending_projection_json=?4,
                started_at=CASE WHEN ?1='running' THEN ?5 ELSE started_at END,
                completed_at=CASE WHEN ?1 IN ('succeeded','failed') THEN ?5 END,
                lease_owner=CASE WHEN ?1='running' THEN lease_owner END,
                lease_expires_at=CASE WHEN ?1='running' THEN lease_expires_at END
             WHERE job_id=?6 AND workspace_id=?7 AND session_id=?8 AND task_id=?9
               AND status=?10 AND lease_owner=?11 AND attempt=?12 AND lease_expires_at=?13",
        )
        .bind(status)
        .bind(serde_json::to_string(&refs)?)
        .bind(error)
        .bind(projection)
        .bind(now.to_rfc3339())
        .bind(job.job_id.to_string())
        .bind(&job.workspace_id)
        .bind(&job.session_id)
        .bind(job.task_id.to_string())
        .bind(previous)
        .bind(worker_id)
        .bind(i64::from(job.attempt))
        .bind(expires.to_rfc3339())
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(Vec::new());
        }
        for event in &mut events {
            event.sequence_no = super::next_sequence_in_transaction(&mut tx).await?;
            super::append_event_in_transaction(&mut tx, event).await?;
        }
        tx.commit().await?;
        Ok(events)
    }

    pub async fn pending_projections(&self, workspace: &str) -> StoreResult<Vec<PostTaskJob>> {
        let rows = sqlx::query(
            "SELECT job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
                    attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
                    last_error, created_at, started_at, completed_at
             FROM post_task_jobs WHERE workspace_id = ? AND pending_projection_json IS NOT NULL",
        )
        .bind(workspace)
        .fetch_all(&self.store.pool)
        .await?;
        rows.into_iter()
            .map(super::post_task_job_from_row)
            .collect()
    }

    pub async fn has_pending_projection(&self, job: &PostTaskJob) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM post_task_jobs WHERE job_id=? AND workspace_id=?
                AND pending_projection_json IS NOT NULL)",
        )
        .bind(job.job_id.to_string())
        .bind(&job.workspace_id)
        .fetch_one(&self.store.pool)
        .await?)
    }

    pub async fn pending_projection(&self, job: &PostTaskJob) -> StoreResult<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT pending_projection_json FROM post_task_jobs
             WHERE job_id=? AND workspace_id=? AND pending_projection_json IS NOT NULL",
        )
        .bind(job.job_id.to_string())
        .bind(&job.workspace_id)
        .fetch_optional(&self.store.pool)
        .await?)
    }

    /// 出错时保留待重建数据，但不能让已结束的 worker 永久阻止宿主退出。
    pub async fn finish_projection(
        &self,
        job: &PostTaskJob,
        error: Option<&str>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE post_task_jobs SET last_error=?1,
                pending_projection_json=CASE WHEN ?1 IS NOT NULL THEN pending_projection_json END
             WHERE job_id=?2 AND workspace_id=?3 AND status='succeeded'
                AND pending_projection_json IS NOT NULL",
        )
        .bind(error)
        .bind(job.job_id.to_string())
        .bind(&job.workspace_id)
        .execute(&self.store.pool)
        .await?;
        Ok(())
    }

    pub async fn get_for_task(&self, task_id: TaskId) -> StoreResult<Option<PostTaskJob>> {
        self.store.post_task_job(task_id).await
    }

    pub async fn by_id(&self, job_id: PostTaskJobId) -> StoreResult<Option<PostTaskJob>> {
        self.store.post_task_job_by_id(job_id).await
    }

    pub async fn list_for_task(&self, task_id: TaskId) -> StoreResult<Vec<PostTaskJob>> {
        self.store.list_post_task_jobs(task_id).await
    }

    pub async fn has_nonterminal_for_workspace(&self, workspace_id: &str) -> StoreResult<bool> {
        self.store
            .has_nonterminal_post_task_jobs(workspace_id)
            .await
    }

    pub async fn enqueue_with_event(
        &self,
        job: &PostTaskJob,
        event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        self.store
            .enqueue_post_task_job_with_event(job, event)
            .await
    }

    pub async fn unscheduled_terminal_events(
        &self,
        workspace_root: Option<&str>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .unscheduled_post_task_terminal_events(workspace_root)
            .await
    }

    pub async fn recover_expired(
        &self,
        workspace_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<u64> {
        self.store
            .recover_expired_post_task_jobs(workspace_id, now)
            .await
    }

    pub async fn claim(
        &self,
        worker_id: &str,
        workspace_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_for: chrono::Duration,
    ) -> StoreResult<Option<PostTaskJob>> {
        self.store
            .claim_post_task_job_for_workspace(worker_id, workspace_id, now, lease_for)
            .await
    }

    pub async fn start(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<bool> {
        self.store
            .start_post_task_job(job_id, worker_id, started_at)
            .await
    }

    pub async fn requeue(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        error: &str,
    ) -> StoreResult<bool> {
        self.store
            .requeue_post_task_job(job_id, worker_id, error)
            .await
    }

    pub async fn retry(&self, job_id: PostTaskJobId) -> StoreResult<bool> {
        self.store.retry_post_task_job(job_id).await
    }

    pub async fn finish(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        status: PostTaskJobStatus,
        result_refs: &[String],
        error: Option<&str>,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<bool> {
        self.store
            .finish_post_task_job(job_id, worker_id, status, result_refs, error, completed_at)
            .await
    }
}

#[derive(Debug, Clone)]
pub struct ThreadRepository {
    store: RuntimeStore,
}

impl ThreadRepository {
    pub async fn list(
        &self,
        workspace_root: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        self.store.list_threads(workspace_root, limit).await
    }

    pub async fn by_id(&self, thread_id: ThreadId) -> StoreResult<Option<ThreadRecord>> {
        self.store.thread_by_id(thread_id).await
    }

    pub async fn page(
        &self,
        workspace_root: Option<&str>,
        cursor: Option<&SessionCursor>,
        limit: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        self.store
            .list_threads_page(workspace_root, cursor, limit)
            .await
    }

    pub async fn window(
        &self,
        workspace_root: Option<&str>,
        anchor: &ThreadRecord,
        direction: SessionRangeDirection,
        count: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        self.store
            .thread_window(workspace_root, anchor, direction, count)
            .await
    }

    pub async fn by_session(&self, session_id: SessionId) -> StoreResult<Option<ThreadRecord>> {
        self.store.thread_by_session(session_id).await
    }

    pub async fn upsert(&self, thread: &ThreadRecord) -> StoreResult<()> {
        self.store.upsert_thread(thread).await
    }

    pub async fn upsert_with_event(
        &self,
        thread: &ThreadRecord,
        event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        self.store.upsert_thread_with_event(thread, event).await
    }

    /// 只创建新会话并原子保存首个事件；ID 冲突返回 None，不更新已有数据。
    pub async fn create_with_event(
        &self,
        thread: &ThreadRecord,
        event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        self.store.create_thread_with_event(thread, event).await
    }

    pub async fn delete(&self, thread_id: ThreadId) -> StoreResult<bool> {
        self.store.delete_thread(thread_id).await
    }

    pub async fn delete_with_event(
        &self,
        thread_id: ThreadId,
        event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        self.store.delete_thread_with_event(thread_id, event).await
    }

    pub async fn fork(
        &self,
        child: &ThreadRecord,
        parent_session_id: SessionId,
        through_sequence_no: u64,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .create_forked_thread(child, parent_session_id, through_sequence_no)
            .await
    }

    /// 复制完整对话边界，排除尚未消费的队列输入及关联命令。
    pub async fn fork_excluding(
        &self,
        child: &ThreadRecord,
        parent_session_id: SessionId,
        through_sequence_no: u64,
        excluded_events: &std::collections::HashSet<golutra_agent_core::EventId>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.store
            .create_forked_thread_excluding(
                child,
                parent_session_id,
                through_sequence_no,
                excluded_events,
            )
            .await
    }
}
