//! Exact-schema initialization and explicitly supported v7/v8/v9 → v10 upgrades.
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, SqlitePool};
use tokio::time::sleep;

// Historical v7/v8/v9 checksums are preserved; older binaries reject the v10 ledger.
pub(crate) const CURRENT_VERSION: i64 = 10;
const PREVIOUS_VERSION: i64 = 7;
const SCHEMA_NAME: &str = "current_runtime_schema";
const EVENT_CONTRACT: &str = "runtime_event:user_step;runtime_usage_lease:v1";
const MIGRATION_LOCK_RETRIES: usize = 40;
const MIGRATION_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

// Keep these statement bytes unchanged: they authenticate existing v7 databases.
const SCHEMA_V7: &[&str] = &[
    r#"
    CREATE TABLE runtime_events (
        event_id TEXT PRIMARY KEY,
        sequence_no INTEGER NOT NULL,
        session_id TEXT NOT NULL,
        task_id TEXT,
        turn_id TEXT,
        event_type TEXT NOT NULL,
        source TEXT NOT NULL,
        durable INTEGER NOT NULL,
        payload_json TEXT NOT NULL,
        event_json TEXT NOT NULL
    )
    "#,
    r#"
    CREATE INDEX idx_runtime_events_session_sequence
    ON runtime_events (session_id, sequence_no)
    "#,
    r#"
    CREATE INDEX idx_runtime_events_task_sequence
    ON runtime_events (task_id, sequence_no)
    "#,
    r#"
    CREATE UNIQUE INDEX idx_runtime_events_sequence_no
    ON runtime_events (sequence_no)
    "#,
    r#"
    CREATE TABLE runtime_sequence (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        last_sequence_no INTEGER NOT NULL
    )
    "#,
    r#"
    INSERT OR IGNORE INTO runtime_sequence (singleton, last_sequence_no)
    SELECT 1, COALESCE(MAX(sequence_no), 0) FROM runtime_events
    "#,
    r#"
    CREATE TABLE command_acks (
        idempotency_key TEXT PRIMARY KEY,
        command_id TEXT NOT NULL,
        ack_json TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'completed',
        created_at TEXT NOT NULL,
        updated_at TEXT
    )
    "#,
    r#"
    CREATE TABLE sessions (
        session_id TEXT PRIMARY KEY,
        status TEXT NOT NULL,
        active_task_id TEXT,
        last_sequence_no INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )
    "#,
    r#"
    CREATE TABLE tasks (
        task_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        status TEXT NOT NULL,
        last_sequence_no INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )
    "#,
    r#"
    CREATE INDEX idx_tasks_session_updated
    ON tasks (session_id, updated_at DESC)
    "#,
    r#"
    CREATE TABLE turns (
        turn_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        task_id TEXT,
        status TEXT NOT NULL,
        last_sequence_no INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )
    "#,
    r#"
    CREATE INDEX idx_turns_session_updated
    ON turns (session_id, updated_at DESC)
    "#,
    r#"
    CREATE TABLE state_projections (
        session_id TEXT PRIMARY KEY,
        last_sequence_no INTEGER NOT NULL,
        projection_json TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )
    "#,
    r#"
    CREATE TABLE artifact_records (
        artifact_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        uri TEXT NOT NULL,
        checksum TEXT NOT NULL,
        artifact_json TEXT NOT NULL,
        created_at TEXT,
        retention_policy TEXT,
        size_bytes INTEGER,
        expires_at TEXT,
        blob_deleted_at TEXT
    )
    "#,
    r#"
    CREATE TABLE evidence_records (
        evidence_id TEXT PRIMARY KEY,
        claim TEXT NOT NULL,
        evidence_json TEXT NOT NULL
    )
    "#,
    r#"
    CREATE TABLE threads (
        thread_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        parent_thread_id TEXT,
        workspace_root TEXT,
        title TEXT NOT NULL,
        preview TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        recency_at TEXT NOT NULL,
        archived INTEGER NOT NULL DEFAULT 0,
        forked_from_turn_id TEXT,
        forked_from_sequence_no INTEGER,
        rebound_from_workspace_root TEXT,
        rollout_path TEXT,
        removed INTEGER NOT NULL DEFAULT 0
    )
    "#,
    r#"
    CREATE INDEX idx_threads_workspace_recency
    ON threads (workspace_root, recency_at DESC)
    "#,
    r#"
    CREATE TABLE context_snapshots (
        snapshot_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        turn_id TEXT NOT NULL,
        created_at TEXT NOT NULL,
        snapshot_json TEXT NOT NULL
    )
    "#,
    r#"
    CREATE INDEX idx_context_snapshots_task_created
    ON context_snapshots (task_id, created_at ASC)
    "#,
    r#"
    CREATE TABLE verification_plans (
        plan_id TEXT PRIMARY KEY,
        task_id TEXT NOT NULL,
        revision INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        plan_json TEXT NOT NULL
    )
    "#,
    r#"
    CREATE UNIQUE INDEX idx_verification_plans_task_revision
    ON verification_plans (task_id, revision)
    "#,
    r#"
    CREATE TABLE post_task_jobs (
        job_id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        workspace_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        input_refs_json TEXT NOT NULL,
        status TEXT NOT NULL,
        attempt INTEGER NOT NULL,
        max_attempts INTEGER NOT NULL,
        lease_owner TEXT,
        lease_expires_at TEXT,
        result_refs_json TEXT NOT NULL,
        last_error TEXT,
        created_at TEXT NOT NULL,
        started_at TEXT,
        completed_at TEXT
    )
    "#,
    r#"
    CREATE INDEX idx_post_task_jobs_status_created
    ON post_task_jobs (status, created_at ASC)
    "#,
    r#"
    CREATE INDEX idx_post_task_jobs_task_created
    ON post_task_jobs (task_id, created_at ASC)
    "#,
    "CREATE UNIQUE INDEX idx_threads_session_unique ON threads (session_id)",
    "CREATE INDEX idx_artifact_records_content ON artifact_records (checksum, size_bytes, blob_deleted_at)",
    r#"
    CREATE INDEX idx_runtime_events_model_history_session_sequence
    ON runtime_events (session_id, sequence_no)
    WHERE event_type IN (
        'TaskCreated', 'TurnQueued', 'TurnUpdated', 'TurnCancelled',
        'AssistantMessage', 'ToolCompleted', 'TaskCompleted',
        'TaskAborted', 'TaskInterrupted', 'TaskUncertain',
        'CandidateReady', 'VerificationReady', 'CompactionCompleted'
    )
    "#,
    "CREATE INDEX idx_context_snapshots_session_created ON context_snapshots (session_id, created_at DESC)",
];

