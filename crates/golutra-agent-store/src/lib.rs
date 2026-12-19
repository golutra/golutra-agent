use fs2::FileExt;
use golutra_agent_core::{
    ArtifactId, ArtifactRecord, BackgroundResult, BusyPolicyDecision, CommandId, ContextSnapshot,
    EventId, EvidenceRecord, PostTaskJob, PostTaskJobId, PostTaskJobKind, PostTaskJobStatus,
    SessionId, TaskId, ThreadId, Timestamp, ToolResultEnvelope, TurnId, VerificationPlan,
};
use golutra_agent_protocol::{
    ArtifactReadRequest, CommandAck, DebugEventWindow, DebugProjection, RuntimeEvent,
    RuntimeEventType, SessionCursor, SessionRangeDirection, StateProjection, StorageStats,
    UserProjection,
};
use sha2::{Digest, Sha256};
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

mod background;
mod subagents;
pub use subagents::{SubagentMessage, SubagentRecord};
mod compatibility;
mod migrations;
pub use background::BackgroundRepository;
pub use compatibility::{DataCompatibility, DataCompatibilityReport, inspect_data_compatibility};
mod projection;
mod repositories;

pub use repositories::{
    ArtifactRepository, DurableJobRepository, EventRepository, ProjectionRepository,
    RuntimeRepositories, ThreadRepository,
};

const DEBUG_PROJECTION_EVENT_LIMIT: u32 = 512;
const DEBUG_ARTIFACT_RETENTION_DAYS: i64 = 30;
const CHECKPOINT_ARTIFACT_RETENTION_DAYS: i64 = 30;
const EPHEMERAL_ARTIFACT_RETENTION_DAYS: i64 = 1;
const TEMPORARY_ARTIFACT_RETENTION_HOURS: u64 = 1;
pub const MAX_ARTIFACT_READ_BYTES: u64 = 1024 * 1024;
const MAX_TOOL_COMPLETION_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOOL_COMPLETION_BUNDLE_BYTES: u64 = 160 * 1024 * 1024;
const SQLITE_OPEN_RETRIES: usize = 120;
const SQLITE_OPEN_RETRY_DELAY: Duration = Duration::from_millis(50);
const ARTIFACT_STORE_IDENTITY_FILE: &str = ".store.identity";
const ARTIFACT_STORE_IDENTITY_FORMAT: &str = "golutra-agent-artifact-store-v1";
const MAX_ARTIFACT_STORE_IDENTITY_BYTES: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StoreTestPausePoint {
    BundleAfterBlobPublication,
    ArtifactAfterBlobPublication,
    EvidenceAfterLock,
    MaintenanceAfterProtectionSnapshot,
    MaintenanceAfterTombstone,
}

