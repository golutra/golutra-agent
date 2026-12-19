//! Thread、session、fork、resume、rebind 与 rollout export 用例。

use super::*;
use golutra_agent_llm::PromptCacheScope;
use std::collections::HashSet;

const MAX_SESSION_WINDOW_COUNT: u32 = 500;

fn session_summary(thread: ThreadRecord) -> SessionSummary {
    SessionSummary {
        thread_id: thread.thread_id,
        session_id: thread.session_id,
        parent_thread_id: thread.parent_thread_id,
        forked_from_turn_id: thread.forked_from_turn_id,
        title: thread.title,
        preview: thread.preview,
        created_at: thread.created_at,
        updated_at: thread.updated_at,
        recency_at: thread.recency_at,
    }
}

impl RuntimeHost {
    pub(super) async fn prompt_cache_scope(
        &self,
        session_id: SessionId,
        delegated_task: bool,
    ) -> Result<PromptCacheScope, ClientError> {
        let Some(thread) = self
            .storage
            .repositories
            .threads
            .by_session(session_id)
            .await?
        else {
            return Ok(PromptCacheScope::session(session_id, None));
        };
        self.ensure_thread_in_workspace(&thread)?;
        self.ensure_thread_not_removed(&thread)?;
        let Some(parent_thread_id) = thread.parent_thread_id else {
            return Ok(PromptCacheScope::session(
                session_id,
                Some(thread.thread_id),
            ));
        };
        if parent_thread_id == thread.thread_id {
            return Err(ClientError::InvalidSession(
                "a prompt cache scope cannot inherit from its own thread".to_owned(),
            ));
        }
        let mut parent = self
            .storage
            .repositories
            .threads
            .by_id(parent_thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!(
                    "parent thread `{parent_thread_id}` for prompt cache scope was not found"
                ))
            })?;
        let mut visited = HashSet::from([thread.thread_id]);
        loop {
            if !visited.insert(parent.thread_id) {
                return Err(ClientError::InvalidSession(
                    "prompt cache scope contains a parent thread cycle".to_owned(),
                ));
            }
            self.ensure_thread_in_workspace(&parent)?;
            self.ensure_thread_not_removed(&parent)?;
            let Some(next_parent_thread_id) = parent.parent_thread_id else {
                break;
            };
            parent = self
                .storage
                .repositories
                .threads
                .by_id(next_parent_thread_id)
                .await?
                .ok_or_else(|| {
                    ClientError::InvalidSession(format!(
                        "parent thread `{next_parent_thread_id}` for prompt cache scope was not found"
                    ))
                })?;
        }
        let parent_cache_session_id = parent.session_id;
        if delegated_task {
            return Ok(PromptCacheScope::subagent(
                session_id,
                thread.thread_id,
                parent_cache_session_id,
            ));
        }
        if thread.forked_from_sequence_no.is_some() {
            return Ok(PromptCacheScope::fork(
                session_id,
                thread.thread_id,
                parent_cache_session_id,
            ));
        }
        Ok(PromptCacheScope::session(
            session_id,
            Some(thread.thread_id),
        ))
    }

    pub(super) async fn session_is_delegated_child(
        &self,
        session_id: SessionId,
    ) -> Result<bool, ClientError> {
        let thread = self
            .storage
            .repositories
            .threads
            .by_session(session_id)
            .await?;
        Ok(thread.is_some_and(|thread| {
            // Forked threads always persist their source sequence. A parent without a fork
            // boundary is the durable lineage marker for a host-created delegated child.
            thread.parent_thread_id.is_some() && thread.forked_from_sequence_no.is_none()
        }))
    }

    pub async fn list_threads(&self, limit: u32) -> Result<Vec<ThreadRecord>, ClientError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let workspace_root = self.workspace_root_string();
        let threads = self
            .storage
            .repositories
            .threads
            .list(workspace_root.as_deref(), limit)
            .await?
            .into_iter()
            .take(limit as usize)
            .collect();
        Ok(threads)
    }

    pub async fn session_page(
        &self,
        request: SessionPageRequest,
    ) -> Result<SessionPage, ClientError> {
        if request.limit == 0 || request.limit > MAX_SESSION_WINDOW_COUNT {
            return Err(ClientError::InvalidSession(format!(
                "session page limit must be between 1 and {MAX_SESSION_WINDOW_COUNT}"
            )));
        }
        let workspace_root = self.workspace_root_string();
        let mut records = self
            .storage
            .repositories
            .threads
            .page(
                workspace_root.as_deref(),
                request.cursor.as_ref(),
                request.limit.saturating_add(1),
            )
            .await?;
        let has_more = records.len() > request.limit as usize;
        if has_more {
            records.truncate(request.limit as usize);
        }
        let next_cursor = has_more.then(|| {
            records.last().map(|thread| SessionCursor {
                recency_at: thread.recency_at,
                thread_id: thread.thread_id,
            })
        });
        Ok(SessionPage {
            sessions: records.into_iter().map(session_summary).collect(),
            next_cursor: next_cursor.flatten(),
            has_more,
        })
    }

    pub async fn session_window(
        &self,
        request: SessionWindowRequest,
    ) -> Result<SessionWindow, ClientError> {
        if request.range.count == 0 || request.range.count > MAX_SESSION_WINDOW_COUNT {
            return Err(ClientError::InvalidSession(format!(
                "session window count must be between 1 and {MAX_SESSION_WINDOW_COUNT}"
            )));
        }
        if request.range.direction == SessionRangeDirection::Single && request.range.count != 1 {
            return Err(ClientError::InvalidSession(
                "single session window must have count 1".to_owned(),
            ));
        }
        let anchor = self
            .storage
            .repositories
            .threads
            .by_id(request.anchor_thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!(
                    "thread `{}` not found",
                    request.anchor_thread_id
                ))
            })?;
        self.ensure_thread_in_workspace(&anchor)?;
        self.ensure_thread_not_removed(&anchor)?;
        if anchor.archived {
            return Err(ClientError::InvalidSession(format!(
                "thread `{}` is archived",
                request.anchor_thread_id
            )));
        }
        let workspace_root = self.workspace_root_string();
        let records = self
            .storage
            .repositories
            .threads
            .window(
                workspace_root.as_deref(),
                &anchor,
                request.range.direction,
                request.range.count,
            )
            .await?;
        Ok(SessionWindow {
            anchor_thread_id: request.anchor_thread_id,
            range: request.range,
            reached_boundary: records.len() < request.range.count as usize,
            sessions: records.into_iter().map(session_summary).collect(),
        })
    }

    pub async fn thread_for_session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<ThreadRecord>, ClientError> {
        let thread = self
            .storage
            .repositories
            .threads
            .by_session(session_id)
            .await?;
        if let Some(thread) = &thread {
            self.ensure_thread_in_workspace(thread)?;
            self.ensure_thread_not_removed(thread)?;
        }
        Ok(thread)
    }

    pub async fn resume_thread(&self, thread_id: ThreadId) -> Result<ThreadRecord, ClientError> {
        let thread = self
            .storage
            .repositories
            .threads
            .by_id(thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!("thread `{thread_id}` not found"))
            })?;
        self.ensure_thread_in_workspace(&thread)?;
        self.ensure_thread_not_removed(&thread)?;
        Ok(thread)
    }

    pub async fn fork_thread(
        &self,
        thread_id: ThreadId,
        from_turn_id: Option<TurnId>,
    ) -> Result<ThreadRecord, ClientError> {
        self.fork_thread_at(thread_id, from_turn_id, false).await
    }

    /// Create an editable branch containing only history before the selected prompt.
    pub async fn fork_thread_before_turn(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<ThreadRecord, ClientError> {
        self.fork_thread_at(thread_id, Some(turn_id), true).await
    }

    async fn fork_thread_at(
        &self,
        thread_id: ThreadId,
        from_turn_id: Option<TurnId>,
        before_turn: bool,
    ) -> Result<ThreadRecord, ClientError> {
        let parent = self
            .storage
            .repositories
            .threads
            .by_id(thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!("thread `{thread_id}` not found"))
            })?;
        self.ensure_thread_in_workspace(&parent)?;
        self.ensure_thread_not_removed(&parent)?;
        let parent_state = self
            .storage
            .repositories
            .projections
            .state(parent.session_id, None)
            .await?;
        if is_active_status(parent_state.task_status) {
            return Err(ClientError::InvalidSession(format!(
                "thread `{thread_id}` cannot be forked while its task is active"
            )));
        }
        let parent_events = self
            .storage
            .repositories
            .events
            .load(parent.session_id, None, None)
            .await?;
        let (through_sequence_no, excluded_events) = match from_turn_id {
            Some(turn_id) => fork_history_boundary(&parent_events, turn_id, before_turn)?,
            None => (
                parent_events
                    .last()
                    .map(|event| event.sequence_no)
                    .unwrap_or_default(),
                HashSet::new(),
            ),
        };
        let now = chrono::Utc::now();
        let child_thread_id = ThreadId::new();
        let child_session_id = SessionId::new();
        let child = ThreadRecord {
            thread_id: child_thread_id,
            session_id: child_session_id,
            parent_thread_id: Some(parent.thread_id),
            forked_from_turn_id: from_turn_id,
            forked_from_sequence_no: Some(through_sequence_no),
            workspace_root: parent.workspace_root.clone(),
            rebound_from_workspace_root: None,
            rollout_path: self
                .runtime_paths
                .as_ref()
                .map(|paths| paths.rollout_path(child_thread_id).display().to_string()),
            // 历史编辑分支共享根会话的可读标题，避免连续回退后出现
            // `Fork of Fork of ...`，真实 parent/thread lineage 仍由 ID 字段保存。
            title: history_fork_title(&parent.title),
            preview: parent.preview.clone(),
            created_at: now,
            updated_at: now,
            recency_at: now,
            archived: false,
            removed: false,
        };
        let _writer = self.execution.event_writer.lock().await;
        let forked_events = self
            .storage
            .repositories
            .threads
            .fork_excluding(
                &child,
                parent.session_id,
                through_sequence_no,
                &excluded_events,
            )
            .await?;
        for event in &forked_events {
            self.publish_live_event(event.clone());
        }
        drop(_writer);
        let child_state = self
            .storage
            .repositories
            .projections
            .state(child.session_id, None)
            .await?;
        if is_active_status(child_state.task_status) {
            self.record_event(host_event(
                self.next_sequence_no(),
                child.session_id,
                child_state.active_task_id,
                RuntimeEventType::TaskCompleted,
                RuntimeEventSource::Runtime,
                json!({
                    "summary": "fork history closed at the selected turn boundary",
                    "status": TaskStatus::Completed,
                    "fork_boundary": true,
                }),
            ))
            .await?;
        }
        self.record_event(host_event(
            self.next_sequence_no(),
            child.session_id,
            None,
            RuntimeEventType::ThreadForked,
            RuntimeEventSource::Runtime,
            json!({
                "summary": format!("thread forked from {}", parent.thread_id),
                "parent_thread_id": parent.thread_id,
                "forked_from_turn_id": from_turn_id,
                "forked_from_sequence_no": through_sequence_no,
                "before_turn": before_turn,
            }),
        ))
        .await?;
        self.rebuild_thread_rollout(&child).await?;
        Ok(child)
    }

    pub async fn export_thread_rollout(
        &self,
        thread_id: ThreadId,
    ) -> Result<RolloutExport, ClientError> {
        let mut thread = self
            .storage
            .repositories
            .threads
            .by_id(thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!("thread `{thread_id}` not found"))
            })?;
        self.ensure_thread_in_workspace(&thread)?;
        self.ensure_thread_rollout_path(&mut thread).await?;
        let _writer = self.execution.event_writer.lock().await;
        let events = self
            .storage
            .repositories
            .events
            .load(thread.session_id, None, None)
            .await?;
        let lines = events
            .iter()
            .map(|event| rollout_line(&thread, event))
            .collect::<Result<Vec<_>, _>>()?;
        let last_sequence_no = events.last().map(|event| event.sequence_no);
        let event_count = events.len();
        let exports_dir = self
            .runtime_paths
            .as_ref()
            .map(|paths| paths.rollouts_dir.join("exports"))
            .ok_or_else(|| {
                ClientError::InvalidSession("rollout export requires a durable runtime".to_owned())
            })?;
        ensure_private_dir(&exports_dir)?;
        let path = exports_dir.join(format!(
            "{}-{}-{}.jsonl",
            thread.thread_id,
            last_sequence_no.unwrap_or_default(),
            Uuid::now_v7()
        ));
        let export_path = path.display().to_string();
        let writer = RolloutWriter::acquire(path).await?;
        run_blocking(move || writer.replace(&lines)).await??;
        Ok(RolloutExport {
            thread_id: thread.thread_id,
            session_id: thread.session_id,
            path: export_path,
            event_count,
            last_sequence_no,
        })
    }

    pub async fn rebind_thread(
        &self,
        thread_id: ThreadId,
        from_workspace_root: impl AsRef<Path>,
    ) -> Result<ThreadRebindResult, ClientError> {
        let new_workspace_root = self.workspace_root_string().ok_or_else(|| {
            ClientError::InvalidSession("thread rebind requires a cwd runtime".to_owned())
        })?;
        let source_workspace_root = normalize_rebind_source(from_workspace_root.as_ref())?;
        let from_workspace_root = source_workspace_root.display().to_string();
        let mut thread = self
            .storage
            .repositories
            .threads
            .by_id(thread_id)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidSession(format!("thread `{thread_id}` not found"))
            })?;
        if thread.workspace_root.as_deref() != Some(from_workspace_root.as_str()) {
            return Err(ClientError::InvalidSession(format!(
                "thread `{thread_id}` belongs to `{}`, not `{from_workspace_root}`",
                thread.workspace_root.as_deref().unwrap_or("<none>")
            )));
        }
        self.ensure_thread_not_removed(&thread)?;
        let state = self
            .storage
            .repositories
            .projections
            .state(thread.session_id, None)
            .await?;
        if is_active_status(state.task_status) {
            return Err(ClientError::InvalidSession(format!(
                "thread `{thread_id}` cannot be rebound while its task is active"
            )));
        }
        // The terminal event is persisted by the worker before its supervisor removes the
        // in-process control and releases the session lease. Wait for that local cleanup so a
        // caller that observes the terminal projection cannot race its own runtime's lease.
        self.wait_for_finishing_task_control(thread.session_id)
            .await?;
        let lease_deadline = Instant::now() + TASK_CONTROL_CLEANUP_TIMEOUT;
        let _lease = loop {
            match self.try_acquire_session_lease(thread.session_id)? {
                SessionLeaseAttempt::Acquired(lease) => break lease,
                SessionLeaseAttempt::Busy if Instant::now() >= lease_deadline => {
                    return Err(ClientError::InvalidSession(format!(
                        "thread `{thread_id}` is owned by another runtime"
                    )));
                }
                SessionLeaseAttempt::Busy => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        let expected_old_rollout_path = self.runtime_paths.as_ref().map(|paths| {
            rollout_path_for_workspace(paths, &source_workspace_root, thread.thread_id)
        });
        let old_rollout_path = match (&thread.rollout_path, expected_old_rollout_path) {
            (Some(configured), Some(expected)) if Path::new(configured) == expected => {
                Some(expected)
            }
            (Some(configured), Some(expected)) => {
                return Err(ClientError::InvalidSession(format!(
                    "thread `{thread_id}` rollout path `{configured}` does not match source workspace path `{}`",
                    expected.display()
                )));
            }
            (Some(_), None) => {
                return Err(ClientError::InvalidSession(
                    "thread rebind requires durable runtime paths".to_owned(),
                ));
            }
            (None, _) => None,
        };
        thread.workspace_root = Some(new_workspace_root.clone());
        thread.rebound_from_workspace_root = Some(from_workspace_root.clone());
        thread.rollout_path = self
            .runtime_paths
            .as_ref()
            .map(|paths| paths.rollout_path(thread.thread_id).display().to_string());
        thread.updated_at = chrono::Utc::now();
        thread.recency_at = thread.updated_at;
        self.storage.repositories.threads.upsert(&thread).await?;
        let rollout = self.rebuild_thread_rollout(&thread).await?;
        self.record_event(host_event(
            self.next_sequence_no(),
            thread.session_id,
            state.active_task_id,
            RuntimeEventType::ThreadRebound,
            RuntimeEventSource::Runtime,
            json!({
                "summary": format!("thread rebound from {from_workspace_root} to {new_workspace_root}"),
                "thread_id": thread.thread_id,
                "from_workspace_root": from_workspace_root,
                "to_workspace_root": new_workspace_root,
                "checkpoint_compatibility": "historical_only",
            }),
        ))
        .await?;
        if let Some(old_path) = old_rollout_path
            && thread.rollout_path.as_deref() != Some(old_path.to_string_lossy().as_ref())
            && old_path.exists()
        {
            fs::remove_file(&old_path)
                .map_err(|error| ClientError::Io(format!("{}: {error}", old_path.display())))?;
        }
        Ok(ThreadRebindResult {
            thread,
            previous_workspace_root: from_workspace_root,
            rollout_rebuilt: rollout.event_count > 0,
            checkpoint_compatibility: "historical_only".to_owned(),
        })
    }

    pub(super) async fn upsert_current_thread(
        &self,
        session_id: SessionId,
        payload: &Value,
    ) -> Result<(), ClientError> {
        let now = chrono::Utc::now();
        let existing = self
            .storage
            .repositories
            .threads
            .by_session(session_id)
            .await?;
        if let Some(existing) = &existing {
            self.ensure_thread_in_workspace(existing)?;
            self.ensure_thread_not_removed(existing)?;
        }
        let payload_thread_id = thread_id_from_payload(payload);
        if let (Some(existing), Some(payload_thread_id)) = (&existing, payload_thread_id)
            && existing.thread_id != payload_thread_id
        {
            return Err(ClientError::InvalidSession(format!(
                "session `{session_id}` already belongs to thread `{}`",
                existing.thread_id
            )));
        }
        let payload_thread = match payload_thread_id {
            Some(thread_id) => self.storage.repositories.threads.by_id(thread_id).await?,
            None => None,
        };
        if let Some(payload_thread) = &payload_thread {
            self.ensure_thread_in_workspace(payload_thread)?;
            self.ensure_thread_not_removed(payload_thread)?;
        }
        if let Some(payload_thread) = &payload_thread
            && payload_thread.session_id != session_id
        {
            return Err(ClientError::InvalidSession(format!(
                "thread `{}` belongs to another session",
                payload_thread.thread_id
            )));
        }
        let payload_parent_thread_id = if payload.get("_parent_thread_id").is_some() {
            Some(parent_thread_id_from_payload(payload).ok_or_else(|| {
                ClientError::InvalidSession(
                    "_parent_thread_id must be a valid thread id".to_owned(),
                )
            })?)
        } else {
            None
        };
        let source_thread = existing.as_ref().or(payload_thread.as_ref());
        let thread_id = source_thread
            .map(|thread| thread.thread_id)
            .or(payload_thread_id)
            .unwrap_or_else(|| {
                if session_id == self.default_session_id {
                    self.default_thread_id
                } else {
                    ThreadId::new()
                }
            });
        if let Some(parent_thread_id) = payload_parent_thread_id
            && parent_thread_id == thread_id
        {
            return Err(ClientError::InvalidSession(
                "a thread cannot be its own parent".to_owned(),
            ));
        }
        let parent_thread = match payload_parent_thread_id {
            Some(parent_thread_id) => Some(
                self.storage
                    .repositories
                    .threads
                    .by_id(parent_thread_id)
                    .await?
                    .ok_or_else(|| {
                        ClientError::InvalidSession(format!(
                            "parent thread `{parent_thread_id}` was not found"
                        ))
                    })?,
            ),
            None => None,
        };
        if let Some(parent_thread) = &parent_thread {
            self.ensure_thread_in_workspace(parent_thread)?;
            self.ensure_thread_not_removed(parent_thread)?;
        }
        if let Some(existing_parent_thread_id) =
            source_thread.and_then(|thread| thread.parent_thread_id)
            && payload_parent_thread_id.is_some_and(|parent| parent != existing_parent_thread_id)
        {
            return Err(ClientError::InvalidSession(format!(
                "thread `{thread_id}` cannot change its parent thread"
            )));
        }
        let parent_thread_id = source_thread
            .and_then(|thread| thread.parent_thread_id)
            .or(payload_parent_thread_id);
        let thread = ThreadRecord {
            thread_id,
            session_id,
            parent_thread_id,
            forked_from_turn_id: source_thread.and_then(|thread| thread.forked_from_turn_id),
            forked_from_sequence_no: source_thread
                .and_then(|thread| thread.forked_from_sequence_no),
            workspace_root: self.workspace_root_string(),
            rebound_from_workspace_root: source_thread
                .and_then(|thread| thread.rebound_from_workspace_root.clone()),
            rollout_path: source_thread
                .and_then(|thread| thread.rollout_path.clone())
                .or_else(|| {
                    self.runtime_paths
                        .as_ref()
                        .map(|paths| paths.rollout_path(thread_id).display().to_string())
                }),
            title: thread_title_for_prompt(source_thread, payload),
            preview: preview_from_payload(payload),
            created_at: source_thread.map(|thread| thread.created_at).unwrap_or(now),
            updated_at: now,
            recency_at: now,
            archived: false,
            removed: false,
        };
        self.storage.repositories.threads.upsert(&thread).await?;
        Ok(())
    }
}