// 仅在深评结果已提交、独立文件投影尚未确认时保留，避免重启重跑已获胜的评估。
const SCHEMA_V10: &[&str] = &[
    "ALTER TABLE post_task_jobs ADD COLUMN pending_projection_json TEXT",
    "CREATE INDEX idx_pending_post_task_projection ON post_task_jobs(workspace_id) WHERE pending_projection_json IS NOT NULL",
];

fn checksum_for_version(version: i64) -> String {
    let mut digest = Sha256::new();
    digest.update(version.to_le_bytes());
    digest.update(SCHEMA_NAME.as_bytes());
    digest.update(EVENT_CONTRACT.as_bytes());
    for statement in SCHEMA_V7 {
        digest.update([0_u8]);
        digest.update(statement.as_bytes());
    }
    if version >= 8 {
        for statement in super::background::SCHEMA {
            digest.update([0_u8]);
            digest.update(statement.as_bytes());
        }
    }
    if version >= 9 {
        for statement in super::subagents::SCHEMA {
            digest.update([0_u8]);
            digest.update(statement.as_bytes());
        }
    }
    if version >= 10 {
        for statement in SCHEMA_V10 {
            digest.update([0_u8]);
            digest.update(statement.as_bytes());
        }
    }
    format!("sha256:{:x}", digest.finalize())
}

fn schema_checksum() -> String {
    checksum_for_version(CURRENT_VERSION)
}