pub(crate) use projection::{
    apply_event_to_state, initial_projection, loop_decision_from_event, verification_from_event,
};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite operation failed: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("json serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stored id is invalid: {0}")]
    InvalidId(String),
    #[error("artifact IO failed: {0}")]
    ArtifactIo(String),
    #[error("artifact checksum mismatch for {0}")]
    ArtifactChecksum(String),
    #[error("sqlite migration failed: {0}")]
    Migration(String),
    #[error("invalid tool completion bundle: {0}")]
    InvalidToolCompletionBundle(String),
    #[error("invalid background task operation: {0}")]
    InvalidBackgroundOperation(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadRecord {
    pub thread_id: ThreadId,
    pub session_id: SessionId,
    pub parent_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_sequence_no: Option<u64>,
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebound_from_workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_path: Option<String>,
    pub title: String,
    pub preview: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub recency_at: Timestamp,
    pub archived: bool,
    #[serde(default)]
    pub removed: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum CommandClaim {
    Claimed { receipt_event: Option<RuntimeEvent> },
    Existing(CommandAck),
    Conflict { existing_command_id: String },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArtifactMaintenanceReport {
    pub artifact_blobs_removed: u64,
    pub protected_artifacts_skipped: u64,
    pub temporary_artifacts_removed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRange {
    pub artifact: ArtifactRecord,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventIntegrity {
    pub event_count: u64,
    pub first_sequence: Option<u64>,
    pub last_sequence: Option<u64>,
    pub event_chain_digest: String,
}

#[derive(Debug, Clone, Copy)]
struct PreparedArtifactBlob {
    artifact_id: ArtifactId,
    created_final_link: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeStore {
    pool: SqlitePool,
    artifact_root: PathBuf,
    database_identity: Arc<str>,
    _temporary_artifact_root: Option<Arc<tempfile::TempDir>>,
    _usage_lock: Option<Arc<std::fs::File>>,
}

impl RuntimeStore {
    pub async fn connect(database_url: &str) -> StoreResult<Self> {
        if is_in_memory_database_url(database_url) {
            return Self::in_memory().await;
        }
        let artifact_root = artifact_root_for_database_url(database_url)?;
        Self::connect_with_artifact_root(database_url, artifact_root).await
    }

    pub async fn connect_with_artifact_root(
        database_url: &str,
        artifact_root: impl Into<PathBuf>,
    ) -> StoreResult<Self> {
        Self::connect_with_artifact_root_and_journal(
            database_url,
            artifact_root,
            SqliteJournalMode::Wal,
        )
        .await
    }

    /// Open a single-writer store whose database must remain self-contained and movable.
    /// Rollback journaling avoids relying on shared-memory WAL files in mounted run bundles.
    pub async fn connect_single_writer_with_artifact_root(
        database_url: &str,
        artifact_root: impl Into<PathBuf>,
    ) -> StoreResult<Self> {
        Self::connect_with_artifact_root_and_journal(
            database_url,
            artifact_root,
            SqliteJournalMode::Delete,
        )
        .await
    }

    async fn connect_with_artifact_root_and_journal(
        database_url: &str,
        artifact_root: impl Into<PathBuf>,
        journal_mode: SqliteJournalMode,
    ) -> StoreResult<Self> {
        let options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .journal_mode(journal_mode)
            .busy_timeout(Duration::from_secs(5));
        let usage_lock = compatibility::open_usage_lock(options.get_filename())?;
        let pool = connect_sqlite_pool_with_retry(options).await?;
        let usage_lock = compatibility::prepare_shared_store(&pool, usage_lock).await?;
        let database_identity = initialize_database_identity(&pool).await?;
        let store = Self {
            pool,
            artifact_root: artifact_root.into(),
            database_identity: database_identity.into(),
            _temporary_artifact_root: None,
            _usage_lock: Some(usage_lock),
        };
        store.bind_artifact_root_to_database().await?;
        Ok(store)
    }

    pub async fn in_memory() -> StoreResult<Self> {
        let temporary = Arc::new(
            tempfile::tempdir().map_err(|error| StoreError::ArtifactIo(error.to_string()))?,
        );
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        migrations::run(&pool)
            .await
            .map_err(StoreError::Migration)?;
        let database_identity = initialize_database_identity(&pool).await?;
        let store = Self {
            pool,
            artifact_root: temporary.path().join("artifacts"),
            database_identity: database_identity.into(),
            _temporary_artifact_root: Some(temporary),
            _usage_lock: None,
        };
        store.bind_artifact_root_to_database().await?;
        Ok(store)
    }

    pub async fn initialize(&self) -> StoreResult<()> {
        compatibility::require_supported(&self.pool).await?;
        let database_identity = initialize_database_identity(&self.pool).await?;
        if database_identity != self.database_identity.as_ref() {
            return Err(StoreError::ArtifactIo(
                "runtime database identity changed while the store was open".to_owned(),
            ));
        }
        self.bind_artifact_root_to_database().await
    }

    /// 已打开 store 的只读兼容诊断；正常运行期间 usage lease 阻止合作实例迁移。
    pub async fn data_compatibility(&self) -> StoreResult<DataCompatibilityReport> {
        inspect_data_compatibility(&self.pool).await
    }

    pub async fn command_ack(&self, idempotency_key: &str) -> StoreResult<Option<CommandAck>> {
        let row = sqlx::query("SELECT ack_json FROM command_acks WHERE idempotency_key = ?")
            .bind(idempotency_key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|row| {
            let ack_json: String = row.try_get("ack_json")?;
            Ok(serde_json::from_str(&ack_json)?)
        })
        .transpose()
    }

    pub async fn claim_command(
        &self,
        idempotency_key: &str,
        command_id: CommandId,
        provisional_ack: &CommandAck,
        mut receipt_event: RuntimeEvent,
    ) -> StoreResult<CommandClaim> {
        let mut transaction = self.pool.begin().await?;
        let timestamp = chrono::Utc::now().to_rfc3339();
        let insert = sqlx::query(
            r#"
            INSERT OR IGNORE INTO command_acks (
                idempotency_key, command_id, ack_json, status, created_at, updated_at
            )
            VALUES (?, ?, ?, 'processing', ?, ?)
            "#,
        )
        .bind(idempotency_key)
        .bind(command_id.to_string())
        .bind(serde_json::to_string(provisional_ack)?)
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await?;
        if insert.rows_affected() == 0 {
            let row = sqlx::query(
                "SELECT command_id, ack_json, status FROM command_acks WHERE idempotency_key = ?",
            )
            .bind(idempotency_key)
            .fetch_one(&mut *transaction)
            .await?;
            let existing_command_id: String = row.try_get("command_id")?;
            if existing_command_id != command_id.to_string() {
                transaction.commit().await?;
                return Ok(CommandClaim::Conflict {
                    existing_command_id,
                });
            }
            let ack_json: String = row.try_get("ack_json")?;
            let ack = serde_json::from_str(&ack_json)?;
            let status: String = row.try_get("status")?;
            transaction.commit().await?;
            return if status == "processing" {
                Ok(CommandClaim::Claimed {
                    receipt_event: None,
                })
            } else {
                Ok(CommandClaim::Existing(ack))
            };
        }

        receipt_event.sequence_no = next_sequence_in_transaction(&mut transaction).await?;
        append_event_in_transaction(&mut transaction, &receipt_event).await?;
        transaction.commit().await?;
        Ok(CommandClaim::Claimed {
            receipt_event: Some(receipt_event),
        })
    }

    pub async fn complete_command(
        &self,
        idempotency_key: &str,
        command_id: CommandId,
        ack: &CommandAck,
        mut completion_event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        let mut transaction = self.pool.begin().await?;
        let update = sqlx::query(
            r#"
            UPDATE command_acks
            SET ack_json = ?, status = ?, updated_at = ?
            WHERE idempotency_key = ? AND command_id = ?
            "#,
        )
        .bind(serde_json::to_string(ack)?)
        .bind(if ack.accepted {
            "completed"
        } else {
            "rejected"
        })
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(idempotency_key)
        .bind(command_id.to_string())
        .execute(&mut *transaction)
        .await?;
        if update.rows_affected() == 0 {
            let existing =
                sqlx::query("SELECT command_id FROM command_acks WHERE idempotency_key = ?")
                    .bind(idempotency_key)
                    .fetch_optional(&mut *transaction)
                    .await?;
            let detail = match existing {
                None => format!("command journal entry not found for `{idempotency_key}`"),
                Some(row) => {
                    let existing_command_id: String = row.try_get("command_id")?;
                    format!(
                        "idempotency key belongs to command {existing_command_id}, not {command_id}"
                    )
                }
            };
            return Err(StoreError::InvalidId(detail));
        }
        completion_event.sequence_no = next_sequence_in_transaction(&mut transaction).await?;
        append_event_in_transaction(&mut transaction, &completion_event).await?;
        transaction.commit().await?;
        Ok(completion_event)
    }

    pub async fn append_event(&self, event: &RuntimeEvent) -> StoreResult<()> {
        let mut transaction = self.pool.begin().await?;
        append_event_in_transaction(&mut transaction, event).await?;
        sqlx::query(
            "UPDATE runtime_sequence
             SET last_sequence_no = MAX(last_sequence_no, ?)
             WHERE singleton = 1",
        )
        .bind(i64::try_from(event.sequence_no).unwrap_or(i64::MAX))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn append_event_assigning_sequence(
        &self,
        event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        let mut transaction = self.pool.begin().await?;
        let event = append_event_assigning_sequence_in_transaction(&mut transaction, event).await?;
        transaction.commit().await?;
        Ok(event)
    }

    /// Retrieve a durable event by identity before retrying an idempotent producer callback.
    pub async fn event_by_id(&self, event_id: EventId) -> StoreResult<Option<RuntimeEvent>> {
        let json: Option<String> =
            sqlx::query_scalar("SELECT event_json FROM runtime_events WHERE event_id=?")
                .bind(event_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        json.map(|json| Ok(serde_json::from_str(&json)?))
            .transpose()
    }

    /// Atomically commits one tool completion and all facts that it references.
    ///
    /// Immutable blobs are verified and linked before the SQLite transaction.
    /// Artifact metadata, evidence, the assigned event sequence, and projections
    /// then commit together. A failed transaction removes only links created by
    /// this call, and only after confirming that no metadata owns the link.
    pub async fn append_tool_completed_bundle(
        &self,
        event: RuntimeEvent,
        artifacts: &[(ArtifactRecord, Vec<u8>)],
        evidence: &[EvidenceRecord],
    ) -> StoreResult<RuntimeEvent> {
        let store = self.clone();
        let artifacts = artifacts.to_vec();
        let evidence = evidence.to_vec();
        await_store_operation(tokio::spawn(async move {
            store
                .append_tool_completed_bundle_inner(event, &artifacts, &evidence, None)
                .await
        }))
        .await
    }

    /// Commit the terminal audit and its inbox observation at one durable boundary.
    /// A crash cannot leave a known completed operation looking abandoned on recovery.
    pub async fn append_background_completed_bundle(
        &self,
        event: RuntimeEvent,
        artifacts: &[(ArtifactRecord, Vec<u8>)],
        evidence: &[EvidenceRecord],
        result: &BackgroundResult,
    ) -> StoreResult<RuntimeEvent> {
        let store = self.clone();
        let artifacts = artifacts.to_vec();
        let evidence = evidence.to_vec();
        let result = result.clone();
        await_store_operation(tokio::spawn(async move {
            store
                .append_tool_completed_bundle_inner(event, &artifacts, &evidence, Some(&result))
                .await
        }))
        .await
    }

    async fn append_tool_completed_bundle_inner(
        &self,
        event: RuntimeEvent,
        artifacts: &[(ArtifactRecord, Vec<u8>)],
        evidence: &[EvidenceRecord],
        background_result: Option<&BackgroundResult>,
    ) -> StoreResult<RuntimeEvent> {
        validate_tool_completion_bundle(&event, artifacts, evidence)?;
        if let Some(result) = background_result {
            background::validate_completion_bundle(&event, result)?;
        }
        let _artifact_lock = self.acquire_artifact_store_lock().await?;

        let mut prepared = Vec::with_capacity(artifacts.len());
        let mut content_paths = HashMap::<(String, u64), PathBuf>::new();
        for (artifact, bytes) in artifacts {
            let content_key = (artifact.checksum.clone(), artifact.size_bytes);
            let preferred_source = content_paths.get(&content_key).map(PathBuf::as_path);
            match self
                .prepare_artifact_blob(artifact, bytes, preferred_source)
                .await
            {
                Ok(blob) => {
                    content_paths
                        .entry(content_key)
                        .or_insert_with(|| self.artifact_blob_path(artifact.artifact_id));
                    prepared.push(blob);
                }
                Err(error) => {
                    return Err(self
                        .compensate_prepared_blobs_after_error(&prepared, error)
                        .await);
                }
            }
        }
        pause_store_operation_for_test(
            &self.database_identity,
            StoreTestPausePoint::BundleAfterBlobPublication,
        )
        .await;

        let transaction_result = async {
            let mut transaction = self.pool.begin().await?;
            let operation = async {
                if let Some(result) = background_result {
                    background::lock_batch(&mut transaction, result.batch_id).await?;
                }
                for (artifact, _) in artifacts {
                    insert_artifact_metadata_in_transaction(&mut transaction, artifact).await?;
                }
                for record in evidence {
                    insert_evidence_in_transaction(&mut transaction, record).await?;
                }
                validate_bundle_references_in_transaction(&mut transaction, &event, evidence)
                    .await?;
                if let Some(result) = background_result {
                    background::validate_completion_references(&mut transaction, result).await?;
                    if !background::finish_in_transaction(&mut transaction, result).await? {
                        return Err(StoreError::InvalidBackgroundOperation(
                            "background completion already has a durable result".to_owned(),
                        ));
                    }
                }
                append_event_assigning_sequence_in_transaction(&mut transaction, event).await
            }
            .await;

            match operation {
                Ok(event) => {
                    transaction.commit().await?;
                    Ok(event)
                }
                Err(error) => {
                    transaction.rollback().await?;
                    Err(error)
                }
            }
        }
        .await;

        match transaction_result {
            Ok(event) => Ok(event),
            Err(error) => Err(self
                .compensate_prepared_blobs_after_error(&prepared, error)
                .await),
        }
    }

    pub async fn list_session_states(&self) -> StoreResult<Vec<StateProjection>> {
        let rows = sqlx::query(
            "SELECT projection_json FROM state_projections ORDER BY last_sequence_no ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let projection_json: String = row.try_get("projection_json")?;
                Ok(serde_json::from_str(&projection_json)?)
            })
            .collect()
    }

    /// 一次读取指定 workspace 中仍可恢复的 session 投影，避免 runtime
    /// 启动时先枚举 thread、再逐个查询 projection 的 N+1 往返。
    pub async fn list_workspace_session_states(
        &self,
        workspace_root: &str,
    ) -> StoreResult<Vec<StateProjection>> {
        let rows = sqlx::query(
            r#"
            SELECT projection.projection_json
            FROM state_projections AS projection
            INNER JOIN threads AS thread
                ON thread.session_id = projection.session_id
            WHERE thread.workspace_root = ?
              AND thread.removed = 0
            ORDER BY projection.last_sequence_no ASC
            "#,
        )
        .bind(workspace_root)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let projection_json: String = row.try_get("projection_json")?;
                Ok(serde_json::from_str(&projection_json)?)
            })
            .collect()
    }

    pub async fn max_sequence_no(&self) -> StoreResult<u64> {
        let row = sqlx::query(
            "SELECT COALESCE(MAX(sequence_no), 0) AS max_sequence_no FROM runtime_events",
        )
        .fetch_one(&self.pool)
        .await?;
        let max_sequence_no: i64 = row.try_get("max_sequence_no")?;
        Ok(u64::try_from(max_sequence_no).unwrap_or_default())
    }

    pub async fn load_events(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        let rows = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ?
              AND (? IS NULL OR task_id = ?)
              AND sequence_no > ?
            ORDER BY sequence_no ASC
            "#,
        )
        .bind(session_id.to_string())
        .bind(task_id.map(|id| id.to_string()))
        .bind(task_id.map(|id| id.to_string()))
        .bind(i64::try_from(after_sequence_no.unwrap_or_default()).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&event_json)?)
            })
            .collect()
    }

    /// 返回会改变模型上下文的最新事件。
    ///
    /// 命令完成、遥测和治理事件可能晚于模型事实写入，但不应成为上下文
    /// 树的叶节点。该查询与模型历史部分索引保持一致，只读取上下文事件。
    pub async fn load_latest_model_history_event(
        &self,
        session_id: SessionId,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let row = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ?
              AND event_type IN (
                  'TaskCreated', 'TurnQueued', 'TurnUpdated', 'TurnCancelled',
                  'AssistantMessage', 'ToolCompleted', 'TaskCompleted',
                  'TaskAborted', 'TaskInterrupted', 'TaskUncertain',
                  'CandidateReady', 'VerificationReady', 'CompactionCompleted'
              )
              AND (
                  event_type != 'CompactionCompleted'
                  OR json_extract(payload_json, '$.content') IS NOT NULL
              )
            ORDER BY sequence_no DESC
            LIMIT 1
            "#,
        )
        .bind(session_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| {
            let event_json: String = row.try_get("event_json")?;
            Ok(serde_json::from_str(&event_json)?)
        })
        .transpose()
    }

    pub async fn session_for_task(&self, task_id: TaskId) -> StoreResult<Option<SessionId>> {
        let row = sqlx::query(
            "SELECT session_id FROM runtime_events
             WHERE task_id = ? ORDER BY sequence_no ASC LIMIT 1",
        )
        .bind(task_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let value: String = row.try_get("session_id")?;
            value
                .parse()
                .map_err(|error: uuid::Error| StoreError::InvalidId(error.to_string()))
        })
        .transpose()
    }

    pub async fn event_integrity(
        &self,
        session_id: SessionId,
        task_id: TaskId,
    ) -> StoreResult<EventIntegrity> {
        self.event_integrity_before(session_id, task_id, None).await
    }

    pub async fn event_integrity_before(
        &self,
        session_id: SessionId,
        task_id: TaskId,
        before_sequence_no: Option<u64>,
    ) -> StoreResult<EventIntegrity> {
        let rows = sqlx::query(
            "SELECT sequence_no, event_json FROM runtime_events
             WHERE session_id = ? AND task_id = ?
               AND (? IS NULL OR sequence_no < ?)
             ORDER BY sequence_no ASC",
        )
        .bind(session_id.to_string())
        .bind(task_id.to_string())
        .bind(before_sequence_no.and_then(|value| i64::try_from(value).ok()))
        .bind(before_sequence_no.and_then(|value| i64::try_from(value).ok()))
        .fetch_all(&self.pool)
        .await?;
        let mut digest = Sha256::new();
        let first_sequence = rows.first().map(|row| row.try_get::<i64, _>("sequence_no"));
        let last_sequence = rows.last().map(|row| row.try_get::<i64, _>("sequence_no"));
        for row in &rows {
            let sequence_no: i64 = row.try_get("sequence_no")?;
            let event_json: String = row.try_get("event_json")?;
            digest.update(sequence_no.to_be_bytes());
            digest.update(event_json.as_bytes());
        }
        Ok(EventIntegrity {
            event_count: u64::try_from(rows.len()).unwrap_or(u64::MAX),
            first_sequence: first_sequence
                .transpose()?
                .and_then(|value| u64::try_from(value).ok()),
            last_sequence: last_sequence
                .transpose()?
                .and_then(|value| u64::try_from(value).ok()),
            event_chain_digest: format!("sha256:{:x}", digest.finalize()),
        })
    }

    pub async fn load_events_page(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ?
              AND (? IS NULL OR task_id = ?)
              AND sequence_no > ?
            ORDER BY sequence_no ASC
            LIMIT ?
            "#,
        )
        .bind(session_id.to_string())
        .bind(task_id.map(|id| id.to_string()))
        .bind(task_id.map(|id| id.to_string()))
        .bind(i64::try_from(after_sequence_no.unwrap_or_default()).unwrap_or(i64::MAX))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&event_json)?)
            })
            .collect()
    }

    /// 读取以 `leaf_event_id` 结尾的活动上下文窗口。
    ///
    /// canonical event JSON 保存 parent 引用，递归查询可在一次 SQLite 往返中
    /// 同时取得最近尾部与路径内最近的 compaction，且不读取兄弟分支。递归在
    /// compaction 处停止；parent sequence 必须严格递减以阻断损坏数据中的环，
    /// 深度上限继续约束超长路径的内存占用。
    pub async fn load_active_context_window(
        &self,
        session_id: SessionId,
        leaf_event_id: EventId,
        recent_limit: u32,
        max_depth: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        if max_depth == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            WITH RECURSIVE event_path AS (
                SELECT event_id, event_json, event_type, sequence_no,
                       json_extract(event_json, '$.parent_event_id') AS parent_event_id,
                       0 AS depth
                FROM runtime_events
                WHERE session_id = ? AND event_id = ?

                UNION ALL

                SELECT parent.event_id, parent.event_json, parent.event_type, parent.sequence_no,
                       json_extract(parent.event_json, '$.parent_event_id') AS parent_event_id,
                       event_path.depth + 1 AS depth
                FROM runtime_events AS parent
                JOIN event_path
                  ON parent.session_id = ?
                 AND parent.event_id = event_path.parent_event_id
                WHERE event_path.depth + 1 < ?
                  AND NOT (
                      event_path.event_type = 'CompactionCompleted'
                      AND json_extract(event_path.event_json, '$.payload.content') IS NOT NULL
                  )
                  AND parent.sequence_no < event_path.sequence_no
            )
            SELECT event_json
            FROM event_path
            WHERE depth < ?
               OR (
                   event_type = 'CompactionCompleted'
                   AND json_extract(event_json, '$.payload.content') IS NOT NULL
               )
            ORDER BY sequence_no ASC
            "#,
        )
        .bind(session_id.to_string())
        .bind(leaf_event_id.to_string())
        .bind(session_id.to_string())
        .bind(i64::from(max_depth))
        .bind(i64::from(recent_limit))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&event_json)?)
            })
            .collect()
    }

    pub async fn load_events_before(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        before_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ?
              AND (? IS NULL OR task_id = ?)
              AND sequence_no < ?
            ORDER BY sequence_no DESC
            LIMIT ?
            "#,
        )
        .bind(session_id.to_string())
        .bind(task_id.map(|id| id.to_string()))
        .bind(task_id.map(|id| id.to_string()))
        .bind(
            before_sequence_no
                .and_then(|value| i64::try_from(value).ok())
                .unwrap_or(i64::MAX),
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;

        let mut events = rows
            .into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&event_json)?)
            })
            .collect::<StoreResult<Vec<RuntimeEvent>>>()?;
        events.reverse();
        Ok(events)
    }

    pub async fn load_event_by_sequence(
        &self,
        session_id: SessionId,
        sequence_no: u64,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let row = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ? AND sequence_no = ?
            LIMIT 1
            "#,
        )
        .bind(session_id.to_string())
        .bind(i64::try_from(sequence_no).unwrap_or(i64::MAX))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let event_json: String = row.try_get("event_json")?;
            Ok(serde_json::from_str(&event_json)?)
        })
        .transpose()
    }

    pub async fn load_recent_events(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
        after_sequence_no: Option<u64>,
        limit: u32,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ?
              AND (? IS NULL OR task_id = ?)
              AND sequence_no > ?
            ORDER BY sequence_no DESC
            LIMIT ?
            "#,
        )
        .bind(session_id.to_string())
        .bind(task_id.map(|id| id.to_string()))
        .bind(task_id.map(|id| id.to_string()))
        .bind(i64::try_from(after_sequence_no.unwrap_or_default()).unwrap_or(i64::MAX))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;

        let mut events = rows
            .into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&event_json)?)
            })
            .collect::<StoreResult<Vec<RuntimeEvent>>>()?;
        events.reverse();
        Ok(events)
    }

    /// 返回请求快照之后的已确认事实；缺少边界时由调用方重建普通历史。
    pub async fn load_context_tail(
        &self,
        session_id: SessionId,
        request_id: golutra_agent_core::ProviderRequestId,
    ) -> StoreResult<Option<Vec<RuntimeEvent>>> {
        let anchor: Option<i64> = sqlx::query_scalar(
            "SELECT sequence_no FROM runtime_events WHERE session_id = ? AND event_type = 'ContextSnapshotCreated' AND json_extract(payload_json, '$.snapshot.provider_request_id') = ? ORDER BY sequence_no DESC LIMIT 1",
        )
        .bind(session_id.to_string())
        .bind(request_id.to_string())
        .fetch_optional(&self.pool).await?;
        let Some(anchor) = anchor else {
            return Ok(None);
        };
        let rows = sqlx::query(
            "SELECT event_json FROM runtime_events WHERE session_id = ? AND sequence_no > ? AND event_type IN ('AssistantMessage', 'ProviderCompleted', 'ToolCompleted', 'TaskCreated', 'TurnQueued', 'TurnUpdated', 'TurnCancelled', 'TaskCompleted', 'TaskAborted', 'TaskInterrupted', 'TaskUncertain', 'CompactionCompleted', 'SubagentUpdated', 'CandidateReady', 'VerificationReady') ORDER BY sequence_no LIMIT 4097",
        )
        .bind(session_id.to_string()).bind(anchor).fetch_all(&self.pool).await?;
        if rows.len() > 4096 {
            return Ok(None);
        }
        rows.into_iter()
            .map(|row| {
                let json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str(&json)?)
            })
            .collect::<StoreResult<Vec<_>>>()
            .map(Some)
    }

    pub fn reduce_state(session_id: SessionId, events: &[RuntimeEvent]) -> StateProjection {
        let mut projection = initial_projection(session_id);

        for event in events {
            apply_event_to_state(&mut projection, event);
        }

        projection
    }

    /// 订阅前只需事务内同步更新的投影序号。投影缺失时沿用完整查询的归约语义。
    pub async fn session_cursor(&self, session_id: SessionId) -> StoreResult<u64> {
        let cursor = sqlx::query_scalar(
            "SELECT last_sequence_no FROM state_projections WHERE session_id = ?",
        )
        .bind(session_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match cursor {
            Some(sequence) => Ok(sequence),
            None => Ok(self.query_state(session_id, None).await?.last_sequence_no),
        }
    }

    pub async fn query_state(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<StateProjection> {
        if task_id.is_none()
            && let Some(row) =
                sqlx::query("SELECT projection_json FROM state_projections WHERE session_id = ?")
                    .bind(session_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
        {
            let projection_json: String = row.try_get("projection_json")?;
            return Ok(serde_json::from_str(&projection_json)?);
        }
        let events = self.load_events(session_id, task_id, None).await?;
        Ok(Self::reduce_state(session_id, &events))
    }

    pub async fn user_projection(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<UserProjection> {
        let state = self.query_state(session_id, task_id).await?;
        Ok(UserProjection {
            session_id: state.session_id,
            task_id: state.active_task_id,
            status: state.task_status,
            visible_steps: state.visible_steps,
            pending_approval: state.pending_approval,
            final_message: state.final_message,
            residual_risks: state
                .last_verification
                .map(|record| record.residual_risks)
                .unwrap_or_default(),
        })
    }

    pub async fn debug_projection(
        &self,
        session_id: SessionId,
        task_id: Option<TaskId>,
    ) -> StoreResult<DebugProjection> {
        let mut events = self
            .load_events_before(
                session_id,
                task_id,
                None,
                DEBUG_PROJECTION_EVENT_LIMIT.saturating_add(1),
            )
            .await?;
        let has_more_before = events.len() > DEBUG_PROJECTION_EVENT_LIMIT as usize;
        if has_more_before {
            events.remove(0);
        }
        let tool_results = events
            .iter()
            .filter(|event| event.event_type == RuntimeEventType::ToolCompleted)
            .filter_map(|event| {
                event
                    .payload
                    .get("envelope")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<ToolResultEnvelope>(value).ok())
            })
            .collect::<Vec<_>>();
        let mut referenced_artifacts = tool_results
            .iter()
            .filter_map(|result| result.raw_artifact_ref)
            .chain(events.iter().filter_map(|event| event.payload_ref))
            .collect::<HashSet<_>>();
        for event in &events {
            collect_structured_artifact_refs(&event.payload, None, &mut referenced_artifacts);
        }
        let mut artifacts = Vec::with_capacity(referenced_artifacts.len());
        for artifact_id in &referenced_artifacts {
            if let Some(artifact) = self.load_artifact(*artifact_id).await? {
                artifacts.push(artifact);
            }
        }
        let artifact_ids = artifacts
            .iter()
            .map(|artifact| artifact.artifact_id)
            .collect::<HashSet<_>>();
        let evidence = self.load_evidence_records(&artifact_ids).await?;
        let verification = events
            .iter()
            .rev()
            .find(|event| event.event_type == RuntimeEventType::VerificationCompleted)
            .and_then(verification_from_event);
        let loop_decisions = events
            .iter()
            .filter(|event| event.event_type == RuntimeEventType::LoopDecided)
            .filter_map(loop_decision_from_event)
            .collect::<Vec<_>>();
        let busy_policy_decisions = events
            .iter()
            .filter(|event| event.event_type == RuntimeEventType::BusyPolicyDecided)
            .filter_map(|event| {
                event
                    .payload
                    .get("decision")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<BusyPolicyDecision>(value).ok())
            })
            .collect();
        let post_task_jobs = match task_id {
            Some(task_id) => self.list_post_task_jobs(task_id).await?,
            None => Vec::new(),
        };
        let mut missing_sections = Vec::new();
        if task_id.is_some() && verification.is_none() {
            missing_sections.push("verification_record".to_owned());
        }
        if task_id.is_some() && post_task_jobs.is_empty() {
            missing_sections.push("post_task_job".to_owned());
        }
        if post_task_jobs.iter().any(|job| {
            !matches!(
                job.status,
                PostTaskJobStatus::Succeeded
                    | PostTaskJobStatus::Failed
                    | PostTaskJobStatus::Cancelled
            )
        }) {
            missing_sections.push("post_task_job_terminal".to_owned());
        }
        if has_more_before {
            missing_sections.push("event_window".to_owned());
        }
        let trace_complete = missing_sections.is_empty();
        Ok(DebugProjection {
            session_id,
            task_id,
            event_window: DebugEventWindow {
                start_cursor: events.first().map(|event| event.sequence_no),
                end_cursor: events.last().map(|event| event.sequence_no),
                has_more_before,
                limit: DEBUG_PROJECTION_EVENT_LIMIT,
            },
            events,
            busy_policy_decisions,
            tool_results,
            artifacts,
            evidence,
            verification,
            loop_decisions,
            post_task_jobs,
            failure_diagnosis: None,
            failure_episodes: Vec::new(),
            diagnostic_slice: None,
            replay_execution: None,
            external_evaluations: Vec::new(),
            causal_comparisons: Vec::new(),
            trace_complete,
            missing_sections,
            retention_losses: Vec::new(),
        })
    }

    pub async fn store_artifact(&self, artifact: &ArtifactRecord, bytes: &[u8]) -> StoreResult<()> {
        let store = self.clone();
        let artifact = artifact.clone();
        let bytes = bytes.to_vec();
        await_store_operation(tokio::spawn(async move {
            store.store_artifact_inner(&artifact, &bytes).await
        }))
        .await
    }

    async fn store_artifact_inner(
        &self,
        artifact: &ArtifactRecord,
        bytes: &[u8],
    ) -> StoreResult<()> {
        verify_artifact_checksum(artifact, bytes)?;
        let _artifact_lock = self.acquire_artifact_store_lock().await?;
        let prepared = self.prepare_artifact_blob(artifact, bytes, None).await?;
        pause_store_operation_for_test(
            &self.database_identity,
            StoreTestPausePoint::ArtifactAfterBlobPublication,
        )
        .await;
        let transaction_result = async {
            let mut transaction = self.pool.begin().await?;
            let operation =
                insert_artifact_metadata_in_transaction(&mut transaction, artifact).await;
            match operation {
                Ok(()) => transaction.commit().await.map_err(StoreError::from),
                Err(error) => {
                    transaction.rollback().await?;
                    Err(error)
                }
            }
        }
        .await;
        match transaction_result {
            Ok(()) => Ok(()),
            Err(error) => Err(self
                .compensate_prepared_blobs_after_error(&[prepared], error)
                .await),
        }
    }

    async fn prepare_artifact_blob(
        &self,
        artifact: &ArtifactRecord,
        bytes: &[u8],
        preferred_source: Option<&Path>,
    ) -> StoreResult<PreparedArtifactBlob> {
        verify_artifact_checksum(artifact, bytes)?;
        tokio::fs::create_dir_all(&self.artifact_root)
            .await
            .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
        set_owner_only_dir(&self.artifact_root).await?;
        let final_path = self.artifact_blob_path(artifact.artifact_id);
        let duplicate_path = match preferred_source {
            Some(path) => Some(path.to_path_buf()),
            None => {
                self.duplicate_artifact_blob_path(&artifact.checksum, artifact.size_bytes)
                    .await?
            }
        };
        let linked = if let Some(existing_path) = duplicate_path {
            if !artifact_blob_matches(&existing_path, bytes).await? {
                return Err(StoreError::ArtifactIo(format!(
                    "artifact checksum collision for {}",
                    artifact.checksum
                )));
            }
            match tokio::fs::hard_link(&existing_path, &final_path).await {
                Ok(()) => true,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
                Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
            }
        } else {
            let temporary_path = final_path.with_extension(format!("tmp-{}", uuid::Uuid::now_v7()));
            let write_result = async {
                let mut temporary = tokio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&temporary_path)
                    .await
                    .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                temporary
                    .write_all(bytes)
                    .await
                    .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                set_owner_only_file(&temporary_path).await?;
                temporary
                    .sync_all()
                    .await
                    .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                drop(temporary);
                match tokio::fs::hard_link(&temporary_path, &final_path).await {
                    Ok(()) => Ok(true),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
                    Err(error) => Err(StoreError::ArtifactIo(error.to_string())),
                }
            }
            .await;
            let cleanup_result =
                cleanup_temporary_artifact(&temporary_path, artifact.artifact_id).await;
            match (write_result, cleanup_result) {
                (Ok(linked), Ok(())) => linked,
                (Ok(linked), Err(error)) => {
                    if linked {
                        return Err(self
                            .compensate_prepared_blobs_after_error(
                                &[PreparedArtifactBlob {
                                    artifact_id: artifact.artifact_id,
                                    created_final_link: true,
                                }],
                                error,
                            )
                            .await);
                    }
                    return Err(error);
                }
                (Err(error), _) => return Err(error),
            }
        };
        if let Err(error) = sync_artifact_directory(&self.artifact_root).await {
            if linked {
                return Err(self
                    .compensate_prepared_blobs_after_error(
                        &[PreparedArtifactBlob {
                            artifact_id: artifact.artifact_id,
                            created_final_link: true,
                        }],
                        error,
                    )
                    .await);
            }
            return Err(error);
        }
        match artifact_blob_matches(&final_path, bytes).await {
            Ok(true) => {}
            Ok(false) => {
                if linked {
                    return Err(self
                        .compensate_prepared_blobs_after_error(
                            &[PreparedArtifactBlob {
                                artifact_id: artifact.artifact_id,
                                created_final_link: true,
                            }],
                            StoreError::ArtifactIo(format!(
                                "artifact {} already has different blob content",
                                artifact.artifact_id
                            )),
                        )
                        .await);
                }
                return Err(StoreError::ArtifactIo(format!(
                    "artifact {} already has different blob content",
                    artifact.artifact_id
                )));
            }
            Err(error) => {
                if linked {
                    return Err(self
                        .compensate_prepared_blobs_after_error(
                            &[PreparedArtifactBlob {
                                artifact_id: artifact.artifact_id,
                                created_final_link: true,
                            }],
                            error,
                        )
                        .await);
                }
                return Err(error);
            }
        }
        Ok(PreparedArtifactBlob {
            artifact_id: artifact.artifact_id,
            created_final_link: linked,
        })
    }

    async fn duplicate_artifact_blob_path(
        &self,
        checksum: &str,
        size_bytes: u64,
    ) -> StoreResult<Option<PathBuf>> {
        let duplicate_artifact_id: Option<String> = sqlx::query_scalar(
            "SELECT artifact_id FROM artifact_records
             WHERE checksum = ? AND size_bytes = ? AND blob_deleted_at IS NULL
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(checksum)
        .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
        .fetch_optional(&self.pool)
        .await?;
        duplicate_artifact_id
            .map(|existing_id| {
                existing_id
                    .parse::<ArtifactId>()
                    .map(|id| self.artifact_blob_path(id))
                    .map_err(|error| {
                        StoreError::ArtifactIo(format!("stored artifact id is invalid: {error}"))
                    })
            })
            .transpose()
    }

    async fn compensate_prepared_blobs_after_error(
        &self,
        prepared: &[PreparedArtifactBlob],
        primary_error: StoreError,
    ) -> StoreError {
        match self.compensate_prepared_blobs(prepared).await {
            Ok(()) => primary_error,
            Err(cleanup_error) => StoreError::ArtifactIo(format!(
                "{primary_error}; artifact rollback failed: {cleanup_error}"
            )),
        }
    }

    async fn compensate_prepared_blobs(
        &self,
        prepared: &[PreparedArtifactBlob],
    ) -> StoreResult<()> {
        let mut removed = false;
        for blob in prepared.iter().filter(|blob| blob.created_final_link) {
            let live_metadata_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM artifact_records
                 WHERE artifact_id = ? AND blob_deleted_at IS NULL)",
            )
            .bind(blob.artifact_id.to_string())
            .fetch_one(&self.pool)
            .await?;
            if !live_metadata_exists {
                remove_file_if_present(&self.artifact_blob_path(blob.artifact_id)).await?;
                removed = true;
            }
        }
        if removed {
            sync_artifact_directory(&self.artifact_root).await?;
        }
        Ok(())
    }

    pub async fn load_artifact(
        &self,
        artifact_id: ArtifactId,
    ) -> StoreResult<Option<ArtifactRecord>> {
        let row = sqlx::query(
            r#"
            SELECT artifact_json
            FROM artifact_records
            WHERE artifact_id = ?
            "#,
        )
        .bind(artifact_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| {
            let artifact_json: String = row.try_get("artifact_json")?;
            Ok(serde_json::from_str(&artifact_json)?)
        })
        .transpose()
    }

    pub async fn find_artifact_by_content(
        &self,
        session_id: SessionId,
        artifact_type: &str,
        checksum: &str,
        size_bytes: u64,
    ) -> StoreResult<Option<ArtifactRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT artifact_json
            FROM artifact_records
            WHERE session_id = ? AND checksum = ? AND size_bytes = ?
              AND blob_deleted_at IS NULL
            ORDER BY created_at ASC
            "#,
        )
        .bind(session_id.to_string())
        .bind(checksum)
        .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let artifact_json: String = row.try_get("artifact_json")?;
            let artifact: ArtifactRecord = serde_json::from_str(&artifact_json)?;
            if artifact.artifact_type == artifact_type {
                return Ok(Some(artifact));
            }
        }
        Ok(None)
    }

    pub async fn load_artifact_bytes(
        &self,
        artifact_id: ArtifactId,
    ) -> StoreResult<Option<Vec<u8>>> {
        let Some(artifact) = self.load_artifact(artifact_id).await? else {
            return Ok(None);
        };
        let blob_deleted_at: Option<String> = sqlx::query_scalar(
            "SELECT blob_deleted_at FROM artifact_records WHERE artifact_id = ?",
        )
        .bind(artifact_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        if blob_deleted_at.is_some() {
            return Ok(None);
        }
        let path = self.artifact_blob_path(artifact_id);
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        verify_artifact_checksum(&artifact, &bytes)?;
        Ok(Some(bytes))
    }

    /// Load one complete artifact while enforcing the caller's allocation budget.
    ///
    /// The recorded size is treated as an immutable contract, not as a hint. The
    /// reader consumes at most one byte beyond that declaration so a growing or
    /// replaced blob cannot cause an unbounded allocation before validation.
    pub async fn load_artifact_bytes_bounded(
        &self,
        artifact: &ArtifactRecord,
        max_bytes: u64,
    ) -> StoreResult<Option<Vec<u8>>> {
        if artifact.size_bytes == 0 || artifact.size_bytes > max_bytes {
            return Err(StoreError::ArtifactIo(format!(
                "artifact {} declared size must be between 1 and {max_bytes} bytes, got {}",
                artifact.artifact_id, artifact.size_bytes
            )));
        }
        let read_limit = artifact.size_bytes.checked_add(1).ok_or_else(|| {
            StoreError::ArtifactIo(format!(
                "artifact {} declared size cannot be bounded safely",
                artifact.artifact_id
            ))
        })?;
        let expected_size = usize::try_from(artifact.size_bytes).map_err(|_| {
            StoreError::ArtifactIo(format!(
                "artifact {} declared size does not fit in memory on this platform",
                artifact.artifact_id
            ))
        })?;
        let read_capacity = usize::try_from(read_limit).map_err(|_| {
            StoreError::ArtifactIo(format!(
                "artifact {} bounded read size does not fit in memory on this platform",
                artifact.artifact_id
            ))
        })?;

        let row = sqlx::query(
            "SELECT artifact_json, blob_deleted_at FROM artifact_records WHERE artifact_id = ?",
        )
        .bind(artifact.artifact_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored_artifact: ArtifactRecord =
            serde_json::from_str(&row.try_get::<String, _>("artifact_json")?)?;
        if stored_artifact != *artifact {
            return Err(StoreError::ArtifactIo(format!(
                "artifact {} metadata changed before bounded read",
                artifact.artifact_id
            )));
        }
        if row
            .try_get::<Option<String>, _>("blob_deleted_at")?
            .is_some()
        {
            return Ok(None);
        }

        let path = self.artifact_blob_path(artifact.artifact_id);
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        let mut bytes = Vec::with_capacity(read_capacity);
        file.take(read_limit)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        if bytes.len() != expected_size {
            return Err(StoreError::ArtifactIo(format!(
                "artifact {} size mismatch: read={} recorded={}",
                artifact.artifact_id,
                bytes.len(),
                artifact.size_bytes
            )));
        }
        verify_artifact_checksum(artifact, &bytes)?;
        Ok(Some(bytes))
    }

    pub async fn read_artifact_range(
        &self,
        request: &ArtifactReadRequest,
    ) -> StoreResult<Option<ArtifactRange>> {
        if request.length == 0 || request.length > MAX_ARTIFACT_READ_BYTES {
            return Err(StoreError::ArtifactIo(format!(
                "artifact read length must be between 1 and {MAX_ARTIFACT_READ_BYTES} bytes"
            )));
        }
        let Some(artifact) = self.load_artifact(request.artifact_id).await? else {
            return Ok(None);
        };
        let blob_deleted_at: Option<String> = sqlx::query_scalar(
            "SELECT blob_deleted_at FROM artifact_records WHERE artifact_id = ?",
        )
        .bind(request.artifact_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        if blob_deleted_at.is_some() {
            return Ok(None);
        }
        let path = self.artifact_blob_path(request.artifact_id);
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        let actual_size = file
            .metadata()
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?
            .len();
        if actual_size != artifact.size_bytes {
            return Err(StoreError::ArtifactIo(format!(
                "artifact {} size mismatch: metadata={} recorded={}",
                request.artifact_id, actual_size, artifact.size_bytes
            )));
        }
        if request.offset >= artifact.size_bytes {
            return Ok(Some(ArtifactRange {
                artifact,
                offset: request.offset,
                bytes: Vec::new(),
            }));
        }
        file.seek(std::io::SeekFrom::Start(request.offset))
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        let length = request
            .length
            .min(artifact.size_bytes.saturating_sub(request.offset));
        let mut bytes = vec![0_u8; usize::try_from(length).unwrap_or(usize::MAX)];
        file.read_exact(&mut bytes)
            .await
            .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
        Ok(Some(ArtifactRange {
            artifact,
            offset: request.offset,
            bytes,
        }))
    }

    pub async fn store_context_snapshot(&self, snapshot: &ContextSnapshot) -> StoreResult<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO context_snapshots
             (snapshot_id, session_id, task_id, turn_id, created_at, snapshot_json)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(snapshot.snapshot_id.to_string())
        .bind(snapshot.session_id.to_string())
        .bind(snapshot.task_id.to_string())
        .bind(snapshot.turn_id.to_string())
        .bind(snapshot.created_at.to_rfc3339())
        .bind(serde_json::to_string(snapshot)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn load_context_snapshots(
        &self,
        task_id: TaskId,
    ) -> StoreResult<Vec<ContextSnapshot>> {
        let rows = sqlx::query(
            "SELECT snapshot_json FROM context_snapshots
             WHERE task_id = ? ORDER BY created_at ASC",
        )
        .bind(task_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let snapshot_json: String = row.try_get("snapshot_json")?;
                Ok(serde_json::from_str(&snapshot_json)?)
            })
            .collect()
    }

    /// 读取 session 最近一次主上下文快照，供显式 resume 复用完整 provider wire。
    /// 辅助压缩请求不能成为恢复基准，必须在查询边界排除，避免调用方误用。
    pub async fn load_latest_context_snapshot(
        &self,
        session_id: SessionId,
    ) -> StoreResult<Option<ContextSnapshot>> {
        let row = sqlx::query(
            "SELECT snapshot_json FROM context_snapshots
             WHERE session_id = ?
               AND json_extract(snapshot_json, '$.budget_snapshot.budget_policy')
                   != 'auxiliary_compaction_summary'
             ORDER BY created_at DESC, snapshot_id DESC LIMIT 1",
        )
        .bind(session_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let snapshot_json: String = row.try_get("snapshot_json")?;
            Ok(serde_json::from_str(&snapshot_json)?)
        })
        .transpose()
    }

    pub async fn store_verification_plan(&self, plan: &VerificationPlan) -> StoreResult<()> {
        sqlx::query(
            "INSERT OR REPLACE INTO verification_plans
             (plan_id, task_id, revision, created_at, plan_json)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(plan.plan_id.to_string())
        .bind(plan.task_id.to_string())
        .bind(i64::from(plan.revision))
        .bind(plan.created_at.to_rfc3339())
        .bind(serde_json::to_string(plan)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn load_verification_plan(
        &self,
        task_id: TaskId,
    ) -> StoreResult<Option<VerificationPlan>> {
        let row = sqlx::query(
            "SELECT plan_json FROM verification_plans
             WHERE task_id = ? ORDER BY revision DESC LIMIT 1",
        )
        .bind(task_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let plan_json: String = row.try_get("plan_json")?;
            Ok(serde_json::from_str(&plan_json)?)
        })
        .transpose()
    }

    pub async fn enqueue_post_task_job(&self, job: &PostTaskJob) -> StoreResult<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO post_task_jobs
             (job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
              attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
              last_error, created_at, started_at, completed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(job.job_id.to_string())
        .bind(enum_json(job.kind)?)
        .bind(&job.workspace_id)
        .bind(&job.session_id)
        .bind(job.task_id.to_string())
        .bind(serde_json::to_string(&job.input_refs)?)
        .bind(enum_json(job.status)?)
        .bind(i64::from(job.attempt))
        .bind(i64::from(job.max_attempts))
        .bind(&job.lease_owner)
        .bind(job.lease_expires_at.map(|value| value.to_rfc3339()))
        .bind(serde_json::to_string(&job.result_refs)?)
        .bind(&job.last_error)
        .bind(job.created_at.to_rfc3339())
        .bind(job.started_at.map(|value| value.to_rfc3339()))
        .bind(job.completed_at.map(|value| value.to_rfc3339()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 在同一个 SQLite 事务中写入后台作业和排队事件，避免恢复时出现“有事件无作业”或反向的半状态。
    pub async fn enqueue_post_task_job_with_event(
        &self,
        job: &PostTaskJob,
        mut event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let mut transaction = self.pool.begin().await?;
        // Acquire the SQLite writer lock before checking for an existing job.
        // This keeps independent RuntimeHost processes from scheduling the
        // same task concurrently in the terminal-event/enqueue recovery window.
        sqlx::query(
            "UPDATE runtime_sequence SET last_sequence_no = last_sequence_no WHERE singleton = 1",
        )
        .execute(&mut *transaction)
        .await?;
        let kind = enum_json(job.kind)?;
        let existing =
            sqlx::query("SELECT job_id FROM post_task_jobs WHERE task_id = ? AND kind = ? LIMIT 1")
                .bind(job.task_id.to_string())
                .bind(&kind)
                .fetch_optional(&mut *transaction)
                .await?;
        if existing.is_some() {
            transaction.commit().await?;
            return Ok(None);
        }
        sqlx::query(
            "INSERT INTO post_task_jobs
             (job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
              attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
              last_error, created_at, started_at, completed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(job.job_id.to_string())
        .bind(kind)
        .bind(&job.workspace_id)
        .bind(&job.session_id)
        .bind(job.task_id.to_string())
        .bind(serde_json::to_string(&job.input_refs)?)
        .bind(enum_json(job.status)?)
        .bind(i64::from(job.attempt))
        .bind(i64::from(job.max_attempts))
        .bind(&job.lease_owner)
        .bind(job.lease_expires_at.map(|value| value.to_rfc3339()))
        .bind(serde_json::to_string(&job.result_refs)?)
        .bind(&job.last_error)
        .bind(job.created_at.to_rfc3339())
        .bind(job.started_at.map(|value| value.to_rfc3339()))
        .bind(job.completed_at.map(|value| value.to_rfc3339()))
        .execute(&mut *transaction)
        .await?;
        event.sequence_no = next_sequence_in_transaction(&mut transaction).await?;
        append_event_in_transaction(&mut transaction, &event).await?;
        transaction.commit().await?;
        Ok(Some(event))
    }

    pub async fn post_task_job(&self, task_id: TaskId) -> StoreResult<Option<PostTaskJob>> {
        let row = sqlx::query(
            "SELECT job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
                    attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
                    last_error, created_at, started_at, completed_at
             FROM post_task_jobs WHERE task_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(task_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(post_task_job_from_row).transpose()
    }

    pub async fn post_task_job_by_id(
        &self,
        job_id: PostTaskJobId,
    ) -> StoreResult<Option<PostTaskJob>> {
        let row = sqlx::query(
            "SELECT job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
                    attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
                    last_error, created_at, started_at, completed_at
             FROM post_task_jobs WHERE job_id = ?",
        )
        .bind(job_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(post_task_job_from_row).transpose()
    }

    pub async fn list_post_task_jobs(&self, task_id: TaskId) -> StoreResult<Vec<PostTaskJob>> {
        let rows = sqlx::query(
            "SELECT job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
                    attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
                    last_error, created_at, started_at, completed_at
             FROM post_task_jobs WHERE task_id = ? ORDER BY created_at ASC",
        )
        .bind(task_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(post_task_job_from_row).collect()
    }

    pub async fn has_nonterminal_post_task_jobs(&self, workspace_id: &str) -> StoreResult<bool> {
        let row = sqlx::query(
            "SELECT EXISTS(
                 SELECT 1 FROM post_task_jobs
                 WHERE workspace_id = ? AND (status IN ('queued', 'leased', 'running')
                   OR (pending_projection_json IS NOT NULL AND last_error IS NULL))
             ) AS has_active",
        )
        .bind(workspace_id)
        .fetch_one(&self.pool)
        .await?;
        let has_active: i64 = row.try_get("has_active")?;
        Ok(has_active != 0)
    }

    /// Return terminal tasks whose durable event declares pending governance,
    /// but which have neither a deep-evaluation job nor a terminal scheduling
    /// failure. This closes the crash window between terminal event commit and
    /// atomic job enqueue.
    pub async fn unscheduled_post_task_terminal_events(
        &self,
        workspace_root: Option<&str>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        let rows = sqlx::query(
            r#"
            WITH scoped_events AS (
                SELECT event.*
                FROM runtime_events AS event
                JOIN threads AS thread ON thread.session_id = event.session_id
                WHERE (? IS NULL OR thread.workspace_root = ?)
            ),
            latest_terminal AS (
                SELECT task_id, MAX(sequence_no) AS sequence_no
                FROM scoped_events
                WHERE task_id IS NOT NULL
                  AND event_type IN ('TaskCompleted', 'TaskAborted', 'TaskInterrupted', 'TaskUncertain')
                GROUP BY task_id
            )
            SELECT terminal.event_json,
                   (
                       SELECT failure.event_json
                       FROM scoped_events AS failure
                       WHERE failure.task_id = terminal.task_id
                         AND failure.event_type = 'PostTaskStageFailed'
                       ORDER BY failure.sequence_no DESC
                       LIMIT 1
                   ) AS stage_failure_json
            FROM latest_terminal
            JOIN scoped_events AS terminal
              ON terminal.task_id = latest_terminal.task_id
             AND terminal.sequence_no = latest_terminal.sequence_no
            LEFT JOIN post_task_jobs AS job
              ON job.task_id = terminal.task_id
             AND job.kind = 'deep_evaluation'
            WHERE job.job_id IS NULL
            ORDER BY terminal.sequence_no ASC
            "#,
        )
        .bind(workspace_root)
        .bind(workspace_root)
        .fetch_all(&self.pool)
        .await?;

        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let event_json: String = row.try_get("event_json")?;
            let event = serde_json::from_str::<RuntimeEvent>(&event_json)?;
            if event
                .payload
                .pointer("/post_task_governance/status")
                .and_then(serde_json::Value::as_str)
                != Some("pending")
            {
                continue;
            }
            let stage_failure_json: Option<String> = row.try_get("stage_failure_json")?;
            let scheduling_terminal = stage_failure_json
                .as_deref()
                .map(serde_json::from_str::<RuntimeEvent>)
                .transpose()?
                .is_some_and(|failure| {
                    failure
                        .payload
                        .get("terminal")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                });
            if !scheduling_terminal {
                events.push(event);
            }
        }
        Ok(events)
    }

    pub async fn recover_expired_post_task_jobs(
        &self,
        workspace_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<u64> {
        let requeued = sqlx::query(
            "UPDATE post_task_jobs SET status = 'queued', lease_owner = NULL,
             lease_expires_at = NULL, last_error = 'worker lease expired'
             WHERE workspace_id = ? AND status IN ('leased', 'running')
             AND lease_expires_at IS NOT NULL
             AND lease_expires_at <= ? AND attempt < max_attempts",
        )
        .bind(workspace_id)
        .bind(now.to_rfc3339())
        .execute(&self.pool)
        .await?;
        let failed = sqlx::query(
            "UPDATE post_task_jobs SET status = 'failed', lease_owner = NULL,
             lease_expires_at = NULL, last_error = 'worker lease expired and retry budget exhausted',
             completed_at = ?
             WHERE workspace_id = ? AND status IN ('leased', 'running')
             AND lease_expires_at IS NOT NULL
             AND lease_expires_at <= ? AND attempt >= max_attempts",
        )
        .bind(now.to_rfc3339())
        .bind(workspace_id)
        .bind(now.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(requeued
            .rows_affected()
            .saturating_add(failed.rows_affected()))
    }

    pub async fn claim_post_task_job(
        &self,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_for: chrono::Duration,
    ) -> StoreResult<Option<PostTaskJob>> {
        self.claim_post_task_job_matching(worker_id, None, now, lease_for)
            .await
    }

    pub async fn claim_post_task_job_for_workspace(
        &self,
        worker_id: &str,
        workspace_id: &str,
        now: chrono::DateTime<chrono::Utc>,
        lease_for: chrono::Duration,
    ) -> StoreResult<Option<PostTaskJob>> {
        self.claim_post_task_job_matching(worker_id, Some(workspace_id), now, lease_for)
            .await
    }

    async fn claim_post_task_job_matching(
        &self,
        worker_id: &str,
        workspace_id: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
        lease_for: chrono::Duration,
    ) -> StoreResult<Option<PostTaskJob>> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT job_id FROM post_task_jobs
             WHERE status = 'queued' AND attempt < max_attempts
             AND (? IS NULL OR workspace_id = ?)
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(workspace_id)
        .bind(workspace_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            transaction.commit().await?;
            return Ok(None);
        };
        let job_id: String = row.try_get("job_id")?;
        let expires_at = now
            .checked_add_signed(lease_for)
            .unwrap_or(now + chrono::Duration::minutes(5));
        let updated = sqlx::query(
            "UPDATE post_task_jobs SET status = 'leased', attempt = attempt + 1,
             lease_owner = ?, lease_expires_at = ?
             WHERE job_id = ? AND status = 'queued'",
        )
        .bind(worker_id)
        .bind(expires_at.to_rfc3339())
        .bind(&job_id)
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() == 0 {
            transaction.commit().await?;
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT job_id, kind, workspace_id, session_id, task_id, input_refs_json, status,
                    attempt, max_attempts, lease_owner, lease_expires_at, result_refs_json,
                    last_error, created_at, started_at, completed_at
             FROM post_task_jobs WHERE job_id = ?",
        )
        .bind(&job_id)
        .fetch_one(&mut *transaction)
        .await?;
        let job = post_task_job_from_row(row)?;
        transaction.commit().await?;
        Ok(Some(job))
    }

    pub async fn start_post_task_job(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE post_task_jobs SET status = 'running', started_at = ?
             WHERE job_id = ? AND status = 'leased' AND lease_owner = ?",
        )
        .bind(started_at.to_rfc3339())
        .bind(job_id.to_string())
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn requeue_post_task_job(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        error: &str,
    ) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE post_task_jobs SET status = 'queued', last_error = ?,
             lease_owner = NULL, lease_expires_at = NULL
             WHERE job_id = ? AND lease_owner = ?
             AND status IN ('leased', 'running') AND attempt < max_attempts",
        )
        .bind(error)
        .bind(job_id.to_string())
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn retry_post_task_job(&self, job_id: PostTaskJobId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE post_task_jobs SET status = 'queued', attempt = 0,
             lease_owner = NULL, lease_expires_at = NULL, last_error = NULL,
             started_at = NULL, completed_at = NULL
             WHERE job_id = ? AND status IN ('failed', 'cancelled')",
        )
        .bind(job_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn finish_post_task_job(
        &self,
        job_id: PostTaskJobId,
        worker_id: &str,
        status: PostTaskJobStatus,
        result_refs: &[String],
        error: Option<&str>,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE post_task_jobs SET status = ?, result_refs_json = ?, last_error = ?,
             completed_at = ?, lease_owner = NULL, lease_expires_at = NULL
             WHERE job_id = ? AND lease_owner = ? AND status IN ('leased', 'running')",
        )
        .bind(enum_json(status)?)
        .bind(serde_json::to_string(result_refs)?)
        .bind(error)
        .bind(completed_at.to_rfc3339())
        .bind(job_id.to_string())
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn storage_stats(&self) -> StoreResult<StorageStats> {
        let row = sqlx::query(
            r#"
            SELECT
                COUNT(*) AS artifact_records,
                COALESCE(SUM(CASE WHEN blob_deleted_at IS NULL THEN 1 ELSE 0 END), 0)
                    AS live_artifact_blobs,
                COALESCE(SUM(CASE WHEN blob_deleted_at IS NOT NULL THEN 1 ELSE 0 END), 0)
                    AS expired_artifact_blobs,
                COALESCE(SUM(CASE WHEN blob_deleted_at IS NULL THEN size_bytes ELSE 0 END), 0)
                    AS live_artifact_bytes
            FROM artifact_records
            "#,
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(StorageStats {
            artifact_records: non_negative_database_count(&row, "artifact_records")?,
            live_artifact_blobs: non_negative_database_count(&row, "live_artifact_blobs")?,
            expired_artifact_blobs: non_negative_database_count(&row, "expired_artifact_blobs")?,
            live_artifact_bytes: non_negative_database_count(&row, "live_artifact_bytes")?,
            checkpoint_directories: 0,
            rollout_files: 0,
        })
    }

    pub async fn run_artifact_maintenance(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<ArtifactMaintenanceReport> {
        let store = self.clone();
        await_store_operation(tokio::spawn(async move {
            store.run_artifact_maintenance_inner(now).await
        }))
        .await
    }

    async fn run_artifact_maintenance_inner(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> StoreResult<ArtifactMaintenanceReport> {
        let _artifact_lock = self.acquire_artifact_store_lock().await?;
        let protected = self.protected_artifact_ids().await?;
        let active_sessions = self.active_session_ids().await?;
        pause_store_operation_for_test(
            &self.database_identity,
            StoreTestPausePoint::MaintenanceAfterProtectionSnapshot,
        )
        .await;
        let rows = sqlx::query(
            "SELECT artifact_id, session_id, artifact_json, expires_at
             FROM artifact_records WHERE blob_deleted_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut report = ArtifactMaintenanceReport::default();
        for row in rows {
            let artifact_id_text: String = row.try_get("artifact_id")?;
            let artifact_id = artifact_id_text
                .parse::<uuid::Uuid>()
                .map(ArtifactId)
                .map_err(|_| StoreError::InvalidId(artifact_id_text.clone()))?;
            let session_id: String = row.try_get("session_id")?;
            let artifact_json: String = row.try_get("artifact_json")?;
            let artifact: ArtifactRecord = serde_json::from_str(&artifact_json)?;
            let expires_at = row
                .try_get::<Option<String>, _>("expires_at")?
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
                .map(|value| value.with_timezone(&chrono::Utc))
                .or_else(|| artifact_expiration(&artifact));
            if expires_at.is_none_or(|expires_at| expires_at > now) {
                continue;
            }
            if protected.contains(&artifact_id) || active_sessions.contains(&session_id) {
                report.protected_artifacts_skipped =
                    report.protected_artifacts_skipped.saturating_add(1);
                continue;
            }
            sqlx::query("UPDATE artifact_records SET blob_deleted_at = ? WHERE artifact_id = ?")
                .bind(now.to_rfc3339())
                .bind(&artifact_id_text)
                .execute(&self.pool)
                .await?;
        }
        pause_store_operation_for_test(
            &self.database_identity,
            StoreTestPausePoint::MaintenanceAfterTombstone,
        )
        .await;
        report.artifact_blobs_removed = self.prune_tombstoned_artifact_blobs().await?;
        report.artifact_blobs_removed = report
            .artifact_blobs_removed
            .saturating_add(self.prune_orphaned_artifact_blobs().await?);
        report.temporary_artifacts_removed = self.prune_temporary_artifacts().await?;
        sync_artifact_directory(&self.artifact_root).await?;
        Ok(report)
    }

    /// Serialize blob publication, rollback, and garbage collection across every
    /// store connection that shares this artifact directory. SQLite transactions
    /// cannot protect filesystem links, so this lock is the ownership boundary
    /// that prevents one failed writer from unlinking another writer's blob.
    async fn acquire_artifact_store_lock(&self) -> StoreResult<std::fs::File> {
        tokio::fs::create_dir_all(&self.artifact_root)
            .await
            .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
        set_owner_only_dir(&self.artifact_root).await?;
        let lock_path = self.artifact_root.join(".store.lock");
        tokio::task::spawn_blocking(move || {
            if std::fs::symlink_metadata(&lock_path)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                return Err(StoreError::ArtifactIo(format!(
                    "artifact store lock cannot be a symbolic link: {}",
                    lock_path.display()
                )));
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(|error| {
                    StoreError::ArtifactIo(format!("{}: {error}", lock_path.display()))
                })?;
            set_owner_only_file_blocking(&lock_path)?;
            file.lock_exclusive().map_err(|error| {
                StoreError::ArtifactIo(format!("{}: {error}", lock_path.display()))
            })?;
            Ok(file)
        })
        .await
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))?
    }

    async fn bind_artifact_root_to_database(&self) -> StoreResult<()> {
        let _artifact_lock = self.acquire_artifact_store_lock().await?;
        let identity_path = self.artifact_root.join(ARTIFACT_STORE_IDENTITY_FILE);
        let expected = format!(
            "{ARTIFACT_STORE_IDENTITY_FORMAT}\n{}\n",
            self.database_identity
        );
        if let Ok(metadata) = tokio::fs::symlink_metadata(&identity_path).await
            && (metadata.file_type().is_symlink() || !metadata.is_file())
        {
            return Err(StoreError::ArtifactIo(format!(
                "artifact root identity is not a regular file: {}",
                identity_path.display()
            )));
        }
        match tokio::fs::read(&identity_path).await {
            Ok(bytes) => {
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX)
                    > MAX_ARTIFACT_STORE_IDENTITY_BYTES
                    || bytes != expected.as_bytes()
                {
                    return Err(StoreError::ArtifactIo(format!(
                        "artifact root {} is bound to a different runtime database",
                        self.artifact_root.display()
                    )));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let temporary_path =
                    identity_path.with_extension(format!("identity.tmp-{}", uuid::Uuid::now_v7()));
                let write_result = async {
                    let mut temporary = tokio::fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&temporary_path)
                        .await
                        .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                    temporary
                        .write_all(expected.as_bytes())
                        .await
                        .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                    set_owner_only_file(&temporary_path).await?;
                    temporary
                        .sync_all()
                        .await
                        .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                    drop(temporary);
                    match tokio::fs::hard_link(&temporary_path, &identity_path).await {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                            let bytes = tokio::fs::read(&identity_path)
                                .await
                                .map_err(|error| StoreError::ArtifactIo(error.to_string()))?;
                            if bytes == expected.as_bytes() {
                                Ok(())
                            } else {
                                Err(StoreError::ArtifactIo(format!(
                                    "artifact root {} is bound to a different runtime database",
                                    self.artifact_root.display()
                                )))
                            }
                        }
                        Err(error) => Err(StoreError::ArtifactIo(error.to_string())),
                    }
                }
                .await;
                let cleanup_result = remove_file_if_present(&temporary_path).await;
                write_result?;
                cleanup_result?;
                sync_artifact_directory(&self.artifact_root).await?;
            }
            Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
        }
        Ok(())
    }

    async fn protected_artifact_ids(&self) -> StoreResult<HashSet<ArtifactId>> {
        let rows = sqlx::query("SELECT evidence_json FROM evidence_records")
            .fetch_all(&self.pool)
            .await?;
        let mut protected = HashSet::new();
        for row in rows {
            let evidence_json: String = row.try_get("evidence_json")?;
            let evidence: EvidenceRecord = serde_json::from_str(&evidence_json)?;
            protected.extend(evidence.artifact_refs);
        }
        Ok(protected)
    }

    async fn active_session_ids(&self) -> StoreResult<HashSet<String>> {
        let rows = sqlx::query(
            "SELECT session_id FROM sessions
             WHERE status IN (
                'running', 'waiting_approval', 'waiting_authentication',
                'pausing', 'paused', 'aborting'
             )",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("session_id"))
            .collect::<Result<HashSet<_>, _>>()
            .map_err(StoreError::Sqlx)
    }

    async fn prune_temporary_artifacts(&self) -> StoreResult<u64> {
        let mut removed = 0_u64;
        let mut entries = match tokio::fs::read_dir(&self.artifact_root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| StoreError::ArtifactIo(error.to_string()))?
        {
            if prune_temporary_artifact_entry(entry).await? {
                removed = removed.saturating_add(1);
            }
        }
        Ok(removed)
    }

    /// Remove final links that have no live SQLite owner. These can only be
    /// created when a process is cancelled or exits after publishing the blob
    /// but before committing metadata. The artifact-store lock guarantees no
    /// current writer is between those two phases while this scan runs.
    async fn prune_orphaned_artifact_blobs(&self) -> StoreResult<u64> {
        let rows =
            sqlx::query("SELECT artifact_id FROM artifact_records WHERE blob_deleted_at IS NULL")
                .fetch_all(&self.pool)
                .await?;
        let live_names = rows
            .into_iter()
            .map(|row| row.try_get::<String, _>("artifact_id"))
            .collect::<Result<HashSet<_>, _>>()?;
        let mut entries = match tokio::fs::read_dir(&self.artifact_root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
        };
        let mut removed = 0_u64;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| StoreError::ArtifactIo(error.to_string()))?
        {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(artifact_id) = name.strip_suffix(".blob") else {
                continue;
            };
            if artifact_id.parse::<ArtifactId>().is_err() || live_names.contains(artifact_id) {
                continue;
            }
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
            };
            if !file_type.is_file() && !file_type.is_symlink() {
                continue;
            }
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
            }
        }
        Ok(removed)
    }

    async fn prune_tombstoned_artifact_blobs(&self) -> StoreResult<u64> {
        let rows = sqlx::query(
            "SELECT artifact_id FROM artifact_records WHERE blob_deleted_at IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut removed = 0_u64;
        for row in rows {
            let artifact_id_text: String = row.try_get("artifact_id")?;
            let artifact_id = artifact_id_text
                .parse::<ArtifactId>()
                .map_err(|_| StoreError::InvalidId(artifact_id_text))?;
            match tokio::fs::remove_file(self.artifact_blob_path(artifact_id)).await {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::ArtifactIo(error.to_string())),
            }
        }
        Ok(removed)
    }

    fn artifact_blob_path(&self, artifact_id: ArtifactId) -> PathBuf {
        self.artifact_root.join(format!("{artifact_id}.blob"))
    }

    pub async fn store_evidence(&self, evidence: &EvidenceRecord) -> StoreResult<()> {
        let store = self.clone();
        let evidence = evidence.clone();
        await_store_operation(tokio::spawn(async move {
            let _artifact_lock = store.acquire_artifact_store_lock().await?;
            pause_store_operation_for_test(
                &store.database_identity,
                StoreTestPausePoint::EvidenceAfterLock,
            )
            .await;
            store.store_evidence_inner(&evidence).await
        }))
        .await
    }

    async fn store_evidence_inner(&self, evidence: &EvidenceRecord) -> StoreResult<()> {
        for artifact_id in &evidence.artifact_refs {
            let live: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM artifact_records
                 WHERE artifact_id = ? AND blob_deleted_at IS NULL)",
            )
            .bind(artifact_id.to_string())
            .fetch_one(&self.pool)
            .await?;
            if !live {
                return Err(StoreError::ArtifactIo(format!(
                    "evidence {} references artifact {artifact_id} without a live blob",
                    evidence.evidence_id
                )));
            }
        }
        sqlx::query(
            r#"
            INSERT INTO evidence_records (evidence_id, claim, evidence_json)
            VALUES (?, ?, ?)
            "#,
        )
        .bind(evidence.evidence_id.to_string())
        .bind(&evidence.claim)
        .bind(serde_json::to_string(evidence)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn upsert_thread(&self, thread: &ThreadRecord) -> StoreResult<()> {
        let mut transaction = self.pool.begin().await?;
        upsert_thread_in_transaction(&mut transaction, thread).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn upsert_thread_with_event(
        &self,
        thread: &ThreadRecord,
        event: RuntimeEvent,
    ) -> StoreResult<RuntimeEvent> {
        let mut transaction = self.pool.begin().await?;
        upsert_thread_in_transaction(&mut transaction, thread).await?;
        let event = append_event_assigning_sequence_in_transaction(&mut transaction, event).await?;
        transaction.commit().await?;
        Ok(event)
    }

    /// 在同一 SQLite 快照内检查冲突并提交 thread 与首个事件，防止并发 upsert 覆盖会话。
    pub async fn create_thread_with_event(
        &self,
        thread: &ThreadRecord,
        event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let mut transaction = self.pool.begin().await?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE thread_id = ? OR session_id = ?)",
        )
        .bind(thread.thread_id.to_string())
        .bind(thread.session_id.to_string())
        .fetch_one(&mut *transaction)
        .await?;
        if exists {
            return Ok(None);
        }
        upsert_thread_in_transaction(&mut transaction, thread).await?;
        let event = append_event_assigning_sequence_in_transaction(&mut transaction, event).await?;
        transaction.commit().await?;
        Ok(Some(event))
    }

    pub async fn delete_thread(&self, thread_id: ThreadId) -> StoreResult<bool> {
        let now = chrono::Utc::now();
        let result = sqlx::query(
            "UPDATE threads
             SET removed = 1, archived = 1, updated_at = ?, recency_at = ?
             WHERE thread_id = ? AND removed = 0",
        )
        .bind(now)
        .bind(now)
        .bind(thread_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn delete_thread_with_event(
        &self,
        thread_id: ThreadId,
        event: RuntimeEvent,
    ) -> StoreResult<Option<RuntimeEvent>> {
        let mut transaction = self.pool.begin().await?;
        let now = chrono::Utc::now();
        let result = sqlx::query(
            "UPDATE threads
             SET removed = 1, archived = 1, updated_at = ?, recency_at = ?
             WHERE thread_id = ? AND removed = 0",
        )
        .bind(now)
        .bind(now)
        .bind(thread_id.to_string())
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let event = append_event_assigning_sequence_in_transaction(&mut transaction, event).await?;
        transaction.commit().await?;
        Ok(Some(event))
    }

    pub async fn create_forked_thread(
        &self,
        child: &ThreadRecord,
        parent_session_id: SessionId,
        through_sequence_no: u64,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        self.create_forked_thread_excluding(
            child,
            parent_session_id,
            through_sequence_no,
            &HashSet::new(),
        )
        .await
    }

    /// 原子复制边界内的事件；排队输入可能早于前一轮回复，允许排除这些非连续事件。
    pub async fn create_forked_thread_excluding(
        &self,
        child: &ThreadRecord,
        parent_session_id: SessionId,
        through_sequence_no: u64,
        excluded_events: &HashSet<EventId>,
    ) -> StoreResult<Vec<RuntimeEvent>> {
        let mut transaction = self.pool.begin().await?;
        let rows = sqlx::query(
            r#"
            SELECT event_json
            FROM runtime_events
            WHERE session_id = ? AND sequence_no <= ?
            ORDER BY sequence_no ASC
            "#,
        )
        .bind(parent_session_id.to_string())
        .bind(i64::try_from(through_sequence_no).unwrap_or(i64::MAX))
        .fetch_all(&mut *transaction)
        .await?;
        let mut parent_events = rows
            .into_iter()
            .map(|row| {
                let event_json: String = row.try_get("event_json")?;
                Ok(serde_json::from_str::<RuntimeEvent>(&event_json)?)
            })
            .collect::<StoreResult<Vec<_>>>()?;
        parent_events.retain(|event| !excluded_events.contains(&event.id));

        let event_ids = parent_events
            .iter()
            .map(|event| (event.id, EventId::new()))
            .collect::<HashMap<_, _>>();
        let task_ids = parent_events
            .iter()
            .flat_map(|event| {
                [event.task_id, event.causal_context.task_id]
                    .into_iter()
                    .flatten()
            })
            .map(|task_id| (task_id, TaskId::new()))
            .collect::<HashMap<_, _>>();
        let turn_ids = parent_events
            .iter()
            .flat_map(|event| {
                [event.turn_id, event.causal_context.turn_id]
                    .into_iter()
                    .flatten()
            })
            .map(|turn_id| (turn_id, TurnId::new()))
            .collect::<HashMap<_, _>>();
        let replacements = fork_id_replacements(
            parent_session_id,
            child.session_id,
            &event_ids,
            &task_ids,
            &turn_ids,
        );

        upsert_thread_in_transaction(&mut transaction, child).await?;
        let mut forked_events = Vec::with_capacity(parent_events.len());
        for mut event in parent_events {
            event.id = event_ids[&event.id];
            event.sequence_no = next_sequence_in_transaction(&mut transaction).await?;
            event.session_id = child.session_id;
            event.task_id = event.task_id.map(|task_id| task_ids[&task_id]);
            event.turn_id = event.turn_id.map(|turn_id| turn_ids[&turn_id]);
            event.parent_event_id = event
                .parent_event_id
                .and_then(|event_id| event_ids.get(&event_id).copied());
            // 会话内的因果引用随复制重映射，边界外引用不伪装成 child 内部事件。
            // 原始 run/provider/tool 身份仍描述实际发生过的执行；来源由 ThreadForked 记录。
            if event.causal_context.session_id == Some(parent_session_id) {
                event.causal_context.session_id = Some(child.session_id);
            }
            event.causal_context.task_id = event.causal_context.task_id.map(|id| task_ids[&id]);
            event.causal_context.turn_id = event.causal_context.turn_id.map(|id| turn_ids[&id]);
            event.causal_links.retain_mut(|link| {
                if let Some(id) = event_ids.get(&link.event_id) {
                    link.event_id = *id;
                    true
                } else {
                    false
                }
            });
            // 队列快照可能早于实际分支边界；不能把已排除的后续输入 ID 带入 child。
            if let Some(pending) = event
                .payload
                .pointer_mut("/runtime_lane/pending_turns")
                .and_then(serde_json::Value::as_array_mut)
            {
                pending.retain(|value| {
                    value
                        .as_str()
                        .and_then(|id| id.parse::<TurnId>().ok())
                        .is_some_and(|id| turn_ids.contains_key(&id))
                });
            }
            remap_json_ids(&mut event.payload, &replacements);
            append_event_in_transaction(&mut transaction, &event).await?;
            forked_events.push(event);
        }
        transaction.commit().await?;
        Ok(forked_events)
    }

    pub async fn thread_by_id(&self, thread_id: ThreadId) -> StoreResult<Option<ThreadRecord>> {
        let row = sqlx::query(
            r#"
            SELECT thread_id, session_id, parent_thread_id, forked_from_turn_id,
                   forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
                   rollout_path, title, preview, created_at, updated_at, recency_at, archived,
                   removed
            FROM threads
            WHERE thread_id = ?
            "#,
        )
        .bind(thread_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(thread_from_row).transpose()
    }

    pub async fn thread_by_session(
        &self,
        session_id: SessionId,
    ) -> StoreResult<Option<ThreadRecord>> {
        let row = sqlx::query(
            r#"
            SELECT thread_id, session_id, parent_thread_id, forked_from_turn_id,
                   forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
                   rollout_path, title, preview, created_at, updated_at, recency_at, archived,
                   removed
            FROM threads
            WHERE session_id = ?
            ORDER BY recency_at DESC
            LIMIT 1
            "#,
        )
        .bind(session_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(thread_from_row).transpose()
    }

    pub async fn list_threads(
        &self,
        workspace_root: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT thread_id, session_id, parent_thread_id, forked_from_turn_id,
                   forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
                   rollout_path, title, preview, created_at, updated_at, recency_at, archived,
                   removed
            FROM threads
            WHERE archived = 0 AND removed = 0
              AND (? IS NULL OR workspace_root = ?)
            ORDER BY recency_at DESC
            LIMIT ?
            "#,
        )
        .bind(workspace_root)
        .bind(workspace_root)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(thread_from_row).collect()
    }

    pub async fn list_threads_page(
        &self,
        workspace_root: Option<&str>,
        cursor: Option<&SessionCursor>,
        limit: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        let cursor_at = cursor.map(|cursor| cursor.recency_at.to_rfc3339());
        let cursor_thread = cursor.map(|cursor| cursor.thread_id.to_string());
        let rows = sqlx::query(
            r#"
            SELECT thread_id, session_id, parent_thread_id, forked_from_turn_id,
                   forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
                   rollout_path, title, preview, created_at, updated_at, recency_at, archived,
                   removed
            FROM threads
            WHERE archived = 0 AND removed = 0
              AND (? IS NULL OR workspace_root = ?)
              AND (
                    ? IS NULL
                    OR recency_at < ?
                    OR (recency_at = ? AND thread_id < ?)
              )
            ORDER BY recency_at DESC, thread_id DESC
            LIMIT ?
            "#,
        )
        .bind(workspace_root)
        .bind(workspace_root)
        .bind(cursor_at.as_deref())
        .bind(cursor_at.as_deref())
        .bind(cursor_at.as_deref())
        .bind(cursor_thread.as_deref())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(thread_from_row).collect()
    }

    pub async fn thread_window(
        &self,
        workspace_root: Option<&str>,
        anchor: &ThreadRecord,
        direction: SessionRangeDirection,
        count: u32,
    ) -> StoreResult<Vec<ThreadRecord>> {
        if anchor.removed {
            return Ok(Vec::new());
        }
        if count <= 1 || direction == SessionRangeDirection::Single {
            return Ok(vec![anchor.clone()]);
        }
        let adjacent_count = count.saturating_sub(1);
        let anchor_at = anchor.recency_at.to_rfc3339();
        let anchor_thread = anchor.thread_id.to_string();
        let (comparison, order) = match direction {
            SessionRangeDirection::Newer => (">", "ASC"),
            SessionRangeDirection::Older => ("<", "DESC"),
            SessionRangeDirection::Single => unreachable!("single returned above"),
        };
        let sql = format!(
            r#"
            SELECT thread_id, session_id, parent_thread_id, forked_from_turn_id,
                   forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
                   rollout_path, title, preview, created_at, updated_at, recency_at, archived,
                   removed
            FROM threads
            WHERE archived = 0 AND removed = 0
              AND (? IS NULL OR workspace_root = ?)
              AND (
                    recency_at {comparison} ?
                    OR (recency_at = ? AND thread_id {comparison} ?)
              )
            ORDER BY recency_at {order}, thread_id {order}
            LIMIT ?
            "#
        );
        let rows = sqlx::query(&sql)
            .bind(workspace_root)
            .bind(workspace_root)
            .bind(&anchor_at)
            .bind(&anchor_at)
            .bind(&anchor_thread)
            .bind(i64::from(adjacent_count))
            .fetch_all(&self.pool)
            .await?;
        let mut adjacent = rows
            .into_iter()
            .map(thread_from_row)
            .collect::<StoreResult<Vec<_>>>()?;
        match direction {
            SessionRangeDirection::Newer => {
                adjacent.reverse();
                adjacent.push(anchor.clone());
                Ok(adjacent)
            }
            SessionRangeDirection::Older => {
                let mut records = Vec::with_capacity(adjacent.len().saturating_add(1));
                records.push(anchor.clone());
                records.extend(adjacent);
                Ok(records)
            }
            SessionRangeDirection::Single => unreachable!("single returned above"),
        }
    }

    pub async fn load_evidence_records(
        &self,
        artifact_ids: &HashSet<ArtifactId>,
    ) -> StoreResult<Vec<EvidenceRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT evidence_json
            FROM evidence_records
            ORDER BY evidence_id ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        let records = rows
            .into_iter()
            .map(|row| {
                let evidence_json: String = row.try_get("evidence_json")?;
                Ok(serde_json::from_str(&evidence_json)?)
            })
            .collect::<StoreResult<Vec<EvidenceRecord>>>()?;
        Ok(records
            .into_iter()
            .filter(|record| {
                record
                    .artifact_refs
                    .iter()
                    .any(|artifact_id| artifact_ids.contains(artifact_id))
            })
            .collect())
    }

    pub async fn load_evidence_by_ids(
        &self,
        evidence_ids: &HashSet<golutra_agent_core::EvidenceId>,
    ) -> StoreResult<Vec<EvidenceRecord>> {
        if evidence_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query("SELECT evidence_json FROM evidence_records")
            .fetch_all(&self.pool)
            .await?;
        let records = rows
            .into_iter()
            .map(|row| {
                let evidence_json: String = row.try_get("evidence_json")?;
                Ok(serde_json::from_str::<EvidenceRecord>(&evidence_json)?)
            })
            .collect::<StoreResult<Vec<_>>>()?;
        Ok(records
            .into_iter()
            .filter(|record| evidence_ids.contains(&record.evidence_id))
            .collect())
    }
}

async fn connect_sqlite_pool_with_retry(
    options: SqliteConnectOptions,
) -> Result<SqlitePool, sqlx::Error> {
    for attempt in 0..=SQLITE_OPEN_RETRIES {
        match SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(error) if is_sqlite_busy_error(&error) && attempt < SQLITE_OPEN_RETRIES => {
                tokio::time::sleep(SQLITE_OPEN_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("SQLite connection retry loop always returns")
}

async fn initialize_database_identity(pool: &SqlitePool) -> StoreResult<String> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS runtime_store_identity (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             database_id TEXT NOT NULL
         )",
    )
    .execute(pool)
    .await?;
    let candidate = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT OR IGNORE INTO runtime_store_identity (singleton, database_id) VALUES (1, ?)",
    )
    .bind(candidate)
    .execute(pool)
    .await?;
    let identity: String =
        sqlx::query_scalar("SELECT database_id FROM runtime_store_identity WHERE singleton = 1")
            .fetch_one(pool)
            .await?;
    identity
        .parse::<uuid::Uuid>()
        .map_err(|error| StoreError::InvalidId(format!("runtime database identity: {error}")))?;
    Ok(identity)
}

async fn await_store_operation<T>(
    operation: tokio::task::JoinHandle<StoreResult<T>>,
) -> StoreResult<T> {
    operation
        .await
        .map_err(|error| StoreError::ArtifactIo(format!("artifact store task failed: {error}")))?
}

#[cfg(test)]
#[derive(Debug)]
struct StoreTestPause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
type StoreTestPauseMap =
    std::sync::Mutex<HashMap<(String, StoreTestPausePoint), Arc<StoreTestPause>>>;

#[cfg(test)]
fn install_store_test_pause(
    database_identity: &str,
    point: StoreTestPausePoint,
) -> Arc<StoreTestPause> {
    let pause = Arc::new(StoreTestPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    store_test_pauses()
        .lock()
        .expect("store test pause lock")
        .insert((database_identity.to_owned(), point), pause.clone());
    pause
}

#[cfg(test)]
async fn pause_store_operation_for_test(database_identity: &str, point: StoreTestPausePoint) {
    let pause = store_test_pauses()
        .lock()
        .expect("store test pause lock")
        .remove(&(database_identity.to_owned(), point));
    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.release.notified().await;
    }
}

#[cfg(not(test))]
async fn pause_store_operation_for_test(_database_identity: &str, _point: StoreTestPausePoint) {}

#[cfg(test)]
fn store_test_pauses() -> &'static StoreTestPauseMap {
    static PAUSES: std::sync::OnceLock<StoreTestPauseMap> = std::sync::OnceLock::new();
    PAUSES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn is_sqlite_busy_error(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(database_error)
            if database_error
                .code()
                .is_some_and(|code| code == "5" || code == "6")
    )
}

async fn prune_temporary_artifact_entry(entry: tokio::fs::DirEntry) -> StoreResult<bool> {
    let name = entry.file_name();
    let Some(name) = name.to_str() else {
        return Ok(false);
    };
    if !name.contains(".tmp-") {
        return Ok(false);
    }
    let path = entry.path();
    let metadata = match entry.metadata().await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(StoreError::ArtifactIo(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    let old_enough = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| {
            age >= Duration::from_secs(TEMPORARY_ARTIFACT_RETENTION_HOURS.saturating_mul(60 * 60))
        });
    if !metadata.is_file() || !old_enough {
        return Ok(false);
    }
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StoreError::ArtifactIo(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

async fn upsert_thread_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    thread: &ThreadRecord,
) -> StoreResult<()> {
    sqlx::query(
        r#"
        INSERT INTO threads (
            thread_id, session_id, parent_thread_id, forked_from_turn_id,
            forked_from_sequence_no, workspace_root, rebound_from_workspace_root,
            rollout_path, title, preview, created_at, updated_at, recency_at, archived, removed
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(thread_id) DO UPDATE SET
            session_id = excluded.session_id,
            parent_thread_id = excluded.parent_thread_id,
            forked_from_turn_id = excluded.forked_from_turn_id,
            forked_from_sequence_no = excluded.forked_from_sequence_no,
            workspace_root = excluded.workspace_root,
            rebound_from_workspace_root = excluded.rebound_from_workspace_root,
            rollout_path = excluded.rollout_path,
            title = excluded.title,
            preview = excluded.preview,
            updated_at = excluded.updated_at,
            recency_at = excluded.recency_at,
            archived = excluded.archived,
            removed = excluded.removed
        "#,
    )
    .bind(thread.thread_id.to_string())
    .bind(thread.session_id.to_string())
    .bind(thread.parent_thread_id.map(|id| id.to_string()))
    .bind(thread.forked_from_turn_id.map(|id| id.to_string()))
    .bind(
        thread
            .forked_from_sequence_no
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
    )
    .bind(&thread.workspace_root)
    .bind(&thread.rebound_from_workspace_root)
    .bind(&thread.rollout_path)
    .bind(&thread.title)
    .bind(&thread.preview)
    .bind(thread.created_at)
    .bind(thread.updated_at)
    .bind(thread.recency_at)
    .bind(thread.archived)
    .bind(thread.removed)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn next_sequence_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> StoreResult<u64> {
    let row = sqlx::query(
        "UPDATE runtime_sequence
         SET last_sequence_no = last_sequence_no + 1
         WHERE singleton = 1
         RETURNING last_sequence_no",
    )
    .fetch_one(&mut **transaction)
    .await?;
    let sequence_no: i64 = row.try_get("last_sequence_no")?;
    Ok(u64::try_from(sequence_no).unwrap_or(u64::MAX))
}

async fn insert_artifact_metadata_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    artifact: &ArtifactRecord,
) -> StoreResult<()> {
    let expires_at = artifact_expiration(artifact).map(|value| value.to_rfc3339());
    let result = sqlx::query(
        r#"
        INSERT OR IGNORE INTO artifact_records (
            artifact_id, session_id, uri, checksum, artifact_json,
            created_at, retention_policy, size_bytes, expires_at, blob_deleted_at
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
        "#,
    )
    .bind(artifact.artifact_id.to_string())
    .bind(artifact.session_id.to_string())
    .bind(&artifact.uri)
    .bind(&artifact.checksum)
    .bind(serde_json::to_string(artifact)?)
    .bind(artifact.created_at.to_rfc3339())
    .bind(&artifact.retention_policy)
    .bind(i64::try_from(artifact.size_bytes).unwrap_or(i64::MAX))
    .bind(expires_at)
    .execute(&mut **transaction)
    .await?;
    if result.rows_affected() == 0 {
        let existing_json: String =
            sqlx::query_scalar("SELECT artifact_json FROM artifact_records WHERE artifact_id = ?")
                .bind(artifact.artifact_id.to_string())
                .fetch_one(&mut **transaction)
                .await?;
        let existing: ArtifactRecord = serde_json::from_str(&existing_json)?;
        if existing != *artifact {
            return Err(StoreError::ArtifactIo(format!(
                "artifact {} already has different metadata",
                artifact.artifact_id
            )));
        }
        sqlx::query("UPDATE artifact_records SET blob_deleted_at = NULL WHERE artifact_id = ?")
            .bind(artifact.artifact_id.to_string())
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

async fn insert_evidence_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    evidence: &EvidenceRecord,
) -> StoreResult<()> {
    sqlx::query(
        r#"
        INSERT INTO evidence_records (evidence_id, claim, evidence_json)
        VALUES (?, ?, ?)
        "#,
    )
    .bind(evidence.evidence_id.to_string())
    .bind(&evidence.claim)
    .bind(serde_json::to_string(evidence)?)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn validate_bundle_references_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    event: &RuntimeEvent,
    evidence: &[EvidenceRecord],
) -> StoreResult<()> {
    event
        .payload
        .get("envelope")
        .cloned()
        .map(serde_json::from_value::<ToolResultEnvelope>)
        .transpose()?
        .ok_or_else(|| {
            StoreError::InvalidToolCompletionBundle(
                "ToolCompleted payload must contain a tool result envelope".to_owned(),
            )
        })?;
    let mut referenced_artifacts = evidence
        .iter()
        .flat_map(|record| record.artifact_refs.iter().copied())
        .collect::<HashSet<_>>();
    let mut referenced_evidence = HashSet::new();
    collect_tool_completion_references(
        &event.payload,
        None,
        &mut referenced_artifacts,
        &mut referenced_evidence,
    )?;
    referenced_artifacts.extend(event.payload_ref);
    for artifact_id in referenced_artifacts {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM artifact_records WHERE artifact_id = ? AND blob_deleted_at IS NULL)",
        )
        .bind(artifact_id.to_string())
        .fetch_one(&mut **transaction)
        .await?;
        if !exists {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact reference {artifact_id} has no live metadata"
            )));
        }
    }
    for evidence_id in referenced_evidence {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM evidence_records WHERE evidence_id = ?)",
        )
        .bind(evidence_id.to_string())
        .fetch_one(&mut **transaction)
        .await?;
        if !exists {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "evidence reference {evidence_id} has no record"
            )));
        }
    }
    Ok(())
}

async fn append_event_assigning_sequence_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    mut event: RuntimeEvent,
) -> StoreResult<RuntimeEvent> {
    event.sequence_no = next_sequence_in_transaction(transaction).await?;
    append_event_in_transaction(transaction, &event).await?;
    Ok(event)
}

fn fork_id_replacements(
    parent_session_id: SessionId,
    child_session_id: SessionId,
    event_ids: &HashMap<EventId, EventId>,
    task_ids: &HashMap<TaskId, TaskId>,
    turn_ids: &HashMap<TurnId, TurnId>,
) -> HashMap<String, String> {
    std::iter::once((parent_session_id.to_string(), child_session_id.to_string()))
        .chain(
            event_ids
                .iter()
                .map(|(source, target)| (source.to_string(), target.to_string())),
        )
        .chain(
            task_ids
                .iter()
                .map(|(source, target)| (source.to_string(), target.to_string())),
        )
        .chain(
            turn_ids
                .iter()
                .map(|(source, target)| (source.to_string(), target.to_string())),
        )
        .collect()
}

fn remap_json_ids(value: &mut serde_json::Value, replacements: &HashMap<String, String>) {
    match value {
        serde_json::Value::String(value) => {
            if let Some(replacement) = replacements.get(value) {
                *value = replacement.clone();
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                remap_json_ids(value, replacements);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                remap_json_ids(value, replacements);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

async fn append_event_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    event: &RuntimeEvent,
) -> StoreResult<()> {
    sqlx::query(
        r#"
        INSERT INTO runtime_events (
            event_id, sequence_no, session_id, task_id, turn_id, event_type, source,
            durable, payload_json, event_json
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(event.id.to_string())
    .bind(i64::try_from(event.sequence_no).unwrap_or(i64::MAX))
    .bind(event.session_id.to_string())
    .bind(event.task_id.map(|id| id.to_string()))
    .bind(event.turn_id.map(|id| id.to_string()))
    .bind(format!("{:?}", event.event_type))
    .bind(format!("{:?}", event.source))
    .bind(event.durable)
    .bind(serde_json::to_string(&event.payload)?)
    .bind(serde_json::to_string(event)?)
    .execute(&mut **transaction)
    .await?;
    let projection_row =
        sqlx::query("SELECT projection_json FROM state_projections WHERE session_id = ?")
            .bind(event.session_id.to_string())
            .fetch_optional(&mut **transaction)
            .await?;
    let mut projection = match projection_row {
        Some(row) => {
            let projection_json: String = row.try_get("projection_json")?;
            serde_json::from_str(&projection_json)?
        }
        None => initial_projection(event.session_id),
    };
    apply_event_to_state(&mut projection, event);
    persist_runtime_indexes(transaction, event, &projection).await
}

async fn persist_runtime_indexes(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    event: &RuntimeEvent,
    projection: &StateProjection,
) -> StoreResult<()> {
    let status = serde_json::to_value(projection.task_status)?
        .as_str()
        .unwrap_or("idle")
        .to_owned();
    let timestamp = event.timestamp.to_rfc3339();
    sqlx::query(
        r#"
        INSERT INTO sessions (session_id, status, active_task_id, last_sequence_no, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(session_id) DO UPDATE SET
            status = excluded.status,
            active_task_id = excluded.active_task_id,
            last_sequence_no = excluded.last_sequence_no,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(event.session_id.to_string())
    .bind(&status)
    .bind(projection.active_task_id.map(|id| id.to_string()))
    .bind(i64::try_from(projection.last_sequence_no).unwrap_or(i64::MAX))
    .bind(&timestamp)
    .bind(&timestamp)
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO state_projections (session_id, last_sequence_no, projection_json, updated_at)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(session_id) DO UPDATE SET
            last_sequence_no = excluded.last_sequence_no,
            projection_json = excluded.projection_json,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(event.session_id.to_string())
    .bind(i64::try_from(projection.last_sequence_no).unwrap_or(i64::MAX))
    .bind(serde_json::to_string(projection)?)
    .bind(&timestamp)
    .execute(&mut **transaction)
    .await?;
    if let Some(task_id) = event.task_id {
        let task_status = if projection.active_task_id == Some(task_id) {
            status.clone()
        } else {
            let previous: Option<String> =
                sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = ?")
                    .bind(task_id.to_string())
                    .fetch_optional(&mut **transaction)
                    .await?;
            indexed_status_after_event(previous, event)?
        };
        sqlx::query(
            r#"
            INSERT INTO tasks (task_id, session_id, status, last_sequence_no, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(task_id) DO UPDATE SET
                status = excluded.status,
                last_sequence_no = excluded.last_sequence_no,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(task_id.to_string())
        .bind(event.session_id.to_string())
        .bind(&task_status)
        .bind(i64::try_from(projection.last_sequence_no).unwrap_or(i64::MAX))
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&mut **transaction)
        .await?;
    }
    if let Some(turn_id) = event.turn_id {
        let previous: Option<String> =
            sqlx::query_scalar("SELECT status FROM turns WHERE turn_id = ?")
                .bind(turn_id.to_string())
                .fetch_optional(&mut **transaction)
                .await?;
        let turn_status = indexed_status_after_event(previous, event)?;
        sqlx::query(
            r#"
            INSERT INTO turns (turn_id, session_id, task_id, status, last_sequence_no, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(turn_id) DO UPDATE SET
                status = excluded.status,
                last_sequence_no = excluded.last_sequence_no,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(turn_id.to_string())
        .bind(event.session_id.to_string())
        .bind(event.task_id.map(|id| id.to_string()))
        .bind(&turn_status)
        .bind(i64::try_from(projection.last_sequence_no).unwrap_or(i64::MAX))
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

// 索引归约使用该实体自己的上次状态，不能复制会话中另一个任务的状态。
fn indexed_status_after_event(
    previous: Option<String>,
    event: &RuntimeEvent,
) -> StoreResult<String> {
    let previous = previous
        .map(|status| serde_json::from_value(serde_json::Value::String(status)))
        .transpose()?
        .unwrap_or(golutra_agent_core::TaskStatus::Idle);
    let status = golutra_agent_protocol::task_status_after_event(previous, event);
    Ok(serde_json::to_value(status)?
        .as_str()
        .unwrap_or("idle")
        .to_owned())
}

/// Encode a filesystem path for SQLx without treating Windows verbatim prefixes
/// or literal percent/query characters as SQLite connection options.
#[must_use]
pub fn sqlite_url_for_path(path: &Path) -> String {
    format!(
        "sqlite://{}",
        percent_encoding::utf8_percent_encode(
            &path.to_string_lossy(),
            percent_encoding::NON_ALPHANUMERIC,
        )
    )
}

fn artifact_root_for_database_url(database_url: &str) -> StoreResult<PathBuf> {
    let options = SqliteConnectOptions::from_str(database_url)?;
    Ok(options
        .get_filename()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("artifacts"))
}

fn is_in_memory_database_url(database_url: &str) -> bool {
    database_url
        .strip_prefix("sqlite:")
        .map(|value| value.trim_start_matches('/'))
        .is_some_and(|value| value == ":memory:" || value.starts_with(":memory:?"))
}

fn verify_artifact_checksum(artifact: &ArtifactRecord, bytes: &[u8]) -> StoreResult<()> {
    let checksum = artifact_checksum(bytes);
    if checksum == artifact.checksum {
        Ok(())
    } else {
        Err(StoreError::ArtifactChecksum(
            artifact.artifact_id.to_string(),
        ))
    }
}

fn validate_tool_completion_bundle(
    event: &RuntimeEvent,
    artifacts: &[(ArtifactRecord, Vec<u8>)],
    evidence: &[EvidenceRecord],
) -> StoreResult<()> {
    if !matches!(
        event.event_type,
        RuntimeEventType::ToolCompleted | RuntimeEventType::BackgroundTaskUpdated
    ) {
        return Err(StoreError::InvalidToolCompletionBundle(
            "event type must be ToolCompleted or BackgroundTaskUpdated".to_owned(),
        ));
    }
    event
        .payload
        .get("envelope")
        .cloned()
        .map(serde_json::from_value::<ToolResultEnvelope>)
        .transpose()?
        .ok_or_else(|| {
            StoreError::InvalidToolCompletionBundle(
                "ToolCompleted payload must contain a tool result envelope".to_owned(),
            )
        })?;
    let mut artifact_ids = HashSet::new();
    let mut total_bytes = 0_u64;
    for (artifact, bytes) in artifacts {
        if artifact.session_id != event.session_id {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact {} belongs to a different session",
                artifact.artifact_id
            )));
        }
        if !artifact_ids.insert(artifact.artifact_id) {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact {} appears more than once",
                artifact.artifact_id
            )));
        }
        if artifact.size_bytes > MAX_TOOL_COMPLETION_ARTIFACT_BYTES {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact {} exceeds the {MAX_TOOL_COMPLETION_ARTIFACT_BYTES} byte limit",
                artifact.artifact_id
            )));
        }
        if artifact.size_bytes != u64::try_from(bytes.len()).unwrap_or(u64::MAX) {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact {} declared {} bytes but received {}",
                artifact.artifact_id,
                artifact.size_bytes,
                bytes.len()
            )));
        }
        total_bytes = total_bytes
            .checked_add(artifact.size_bytes)
            .ok_or_else(|| {
                StoreError::InvalidToolCompletionBundle(
                    "artifact bundle size overflowed its counter".to_owned(),
                )
            })?;
        if total_bytes > MAX_TOOL_COMPLETION_BUNDLE_BYTES {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "artifact bundle exceeds {MAX_TOOL_COMPLETION_BUNDLE_BYTES} bytes"
            )));
        }
        verify_artifact_checksum(artifact, bytes)?;
    }
    let mut evidence_ids = HashSet::new();
    for record in evidence {
        if !evidence_ids.insert(record.evidence_id) {
            return Err(StoreError::InvalidToolCompletionBundle(format!(
                "evidence {} appears more than once",
                record.evidence_id
            )));
        }
    }
    Ok(())
}