/// 将旧数据或上游传入的递归分支标题压平到单层展示名。
fn history_fork_title(parent_title: &str) -> String {
    let mut base = parent_title.trim();
    while let Some(rest) = base.strip_prefix("Fork of ") {
        base = rest.trim_start();
    }
    format!("Fork of {base}")
}

/// 匹配顶层 turn id 和因历史恢复写入的 causal_context.turn_id，兼容旧事件格式。
fn event_matches_turn(event: &RuntimeEvent, turn_id: TurnId) -> bool {
    event.turn_id == Some(turn_id) || event.causal_context.turn_id == Some(turn_id)
}

fn event_command_id(event: &RuntimeEvent) -> Option<String> {
    event
        .payload
        .get("command_id")
        .and_then(Value::as_str)
        .or_else(|| {
            event
                .payload
                .pointer("/payload/command_id")
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
}

fn validate_before_turn_boundary(
    events: &[RuntimeEvent],
    turn_id: TurnId,
) -> Result<(), ClientError> {
    let matching = events
        .iter()
        .filter(|event| event_matches_turn(event, turn_id))
        .collect::<Vec<_>>();
    if matching.is_empty() {
        return Ok(());
    }
    if matching.iter().any(|event| {
        event
            .payload
            .get("steer")
            .and_then(Value::as_bool)
            .or_else(|| {
                event
                    .payload
                    .pointer("/payload/steer")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
    }) {
        return Err(ClientError::InvalidSession(
            "the selected prompt is a steer and cannot be branched independently".to_owned(),
        ));
    }
    let has_started = matching
        .iter()
        .any(|event| event.event_type == RuntimeEventType::TurnStarted);
    // 一个 task 可消费多轮队列输入，终态属于最后一轮；后续同 task 的终态
    // 或下一轮开始也证明当前轮已经交接，不能要求每轮都有 TaskCompleted。
    let has_terminal = matching.iter().any(|source| {
        events.iter().any(|event| {
            event.sequence_no >= source.sequence_no
                && event.task_id == source.task_id
                && (event.event_type.is_task_terminal()
                    || (event.event_type == RuntimeEventType::TurnStarted
                        && !event_matches_turn(event, turn_id)))
        }) || source.event_type == RuntimeEventType::TurnCancelled
    });
    if has_started && !has_terminal {
        return Err(ClientError::InvalidSession(
            "the selected prompt belongs to a turn that is still in progress".to_owned(),
        ));
    }
    Ok(())
}

/// 按消费顺序截取对话，不能以入队时间截断前一轮尚未完成的工具/回复。
fn fork_history_boundary(
    events: &[RuntimeEvent],
    turn_id: TurnId,
    before: bool,
) -> Result<(u64, HashSet<EventId>), ClientError> {
    if before {
        validate_before_turn_boundary(events, turn_id)?;
    }
    let activations = turn_activations(events);
    let steers = events
        .iter()
        .filter(|event| {
            event
                .payload
                .get("steer")
                .or_else(|| event.payload.pointer("/payload/steer"))
                .and_then(Value::as_bool)
                == Some(true)
        })
        .filter_map(|event| event.turn_id.or(event.causal_context.turn_id))
        .collect::<HashSet<_>>();
    let selected = *activations.get(&turn_id).ok_or_else(|| {
        ClientError::InvalidSession(format!("turn `{turn_id}` was not found in thread"))
    })?;
    let through = if before {
        selected.saturating_sub(1)
    } else {
        activations
            .iter()
            .filter(|(id, sequence)| {
                **id != turn_id && !steers.contains(id) && **sequence > selected
            })
            .map(|(_, sequence)| *sequence)
            .min()
            .map(|sequence| sequence.saturating_sub(1))
            .unwrap_or_else(|| events.last().map(|event| event.sequence_no).unwrap_or(0))
    };
    let consumed = events
        .iter()
        .filter(|event| {
            matches!(
                event.event_type,
                RuntimeEventType::TaskCreated | RuntimeEventType::TurnStarted
            )
        })
        .filter_map(|event| event.turn_id.or(event.causal_context.turn_id))
        .collect::<HashSet<_>>();
    let excluded_turns = activations
        .iter()
        .filter(|(id, activation)| **activation > through || !consumed.contains(id))
        .map(|(id, _)| *id)
        .collect::<HashSet<_>>();
    let excluded_commands = events
        .iter()
        .filter(|event| {
            event
                .turn_id
                .or(event.causal_context.turn_id)
                .is_some_and(|id| excluded_turns.contains(&id))
        })
        .filter_map(event_command_id)
        .collect::<HashSet<_>>();
    let excluded_events = events
        .iter()
        .filter(|event| {
            event
                .turn_id
                .or(event.causal_context.turn_id)
                .is_some_and(|id| excluded_turns.contains(&id))
                || event_command_id(event).is_some_and(|id| excluded_commands.contains(&id))
        })
        .map(|event| event.id)
        .collect();
    Ok((through, excluded_events))
}

fn turn_activations(events: &[RuntimeEvent]) -> HashMap<TurnId, u64> {
    let commands = events
        .iter()
        .filter(|event| event.event_type == RuntimeEventType::CommandReceived)
        .filter_map(|event| event_command_id(event).map(|id| (id, event.sequence_no)))
        .collect::<HashMap<_, _>>();
    let mut activations = HashMap::new();
    let mut queued = HashSet::new();
    for event in events {
        let Some(id) = event.turn_id.or(event.causal_context.turn_id) else {
            continue;
        };
        let sequence = event_command_id(event)
            .and_then(|id| commands.get(&id).copied())
            .unwrap_or(event.sequence_no);
        activations.entry(id).or_insert(sequence);
        match event.event_type {
            RuntimeEventType::TurnQueued => {
                queued.insert(id);
            }
            RuntimeEventType::TurnStarted => {
                activations.insert(id, event.sequence_no);
                queued.remove(&id);
            }
            _ => {}
        }
    }
    // 未消费/取消的队列输入没有可执行边界，放在已完成历史尾部；不能切断当时活动的工具调用。
    let end = events
        .last()
        .map(|event| event.sequence_no.saturating_add(1))
        .unwrap_or(0);
    for id in queued {
        activations.insert(id, end);
    }
    activations
}