pub(crate) fn can_upgrade_applied(applied: &[(i64, String, String)]) -> bool {
    matches!(applied, [(version, name, checksum)]
        if matches!(*version, PREVIOUS_VERSION | 8 | 9) && name == SCHEMA_NAME
        && *checksum == checksum_for_version(*version))
}

/// Open stores require the current exact ledger; upgrade admission is checked separately.
pub(crate) fn validate_applied(applied: &[(i64, String, String)]) -> Result<(), String> {
    if let [(version, name, checksum)] = applied
        && *version == CURRENT_VERSION
        && name == SCHEMA_NAME
        && *checksum == schema_checksum()
    {
        return Ok(());
    }
    Err(format!(
        "data_unsupported: expected schema {CURRENT_VERSION} or exact schema 7/8/9; unknown formats are not migrated; use a new GOLUTRA_AGENT_HOME"
    ))
}

pub(crate) async fn run(pool: &SqlitePool) -> Result<(), String> {
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    begin_immediate_with_retry(&mut connection).await?;

    let result = initialize_current(&mut connection).await;
    match result {
        Ok(()) => {
            sqlx::query("COMMIT")
                .execute(&mut *connection)
                .await
                .map_err(|error| error.to_string())?;
            Ok(())
        }
        Err(error) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *connection).await;
            Err(error)
        }
    }
}