fn collect_tool_completion_references(
    value: &serde_json::Value,
    key: Option<&str>,
    artifacts: &mut HashSet<ArtifactId>,
    evidence: &mut HashSet<golutra_agent_core::EvidenceId>,
) -> StoreResult<()> {
    match value {
        serde_json::Value::Object(values) => {
            for (key, value) in values {
                collect_tool_completion_references(value, Some(key), artifacts, evidence)?;
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_tool_completion_references(value, key, artifacts, evidence)?;
            }
        }
        serde_json::Value::String(value) => match key {
            Some(key) if key == "artifact_ref" || key.ends_with("_artifact_ref") => {
                artifacts.insert(value.parse().map_err(|error: uuid::Error| {
                    StoreError::InvalidToolCompletionBundle(format!(
                        "artifact reference {value} is invalid: {error}"
                    ))
                })?);
            }
            Some(key) if key == "artifact_refs" || key.ends_with("_artifact_refs") => {
                artifacts.insert(value.parse().map_err(|error: uuid::Error| {
                    StoreError::InvalidToolCompletionBundle(format!(
                        "artifact reference {value} is invalid: {error}"
                    ))
                })?);
            }
            Some(key) if key == "evidence_ref" || key.ends_with("_evidence_ref") => {
                evidence.insert(value.parse().map_err(|error: uuid::Error| {
                    StoreError::InvalidToolCompletionBundle(format!(
                        "evidence reference {value} is invalid: {error}"
                    ))
                })?);
            }
            Some(key) if key == "evidence_refs" || key.ends_with("_evidence_refs") => {
                evidence.insert(value.parse().map_err(|error: uuid::Error| {
                    StoreError::InvalidToolCompletionBundle(format!(
                        "evidence reference {value} is invalid: {error}"
                    ))
                })?);
            }
            _ => {}
        },
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
    Ok(())
}

async fn artifact_blob_matches(path: &Path, bytes: &[u8]) -> StoreResult<bool> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => {
            return Err(StoreError::ArtifactIo(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    let read_limit = u64::try_from(bytes.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut existing = Vec::with_capacity(bytes.len().saturating_add(1));
    file.take(read_limit)
        .read_to_end(&mut existing)
        .await
        .map_err(|error| StoreError::ArtifactIo(format!("{}: {error}", path.display())))?;
    Ok(existing == bytes)
}

async fn remove_file_if_present(path: &Path) -> StoreResult<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StoreError::ArtifactIo(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

async fn cleanup_temporary_artifact(path: &Path, artifact_id: ArtifactId) -> StoreResult<()> {
    #[cfg(not(test))]
    let _ = artifact_id;
    #[cfg(test)]
    if injected_temporary_cleanup_failures()
        .lock()
        .expect("temporary cleanup failure lock")
        .remove(&artifact_id)
    {
        return Err(StoreError::ArtifactIo(format!(
            "injected temporary cleanup failure for {artifact_id}"
        )));
    }
    remove_file_if_present(path).await
}

#[cfg(test)]
fn inject_temporary_cleanup_failure(artifact_id: ArtifactId) {
    injected_temporary_cleanup_failures()
        .lock()
        .expect("temporary cleanup failure lock")
        .insert(artifact_id);
}

#[cfg(test)]
fn injected_temporary_cleanup_failures() -> &'static std::sync::Mutex<HashSet<ArtifactId>> {
    static FAILURES: std::sync::OnceLock<std::sync::Mutex<HashSet<ArtifactId>>> =
        std::sync::OnceLock::new();
    FAILURES.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

fn artifact_checksum(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{digest:x}")
}

fn artifact_expiration(artifact: &ArtifactRecord) -> Option<chrono::DateTime<chrono::Utc>> {
    let retention_days = match artifact.retention_policy.as_str() {
        "debug_default" => DEBUG_ARTIFACT_RETENTION_DAYS,
        "restore_only_owner_access" => CHECKPOINT_ARTIFACT_RETENTION_DAYS,
        "ephemeral" => EPHEMERAL_ARTIFACT_RETENTION_DAYS,
        _ => return None,
    };
    artifact
        .created_at
        .checked_add_signed(chrono::Duration::days(retention_days))
}

fn non_negative_database_count(row: &sqlx::sqlite::SqliteRow, column: &str) -> StoreResult<u64> {
    let value: i64 = row.try_get(column)?;
    u64::try_from(value).map_err(|_| {
        StoreError::InvalidId(format!("database aggregate `{column}` cannot be negative"))
    })
}

fn enum_json<T: serde::Serialize>(value: T) -> StoreResult<String> {
    let value = serde_json::to_value(value)?;
    value.as_str().map(ToOwned::to_owned).ok_or_else(|| {
        StoreError::Json(serde_json::Error::io(std::io::Error::other(
            "enum is not a string",
        )))
    })
}

fn parse_timestamp(value: Option<String>) -> StoreResult<Option<chrono::DateTime<chrono::Utc>>> {
    value
        .map(|value| {
            chrono::DateTime::parse_from_rfc3339(&value)
                .map(|parsed| parsed.with_timezone(&chrono::Utc))
                .map_err(|error| StoreError::InvalidId(error.to_string()))
        })
        .transpose()
}

fn collect_structured_artifact_refs(
    value: &serde_json::Value,
    key: Option<&str>,
    artifact_ids: &mut HashSet<ArtifactId>,
) {
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                collect_structured_artifact_refs(value, Some(key), artifact_ids);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_structured_artifact_refs(value, key, artifact_ids);
            }
        }
        serde_json::Value::String(value)
            if key.is_some_and(|key| {
                key == "artifact" || key == "uri" || key.ends_with("_ref") || key.ends_with("_refs")
            }) =>
        {
            if let Some(artifact_id) = parse_structured_artifact_ref(
                value,
                key.is_some_and(|key| key.contains("artifact")),
            ) {
                artifact_ids.insert(artifact_id);
            }
        }
        _ => {}
    }
}

fn parse_structured_artifact_ref(value: &str, allow_plain_id: bool) -> Option<ArtifactId> {
    let candidate = match value.strip_prefix("artifact://") {
        Some(path) => path.split('?').next()?.rsplit('/').next()?,
        None if allow_plain_id => value,
        None => return None,
    };
    candidate.parse::<ArtifactId>().ok()
}

fn parse_required_timestamp(value: String) -> StoreResult<chrono::DateTime<chrono::Utc>> {
    parse_timestamp(Some(value))?
        .ok_or_else(|| StoreError::InvalidId("required timestamp was empty".to_owned()))
}

fn post_task_job_from_row(row: sqlx::sqlite::SqliteRow) -> StoreResult<PostTaskJob> {
    let job_id_text: String = row.try_get("job_id")?;
    let task_id_text: String = row.try_get("task_id")?;
    let kind_text: String = row.try_get("kind")?;
    let status_text: String = row.try_get("status")?;
    let input_refs_json: String = row.try_get("input_refs_json")?;
    let result_refs_json: String = row.try_get("result_refs_json")?;
    let attempt: i64 = row.try_get("attempt")?;
    let max_attempts: i64 = row.try_get("max_attempts")?;
    let parse_enum = |value: String| {
        serde_json::from_value::<PostTaskJobKind>(serde_json::Value::String(value.clone()))
            .map_err(|error| StoreError::InvalidId(error.to_string()))
    };
    let parse_status = |value: String| {
        serde_json::from_value::<PostTaskJobStatus>(serde_json::Value::String(value.clone()))
            .map_err(|error| StoreError::InvalidId(error.to_string()))
    };
    Ok(PostTaskJob {
        job_id: job_id_text
            .parse()
            .map_err(|error: uuid::Error| StoreError::InvalidId(error.to_string()))?,
        kind: parse_enum(kind_text)?,
        workspace_id: row.try_get("workspace_id")?,
        session_id: row.try_get("session_id")?,
        task_id: task_id_text
            .parse()
            .map_err(|error: uuid::Error| StoreError::InvalidId(error.to_string()))?,
        input_refs: serde_json::from_str(&input_refs_json)?,
        status: parse_status(status_text)?,
        attempt: u32::try_from(attempt)
            .map_err(|_| StoreError::InvalidId("negative job attempt".to_owned()))?,
        max_attempts: u32::try_from(max_attempts)
            .map_err(|_| StoreError::InvalidId("negative job max_attempts".to_owned()))?,
        lease_owner: row.try_get("lease_owner")?,
        lease_expires_at: parse_timestamp(row.try_get("lease_expires_at")?)?,
        result_refs: serde_json::from_str(&result_refs_json)?,
        last_error: row.try_get("last_error")?,
        created_at: parse_required_timestamp(row.try_get("created_at")?)?,
        started_at: parse_timestamp(row.try_get("started_at")?)?,
        completed_at: parse_timestamp(row.try_get("completed_at")?)?,
    })
}

#[cfg(unix)]
async fn sync_artifact_directory(path: &Path) -> StoreResult<()> {
    tokio::fs::File::open(path)
        .await
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))?
        .sync_all()
        .await
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))
}