async fn begin_immediate_with_retry(connection: &mut SqliteConnection) -> Result<(), String> {
    for attempt in 0..=MIGRATION_LOCK_RETRIES {
        match sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *connection)
            .await
        {
            Ok(_) => return Ok(()),
            Err(error)
                if super::is_sqlite_busy_error(&error) && attempt < MIGRATION_LOCK_RETRIES =>
            {
                sleep(MIGRATION_RETRY_DELAY).await;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    unreachable!("migration lock retry loop always returns")
}

async fn initialize_current(connection: &mut SqliteConnection) -> Result<(), String> {
    let objects: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'")
            .fetch_one(&mut *connection)
            .await
            .map_err(|error| error.to_string())?;
    if objects != 0 {
        // 缺账本的旧库不是空库；必须在任何 DDL/业务写入之前拒绝。
        let exists: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| error.to_string())?;
        if exists == 0 {
            return Err(
                "data_unsupported: unversioned database; use a new GOLUTRA_AGENT_HOME".to_owned(),
            );
        }
        let applied =
            sqlx::query("SELECT version, name, checksum FROM schema_migrations ORDER BY version")
                .fetch_all(&mut *connection)
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|row| {
                    Ok((
                        row.try_get("version")?,
                        row.try_get("name")?,
                        row.try_get("checksum")?,
                    ))
                })
                .collect::<Result<Vec<(i64, String, String)>, sqlx::Error>>()
                .map_err(|error| error.to_string())?;
        if !can_upgrade_applied(&applied) {
            return validate_applied(&applied);
        }
        let previous = applied[0].0;
        let background = if previous == PREVIOUS_VERSION {
            super::background::SCHEMA
        } else {
            &[]
        };
        let subagents = if previous < 9 {
            super::subagents::SCHEMA
        } else {
            &[]
        };
        for statement in background.iter().chain(subagents).chain(SCHEMA_V10) {
            sqlx::query(statement)
                .execute(&mut *connection)
                .await
                .map_err(|error| error.to_string())?;
        }
        sqlx::query(
            "UPDATE schema_migrations SET version=?, checksum=?, applied_at=? WHERE version=?",
        )
        .bind(CURRENT_VERSION)
        .bind(schema_checksum())
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(previous)
        .execute(&mut *connection)
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }
    for statement in SCHEMA_V7
        .iter()
        .chain(super::background::SCHEMA)
        .chain(super::subagents::SCHEMA)
        .chain(SCHEMA_V10)
    {
        sqlx::query(statement)
            .execute(&mut *connection)
            .await
            .map_err(|error| error.to_string())?;
    }
    sqlx::query("CREATE TABLE schema_migrations (
        version INTEGER PRIMARY KEY, name TEXT NOT NULL, checksum TEXT NOT NULL, applied_at TEXT NOT NULL
    )").execute(&mut *connection).await.map_err(|error| error.to_string())?;
    sqlx::query("INSERT INTO schema_migrations VALUES (?, ?, ?, ?)")
        .bind(CURRENT_VERSION)
        .bind(SCHEMA_NAME)
        .bind(schema_checksum())
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&mut *connection)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn empty_pool() -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
    }

    async fn initialize_previous(pool: &SqlitePool) {
        for statement in SCHEMA_V7 {
            sqlx::query(statement).execute(pool).await.unwrap();
        }
        sqlx::query("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY,name TEXT NOT NULL,checksum TEXT NOT NULL,applied_at TEXT NOT NULL)")
            .execute(pool).await.unwrap();
        sqlx::query("INSERT INTO schema_migrations VALUES (?,?,?,'original')")
            .bind(PREVIOUS_VERSION)
            .bind(SCHEMA_NAME)
            .bind(checksum_for_version(PREVIOUS_VERSION))
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO runtime_events VALUES ('preserved',1,'session',NULL,NULL,'TaskCreated','runtime',1,'{}','{}')")
            .execute(pool).await.unwrap();
    }

    #[tokio::test]
    async fn exact_v9_upgrade_preserves_events_and_adds_projection_column_once() {
        let pool = empty_pool().await;
        initialize_previous(&pool).await;
        for statement in super::super::background::SCHEMA
            .iter()
            .chain(super::super::subagents::SCHEMA)
        {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        sqlx::query("UPDATE schema_migrations SET version=9,checksum=?")
            .bind(checksum_for_version(9))
            .execute(&pool)
            .await
            .unwrap();
        run(&pool).await.unwrap();
        run(&pool).await.unwrap();
        sqlx::query("SELECT pending_projection_json FROM post_task_jobs")
            .fetch_all(&pool)
            .await
            .unwrap();
        let saved: String = sqlx::query_scalar("SELECT event_id FROM runtime_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(saved, "preserved");
    }

    #[tokio::test]
    async fn exact_v8_upgrade_backfills_only_delegated_children_and_preserves_ledger_on_failure() {
        for conflict in [false, true] {
            let pool = empty_pool().await;
            initialize_previous(&pool).await;
            for statement in super::super::background::SCHEMA {
                sqlx::query(statement).execute(&pool).await.unwrap();
            }
            sqlx::query("UPDATE schema_migrations SET version=8,checksum=?")
                .bind(checksum_for_version(8))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO threads (thread_id,session_id,parent_thread_id,title,preview,created_at,updated_at,recency_at) VALUES ('p','parent',NULL,'p','','now','now','now'),('c','child','p','c','','now','now','now'),('f','fork','p','f','','now','now','now')").execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO runtime_events VALUES ('child-event',2,'child',NULL,NULL,'TaskCreated','runtime',1,'{\"payload\":{\"_delegated_task\":true}}','{}')").execute(&pool).await.unwrap();
            if conflict {
                sqlx::query("CREATE TABLE subagent_messages (preserved TEXT)")
                    .execute(&pool)
                    .await
                    .unwrap();
                assert!(run(&pool).await.is_err());
                let version: i64 = sqlx::query_scalar("SELECT version FROM schema_migrations")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(version, 8);
                let registry: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name='subagents'")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(registry, 0);
            } else {
                run(&pool).await.unwrap();
                let children: Vec<(String, String)> =
                    sqlx::query_as("SELECT child_session_id,parent_session_id FROM subagents")
                        .fetch_all(&pool)
                        .await
                        .unwrap();
                assert_eq!(children, vec![("child".into(), "parent".into())]);
                run(&pool).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn exact_previous_baseline_upgrades_transactionally_without_losing_history() {
        assert_eq!(
            checksum_for_version(PREVIOUS_VERSION),
            "sha256:fff3e4e8ea90bd905c23864b5a46bc533e428ac16187e04c99b444cb6f781381"
        );
        let pool = empty_pool().await;
        initialize_previous(&pool).await;
        run(&pool).await.unwrap();
        let saved: String = sqlx::query_scalar("SELECT event_id FROM runtime_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(saved, "preserved");
        let rows: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT version,name,checksum FROM schema_migrations")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(validate_applied(&rows).is_ok());
        assert_eq!(rows.len(), 1);
        run(&pool).await.unwrap();
        let tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name LIKE 'background_%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tables, 3);
    }

    #[tokio::test]
    async fn failed_upgrade_rolls_back_ddl_and_preserves_previous_ledger() {
        let pool = empty_pool().await;
        initialize_previous(&pool).await;
        sqlx::query("CREATE TABLE background_tasks (keep TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(run(&pool).await.is_err());
        let version: i64 = sqlx::query_scalar("SELECT version FROM schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, PREVIOUS_VERSION);
        let batches: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE name='background_batches'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(batches, 0);
    }

    #[tokio::test]
    async fn persistent_store_opens_exact_previous_baseline_through_exclusive_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.sqlite");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        initialize_previous(&pool).await;
        pool.close().await;
        let store = crate::RuntimeStore::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        assert_eq!(
            store.data_compatibility().await.unwrap().schema_version,
            CURRENT_VERSION
        );
        let saved: String = sqlx::query_scalar("SELECT event_id FROM runtime_events")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(saved, "preserved");
    }

    #[tokio::test]
    async fn fresh_database_has_one_current_baseline_and_reopens_unchanged() {
        let pool = empty_pool().await;
        run(&pool).await.unwrap();
        let before: Vec<(i64, String, String, String)> =
            sqlx::query_as("SELECT * FROM schema_migrations")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].0, CURRENT_VERSION);
        assert_eq!(before[0].2, schema_checksum());
        run(&pool).await.unwrap();
        let after: Vec<(i64, String, String, String)> =
            sqlx::query_as("SELECT * FROM schema_migrations")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(before, after);
        for index in [
            "idx_runtime_events_model_history_session_sequence",
            "idx_context_snapshots_session_created",
            "idx_threads_session_unique",
            "idx_artifact_records_content",
        ] {
            let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name=?")
                .bind(index)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(exists, 1, "{index}");
        }
    }

    #[tokio::test]
    async fn old_future_and_legacy_checksum_are_rejected_without_refresh() {
        for (version, checksum) in [
            (1, "sha256:golutra-agent-v1-base-20260808"),
            (2, "sha256:golutra-agent-v2-legacy-columns-20260808"),
            (6, "old"),
            (7, "wrong_previous_checksum"),
            (CURRENT_VERSION + 1, "future"),
            (CURRENT_VERSION, "wrong"),
        ] {
            let pool = empty_pool().await;
            run(&pool).await.unwrap();
            sqlx::query("UPDATE schema_migrations SET version=?, checksum=?")
                .bind(version)
                .bind(checksum)
                .execute(&pool)
                .await
                .unwrap();
            assert!(run(&pool).await.unwrap_err().contains("data_unsupported"));
            let row: (i64, String) =
                sqlx::query_as("SELECT version, checksum FROM schema_migrations")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(row, (version, checksum.to_owned()));
        }
    }

    #[tokio::test]
    async fn unversioned_and_empty_ledger_databases_are_not_initialized() {
        for ledger in [false, true] {
            let pool = empty_pool().await;
            sqlx::query("CREATE TABLE old_data (value TEXT)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO old_data VALUES ('preserve me')")
                .execute(&pool)
                .await
                .unwrap();
            if ledger {
                sqlx::query(
                    "CREATE TABLE schema_migrations (version INTEGER, name TEXT, checksum TEXT)",
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            assert!(run(&pool).await.unwrap_err().contains("data_unsupported"));
            let data: String = sqlx::query_scalar("SELECT value FROM old_data")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(data, "preserve me");
            let tables: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE type='table'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(tables, if ledger { 2 } else { 1 });
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_openers_observe_one_complete_baseline() {
        let directory = tempfile::tempdir().unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let url = format!(
                "sqlite:{}",
                directory.path().join("runtime.sqlite").display()
            );
            tasks.spawn(async move { crate::RuntimeStore::connect(&url).await });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    }
}