#[cfg(not(unix))]
async fn sync_artifact_directory(_path: &Path) -> StoreResult<()> {
    // Rust's standard library exposes no portable directory fsync on Windows.
    // File contents are flushed before publication, but power-loss durability of
    // the directory entry remains an explicit platform limitation.
    Ok(())
}

#[cfg(unix)]
async fn set_owner_only_dir(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;

    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .await
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))
}

#[cfg(not(unix))]
async fn set_owner_only_dir(_path: &Path) -> StoreResult<()> {
    Ok(())
}

#[cfg(unix)]
async fn set_owner_only_file(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;

    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .await
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))
}

#[cfg(unix)]
fn set_owner_only_file_blocking(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| StoreError::ArtifactIo(error.to_string()))
}

#[cfg(not(unix))]
fn set_owner_only_file_blocking(_path: &Path) -> StoreResult<()> {
    Ok(())
}

#[cfg(not(unix))]
async fn set_owner_only_file(_path: &Path) -> StoreResult<()> {
    Ok(())
}

fn thread_from_row(row: sqlx::sqlite::SqliteRow) -> StoreResult<ThreadRecord> {
    let thread_id: String = row.try_get("thread_id")?;
    let session_id: String = row.try_get("session_id")?;
    let parent_thread_id: Option<String> = row.try_get("parent_thread_id")?;
    let forked_from_turn_id: Option<String> = row.try_get("forked_from_turn_id")?;
    let forked_from_sequence_no: Option<i64> = row.try_get("forked_from_sequence_no")?;
    Ok(ThreadRecord {
        thread_id: ThreadId::from_str(&thread_id)
            .map_err(|error| StoreError::InvalidId(error.to_string()))?,
        session_id: SessionId::from_str(&session_id)
            .map_err(|error| StoreError::InvalidId(error.to_string()))?,
        parent_thread_id: parent_thread_id
            .map(|value| {
                ThreadId::from_str(&value).map_err(|error| StoreError::InvalidId(error.to_string()))
            })
            .transpose()?,
        forked_from_turn_id: forked_from_turn_id
            .map(|value| {
                TurnId::from_str(&value).map_err(|error| StoreError::InvalidId(error.to_string()))
            })
            .transpose()?,
        forked_from_sequence_no: forked_from_sequence_no
            .map(|value| {
                u64::try_from(value).map_err(|_| {
                    StoreError::InvalidId("negative forked_from_sequence_no".to_owned())
                })
            })
            .transpose()?,
        workspace_root: row.try_get("workspace_root")?,
        rebound_from_workspace_root: row.try_get("rebound_from_workspace_root")?,
        rollout_path: row.try_get("rollout_path")?,
        title: row.try_get("title")?,
        preview: row.try_get("preview")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        recency_at: row.try_get("recency_at")?,
        archived: row.try_get("archived")?,
        removed: row.try_get("removed")?,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bounded_artifact_tests {
    use chrono::Utc;
    use golutra_agent_core::{ArtifactId, ArtifactRecord, RedactionStatus, SessionId};

    use super::*;

    fn artifact_record(bytes: &[u8]) -> ArtifactRecord {
        ArtifactRecord {
            artifact_id: ArtifactId::new(),
            session_id: SessionId::new(),
            turn_id: None,
            tool_call_id: None,
            artifact_type: "replay_fixture".to_owned(),
            uri: "artifact://fixture/bounded".to_owned(),
            checksum: artifact_checksum(bytes),
            size_bytes: u64::try_from(bytes.len()).expect("fixture size"),
            created_at: Utc::now(),
            producer: "test".to_owned(),
            redaction_status: RedactionStatus::Raw,
            retention_policy: "test".to_owned(),
            provenance_refs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn bounded_whole_blob_read_rejects_growth_and_same_size_tampering() {
        let store = RuntimeStore::in_memory().await.expect("store");
        let bytes = b"fixture";
        let artifact = artifact_record(bytes);
        store
            .store_artifact(&artifact, bytes)
            .await
            .expect("artifact");
        let path = store.artifact_blob_path(artifact.artifact_id);
        assert_eq!(
            store
                .load_artifact_bytes_bounded(&artifact, 16)
                .await
                .expect("bounded read")
                .expect("blob"),
            bytes
        );
        let mut invalid_declaration = artifact.clone();
        invalid_declaration.size_bytes = 0;
        assert!(
            store
                .load_artifact_bytes_bounded(&invalid_declaration, 16)
                .await
                .expect_err("zero-byte declaration must fail")
                .to_string()
                .contains("between 1")
        );
        invalid_declaration.size_bytes = 17;
        assert!(
            store
                .load_artifact_bytes_bounded(&invalid_declaration, 16)
                .await
                .expect_err("over-limit declaration must fail")
                .to_string()
                .contains("between 1")
        );
        invalid_declaration.size_bytes = 6;
        assert!(
            store
                .load_artifact_bytes_bounded(&invalid_declaration, 16)
                .await
                .expect_err("metadata substitution must fail")
                .to_string()
                .contains("metadata changed")
        );

        tokio::fs::write(&path, b"fixture-grown")
            .await
            .expect("grow blob");
        let growth_error = store
            .load_artifact_bytes_bounded(&artifact, 16)
            .await
            .expect_err("growth must fail");
        assert!(growth_error.to_string().contains("size mismatch"));

        tokio::fs::write(&path, b"changed")
            .await
            .expect("tamper blob");
        let checksum_error = store
            .load_artifact_bytes_bounded(&artifact, 16)
            .await
            .expect_err("same-size tampering must fail");
        assert!(checksum_error.to_string().contains("checksum"));
    }
}
