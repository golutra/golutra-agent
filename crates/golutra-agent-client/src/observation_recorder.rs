//! Bounded ingress for AgentLoop observations.
//!
//! Provider stream deltas are high-frequency live signals that can be
//! coalesced. Terminal states, tool results, and checkpoints are durable facts
//! that must be retained. This module owns ingress ordering, capacity, and
//! coalescing semantics; it does not convert observations into RuntimeEvents.

use std::{
    collections::VecDeque,
    io::Write,
    mem::size_of,
    sync::{Arc, Mutex},
};

use golutra_agent_core::{ProviderRequestId, ToolCallId, ToolProgress};
use golutra_agent_llm::ProviderStreamEvent;
use golutra_agent_runtime::RuntimeObservation;
use golutra_agent_tools::{
    ArtifactContent, FileBeforeImage, MAX_TOOL_ARTIFACT_CONTENT_BYTES,
    MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES, ToolExecutionReport,
};
use serde::Serialize;
use tokio::sync::{Notify, oneshot};

/// The synchronous observation seam cannot await a bounded durable queue
/// without risking a runtime-thread deadlock. Both lanes therefore have hard
/// count and byte limits; overload is reported to the owning task so a durable
/// fact is never silently discarded.
const MAX_PENDING_LIVE_OBSERVATIONS: usize = 512;
const MAX_PENDING_COMMANDS: usize = 4_096;
// A shell/delegation completion may retain 32 MiB on each side of its
// workspace snapshot plus a bounded raw artifact. The remaining 64 MiB keeps
// the prior backlog allowance available while that terminal fact is queued.
const MAX_PENDING_COMMAND_BYTES: usize = 2 * MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES
    + 2 * MAX_TOOL_ARTIFACT_CONTENT_BYTES
    + 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CoalescingSummary {
    /// Number of deltas replaced by this observation instead of persisted.
    pub(crate) omitted_events: u32,
    /// UTF-8 bytes or tool-call identifier bytes represented by omitted deltas.
    pub(crate) omitted_bytes: u64,
}

#[derive(Debug)]
pub(crate) enum ObservationCommand {
    Event {
        observation: Box<RuntimeObservation>,
        coalescing: CoalescingSummary,
        bytes: usize,
    },
    Flush(oneshot::Sender<Result<(), ObservationSendError>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservationSendError {
    Closed,
    Overloaded,
}

impl std::fmt::Display for ObservationSendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Closed => "observation recorder is closed",
            Self::Overloaded => "observation recorder queue is overloaded",
        })
    }
}

impl std::error::Error for ObservationSendError {}

#[derive(Debug)]
pub(crate) struct ObservationSender {
    queue: Arc<ObservationQueue>,
}

#[derive(Debug)]
pub(crate) struct ObservationReceiver {
    queue: Arc<ObservationQueue>,
}

#[derive(Debug)]
struct ObservationQueue {
    state: Mutex<QueueState>,
    notify: Notify,
}

#[derive(Debug)]
struct QueueState {
    /// Required/supporting observations and flushed live observations. This
    /// lane is lossless up to the hard queue limits; beyond them the sender
    /// receives `Overloaded` and the owning task is cancelled.
    commands: VecDeque<ObservationCommand>,
    pending_live: VecDeque<PendingLive>,
    command_bytes: usize,
    pending_live_bytes: usize,
    limits: QueueLimits,
    sender_count: usize,
    closed: bool,
}

#[derive(Debug, Clone, Copy)]
struct QueueLimits {
    max_commands: usize,
    max_bytes: usize,
    max_pending_live: usize,
}

#[derive(Debug)]
struct PendingLive {
    key: LiveKey,
    observation: Box<RuntimeObservation>,
    coalescing: CoalescingSummary,
    bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveKey {
    ProviderStream(StreamKey),
    ToolProgress(ToolCallId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamKey {
    request_id: ProviderRequestId,
    provider_id: String,
    model_id: String,
}

pub(crate) fn channel() -> (ObservationSender, ObservationReceiver) {
    channel_with_limits(QueueLimits {
        max_commands: MAX_PENDING_COMMANDS,
        max_bytes: MAX_PENDING_COMMAND_BYTES,
        max_pending_live: MAX_PENDING_LIVE_OBSERVATIONS,
    })
}

fn channel_with_limits(limits: QueueLimits) -> (ObservationSender, ObservationReceiver) {
    let queue = Arc::new(ObservationQueue {
        state: Mutex::new(QueueState {
            commands: VecDeque::new(),
            pending_live: VecDeque::with_capacity(limits.max_pending_live),
            command_bytes: 0,
            pending_live_bytes: 0,
            limits,
            sender_count: 1,
            closed: false,
        }),
        notify: Notify::new(),
    });
    (
        ObservationSender {
            queue: queue.clone(),
        },
        ObservationReceiver { queue },
    )
}

impl Clone for ObservationSender {
    fn clone(&self) -> Self {
        let mut state = self.lock_state();
        state.sender_count = state
            .sender_count
            .checked_add(1)
            .expect("observation sender count overflow");
        drop(state);
        Self {
            queue: self.queue.clone(),
        }
    }
}

impl ObservationSender {
    pub(crate) fn send(&self, observation: RuntimeObservation) -> Result<(), ObservationSendError> {
        let cost = observation_cost(&observation);
        let mut state = self.lock_state();
        if state.closed {
            return Err(ObservationSendError::Closed);
        }
        let result = if let Some(key) = live_key(&observation) {
            self.push_live(&mut state, key, Box::new(observation), cost)
        } else {
            self.push_lossless(
                &mut state,
                ObservationCommand::Event {
                    observation: Box::new(observation),
                    coalescing: CoalescingSummary::default(),
                    bytes: cost.total,
                },
            )
        };
        drop(state);
        self.queue.notify.notify_one();
        result
    }

    pub(crate) async fn flush(&self) -> Result<(), ObservationSendError> {
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.lock_state();
            if state.closed {
                return Err(ObservationSendError::Closed);
            }
            self.push_lossless(&mut state, ObservationCommand::Flush(sender))?;
        }
        self.queue.notify.notify_one();
        receiver.await.map_err(|_| ObservationSendError::Closed)?
    }

    /// Close ingress and move the final pending live observations into order.
    pub(crate) fn close(&self) -> Result<(), ObservationSendError> {
        let mut state = self.lock_state();
        if state.closed {
            return Ok(());
        }
        self.close_state(&mut state);
        drop(state);
        self.queue.notify.notify_waiters();
        Ok(())
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push_live(
        &self,
        state: &mut QueueState,
        key: LiveKey,
        observation: Box<RuntimeObservation>,
        cost: ObservationCost,
    ) -> Result<(), ObservationSendError> {
        if let Some(index) = state
            .pending_live
            .iter()
            .position(|pending| pending.key == key)
        {
            let current = &state.pending_live[index];
            if provider_stream_kinds_differ(&current.observation, &observation) {
                if !fits_limits(state, 1, cost.total) {
                    return Err(ObservationSendError::Overloaded);
                }
                let pending = state
                    .pending_live
                    .remove(index)
                    .expect("live observation index must remain valid");
                state.pending_live_bytes = state.pending_live_bytes.saturating_sub(pending.bytes);
                self.enqueue_live(state, pending);
                state.pending_live.push_back(PendingLive {
                    key,
                    observation,
                    coalescing: CoalescingSummary::default(),
                    bytes: cost.total,
                });
                state.pending_live_bytes = state.pending_live_bytes.saturating_add(cost.total);
                return Ok(());
            }
            let current_bytes = current.bytes;
            let next_bytes = cost
                .append
                .map_or(cost.total, |delta| current_bytes.saturating_add(delta));
            if !fits_limits(state, 0, next_bytes.saturating_sub(current_bytes)) {
                return Err(ObservationSendError::Overloaded);
            }
            // A replacement is a new ingress event. Move it to the back so a
            // coalesced provider stream cannot jump ahead of an intervening
            // tool/provider key that was observed later.
            let mut pending = state
                .pending_live
                .remove(index)
                .expect("live observation index must remain valid");
            pending.coalescing.omitted_events = pending.coalescing.omitted_events.saturating_add(1);
            if cost.append.is_some() {
                merge_provider_stream_deltas(&mut pending.observation, *observation);
            } else {
                let omitted_bytes = live_event_bytes(&pending.observation);
                pending.coalescing.omitted_bytes = pending
                    .coalescing
                    .omitted_bytes
                    .saturating_add(omitted_bytes);
                pending.observation = observation;
            }
            state.pending_live_bytes = state
                .pending_live_bytes
                .saturating_sub(current_bytes)
                .saturating_add(next_bytes);
            pending.bytes = next_bytes;
            state.pending_live.push_back(pending);
            return Ok(());
        }

        if !fits_limits(state, 1, cost.total) {
            return Err(ObservationSendError::Overloaded);
        }
        if state.pending_live.len() >= state.limits.max_pending_live
            && let Some(oldest) = state.pending_live.pop_front()
        {
            state.pending_live_bytes = state.pending_live_bytes.saturating_sub(oldest.bytes);
            self.enqueue_live(state, oldest);
        }
        state.pending_live.push_back(PendingLive {
            key,
            observation,
            coalescing: CoalescingSummary::default(),
            bytes: cost.total,
        });
        state.pending_live_bytes = state.pending_live_bytes.saturating_add(cost.total);
        Ok(())
    }

    fn push_lossless(
        &self,
        state: &mut QueueState,
        command: ObservationCommand,
    ) -> Result<(), ObservationSendError> {
        let bytes = command_bytes(&command);
        if !fits_limits(state, 1, bytes) {
            return Err(ObservationSendError::Overloaded);
        }
        self.flush_pending_live(state);
        state.commands.push_back(command);
        state.command_bytes = state.command_bytes.saturating_add(bytes);
        Ok(())
    }

    fn flush_pending_live(&self, state: &mut QueueState) {
        while let Some(pending) = state.pending_live.pop_front() {
            state.pending_live_bytes = state.pending_live_bytes.saturating_sub(pending.bytes);
            self.enqueue_live(state, pending);
        }
    }

    fn enqueue_live(&self, state: &mut QueueState, pending: PendingLive) {
        state.command_bytes = state.command_bytes.saturating_add(pending.bytes);
        state.commands.push_back(ObservationCommand::Event {
            observation: pending.observation,
            coalescing: pending.coalescing,
            bytes: pending.bytes,
        });
    }

    fn close_state(&self, state: &mut QueueState) {
        state.closed = true;
        self.flush_pending_live(state);
    }
}

fn provider_stream_kinds_differ(current: &RuntimeObservation, next: &RuntimeObservation) -> bool {
    matches!((current, next), (
        RuntimeObservation::ProviderStreamed { event: a, .. },
        RuntimeObservation::ProviderStreamed { event: b, .. }
    ) if std::mem::discriminant(a) != std::mem::discriminant(b))
}

fn merge_provider_stream_deltas(current: &mut RuntimeObservation, next: RuntimeObservation) {
    match (current, next) {
        (
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::TextDelta { text: current },
                ..
            },
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::TextDelta { text: next },
                ..
            },
        )
        | (
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::ReasoningDelta { text: current },
                ..
            },
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::ReasoningDelta { text: next },
                ..
            },
        ) => current.push_str(&next),
        _ => unreachable!("provider stream merge variants were checked before merging"),
    }
}

impl Drop for ObservationSender {
    fn drop(&mut self) {
        let mut state = self.lock_state();
        state.sender_count = state.sender_count.saturating_sub(1);
        let closed_by_drop = state.sender_count == 0 && !state.closed;
        if closed_by_drop {
            self.close_state(&mut state);
        }
        drop(state);
        if closed_by_drop {
            self.queue.notify.notify_waiters();
        }
    }
}

impl ObservationReceiver {
    pub(crate) async fn next(&self) -> Option<ObservationCommand> {
        loop {
            let notified = self.queue.notify.notified();
            tokio::pin!(notified);
            // 先登记等待再检查队列，避免生产者在检查窗口内通知后被遗漏。
            notified.as_mut().enable();
            match self.try_next() {
                QueuePoll::Command(command) => return Some(command),
                QueuePoll::Closed => return None,
                QueuePoll::Wait => {
                    // The notification future was registered before inspecting
                    // the state, so a concurrent sender cannot be missed here.
                    notified.await;
                }
            }
        }
    }

    fn try_next(&self) -> QueuePoll {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(command) = state.commands.pop_front() {
            state.command_bytes = state.command_bytes.saturating_sub(command_bytes(&command));
            return QueuePoll::Command(command);
        }
        if state.closed {
            return QueuePoll::Closed;
        }
        if let Some(pending) = state.pending_live.pop_front() {
            state.pending_live_bytes = state.pending_live_bytes.saturating_sub(pending.bytes);
            return QueuePoll::Command(ObservationCommand::Event {
                observation: pending.observation,
                coalescing: pending.coalescing,
                bytes: pending.bytes,
            });
        }
        QueuePoll::Wait
    }
}

impl Drop for ObservationReceiver {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.pending_live.clear();
        while let Some(command) = state.commands.pop_front() {
            if let ObservationCommand::Flush(sender) = command {
                let _ = sender.send(Err(ObservationSendError::Closed));
            }
        }
        drop(state);
        self.queue.notify.notify_waiters();
    }
}

enum QueuePoll {
    Command(ObservationCommand),
    Closed,
    Wait,
}

fn fits_limits(state: &QueueState, additional_commands: usize, additional_bytes: usize) -> bool {
    state
        .commands
        .len()
        .saturating_add(state.pending_live.len())
        .saturating_add(additional_commands)
        <= state.limits.max_commands
        && state
            .command_bytes
            .saturating_add(state.pending_live_bytes)
            .saturating_add(additional_bytes)
            <= state.limits.max_bytes
}

fn command_bytes(command: &ObservationCommand) -> usize {
    match command {
        ObservationCommand::Event { bytes, .. } => *bytes,
        ObservationCommand::Flush(_) => 0,
    }
}

struct ObservationCost {
    total: usize,
    // 仅同类型文本增量可以追加。锁外一次计算转义后的净增长，不重复计入 JSON 引号。
    append: Option<usize>,
}

fn observation_cost(observation: &RuntimeObservation) -> ObservationCost {
    let mut append = None;
    let dynamic_bytes = match observation {
        RuntimeObservation::StepStarted(step) => structured_bytes(step),
        RuntimeObservation::StepCompleted(completion) => structured_bytes(&(
            &completion.snapshot,
            &completion.fingerprint,
            completion.made_progress,
            completion.made_material_progress,
            completion.repeated_no_progress,
            completion.correction_no_progress_steps,
            completion.correction_no_progress_elapsed_ms,
            &completion.advisory,
            completion.should_stop,
            &completion.stop_reason,
        )),
        RuntimeObservation::StepCheckpointed(checkpoint) => structured_bytes(checkpoint),
        RuntimeObservation::ContextBuilt {
            contributors,
            planned_input_tokens,
        } => structured_bytes(&(contributors, planned_input_tokens)),
        RuntimeObservation::ContextCompacted {
            original_input_tokens,
            planned_input_tokens,
            trimmed_contributors,
        } => structured_bytes(&(
            original_input_tokens,
            planned_input_tokens,
            trimmed_contributors,
        )),
        RuntimeObservation::ContextCompactionStarted {
            compaction_id,
            original_input_tokens,
            budget_limit,
        } => structured_bytes(&(compaction_id, original_input_tokens, budget_limit)),
        RuntimeObservation::ContextAutoCompacted(record) => structured_bytes(record),
        RuntimeObservation::ContextCompactionFailed {
            compaction_id,
            planned_input_tokens,
            budget_limit,
            reason,
        } => structured_bytes(&(compaction_id, planned_input_tokens, budget_limit, reason)),
        RuntimeObservation::ContextSnapshot(snapshot) => structured_bytes(snapshot),
        RuntimeObservation::ContextSnapshotCaptured { snapshot, request } => {
            structured_bytes(&(snapshot, request))
        }
        RuntimeObservation::CandidateReady {
            turn_id,
            tool_count,
            has_assistant_message,
        } => structured_bytes(&(turn_id, tool_count, has_assistant_message)),
        RuntimeObservation::VerificationReady { plan_id } => structured_bytes(plan_id),
        RuntimeObservation::VerificationPlanned(plan) => structured_bytes(plan),
        RuntimeObservation::VerificationAssertionCompleted(assertion) => {
            structured_bytes(assertion)
        }
        RuntimeObservation::VerificationCompleted {
            record,
            terminal,
            findings,
        } => structured_bytes(&(record, terminal, findings)),
        RuntimeObservation::CorrectionIssued(correction) => structured_bytes(correction),
        RuntimeObservation::ProviderStarted {
            request_id,
            provider_id,
            model_id,
        } => structured_bytes(&(request_id, provider_id, model_id)),
        RuntimeObservation::ProviderStreamed {
            request_id,
            provider_id,
            model_id,
            event,
        } => {
            let event_bytes = match event {
                ProviderStreamEvent::TextDelta { text }
                | ProviderStreamEvent::ReasoningDelta { text } => {
                    let encoded = json_string_bytes(text);
                    append = Some(encoded - 2);
                    encoded.saturating_add(32)
                }
                ProviderStreamEvent::ToolCallDelta {
                    index,
                    tool_call_id,
                    tool_name,
                } => json_string_bytes(&index.to_string())
                    .saturating_add(tool_call_id.as_deref().map_or(4, json_string_bytes))
                    .saturating_add(tool_name.as_deref().map_or(4, json_string_bytes))
                    .saturating_add(64),
            };
            streamed_observation_bytes(request_id, provider_id, model_id, event_bytes)
        }
        RuntimeObservation::ProviderCompleted {
            request_id,
            provider_id,
            model_id,
            response,
        } => structured_bytes(&(request_id, provider_id, model_id, response)),
        RuntimeObservation::ProviderFailed {
            request_id,
            provider_id,
            model_id,
            error,
            metadata,
        } => structured_bytes(&(request_id, provider_id, model_id, error, metadata)),
        RuntimeObservation::TokenUsageRecorded(record) => structured_bytes(record),
        RuntimeObservation::ToolStarted {
            tool_call_id,
            provider_tool_call_id,
            tool_name,
            display_arguments,
            recovery_policy,
        } => structured_bytes(&(
            tool_call_id,
            provider_tool_call_id,
            tool_name,
            display_arguments,
            recovery_policy,
        )),
        RuntimeObservation::ToolProgress(progress) => tool_progress_observation_bytes(progress),
        RuntimeObservation::ToolCompleted(report) => tool_report_bytes(report),
        RuntimeObservation::BackgroundResultsConsumed {
            result_ids,
            request_id,
            turn_id,
        } => structured_bytes(&(result_ids, request_id, turn_id)),
        RuntimeObservation::PolicyEvaluated(evaluation) => structured_bytes(evaluation),
        RuntimeObservation::ApprovalRequested(request) => structured_bytes(request),
        RuntimeObservation::ApprovalResolved(resolution) => structured_bytes(resolution),
        RuntimeObservation::UserQuestionRequested(request) => structured_bytes(request),
        RuntimeObservation::UserQuestionResolved(resolution) => structured_bytes(resolution),
        RuntimeObservation::ProviderRecovery { recovery, .. } => structured_bytes(recovery),
        RuntimeObservation::RetryScheduled {
            attempt,
            after_request_id,
            reason,
        } => structured_bytes(&(attempt, after_request_id, reason)),
        RuntimeObservation::ProviderFallback {
            from_provider,
            to_provider,
            reason,
        } => structured_bytes(&(from_provider, to_provider, reason)),
        RuntimeObservation::ProviderTransportFallback {
            provider_id,
            from_transport,
            to_transport,
            reason,
        } => structured_bytes(&(provider_id, from_transport, to_transport, reason)),
        RuntimeObservation::LoopGuardTriggered { trigger, reason } => {
            structured_bytes(&(trigger, reason))
        }
        RuntimeObservation::GovernorDecided(decision) => structured_bytes(decision),
        RuntimeObservation::PendingTurnStarted(turn) => pending_turn_bytes(turn),
        RuntimeObservation::PendingTurnStartedWithExecution(configured) => {
            pending_turn_bytes(&configured.turn).saturating_add(structured_bytes(&(
                configured.execution.execution_mode,
                configured.execution.tool_profile,
            )))
        }
        RuntimeObservation::AssistantMessage { turn_id, content } => {
            structured_bytes(&(turn_id, content))
        }
        RuntimeObservation::UserStep(step) => structured_bytes(step),
    };
    ObservationCost {
        total: size_of::<RuntimeObservation>().saturating_add(dynamic_bytes),
        append,
    }
}

// Provider deltas and tool progress are the only observations that can arrive
// hundreds of times during one request. Their JSON shape is fixed; account for
// the variable strings directly instead of running serde_json for every delta.
// The fixed allowance covers enum/object keys, numeric fields, UUID encoding,
// and future harmless serde metadata. String lengths include JSON escaping, so
// this remains a conservative queue bound for arbitrary UTF-8/control input.
const LIVE_OBSERVATION_FIXED_OVERHEAD: usize = 1_024;

fn streamed_observation_bytes(
    request_id: &ProviderRequestId,
    provider_id: &str,
    model_id: &str,
    event_bytes: usize,
) -> usize {
    size_of::<RuntimeObservation>()
        .saturating_add(LIVE_OBSERVATION_FIXED_OVERHEAD)
        .saturating_add(json_string_bytes(&request_id.to_string()))
        .saturating_add(json_string_bytes(provider_id))
        .saturating_add(json_string_bytes(model_id))
        .saturating_add(event_bytes)
}

fn tool_progress_observation_bytes(progress: &ToolProgress) -> usize {
    size_of::<RuntimeObservation>()
        .saturating_add(LIVE_OBSERVATION_FIXED_OVERHEAD)
        .saturating_add(json_string_bytes(&progress.tool_call_id.to_string()))
        .saturating_add(json_string_bytes(&progress.tool_name))
        .saturating_add(progress.detail.as_deref().map_or(4, json_string_bytes))
        .saturating_add(
            progress
                .output_excerpt
                .as_deref()
                .map_or(4, json_string_bytes),
        )
}

fn json_string_bytes(value: &str) -> usize {
    // serde_json emits non-ASCII UTF-8 as-is. ASCII controls and quote/backslash
    // are the only bytes that can expand in the default compact serializer.
    2usize.saturating_add(value.as_bytes().iter().fold(0usize, |total, byte| {
        total.saturating_add(match byte {
            b'"' | b'\\' | 0x08 | 0x0c | 0x0a | 0x0d | 0x09 => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
    }))
}

fn pending_turn_bytes(turn: &golutra_agent_runtime::PendingAgentTurn) -> usize {
    structured_bytes(&(
        turn.command_id,
        turn.turn_id,
        &turn.content,
        &turn.task_contract,
        &turn.output_schema,
        &turn.external_verifiers,
        turn.max_elapsed_ms,
        turn.defer_external_verification,
        turn.external_verifiers_require_os_sandbox,
        turn.allow_network,
        turn.yolo,
        turn.steer,
    ))
}

fn tool_report_bytes(report: &ToolExecutionReport) -> usize {
    size_of::<ToolExecutionReport>()
        .saturating_add(structured_bytes(&report.envelope))
        .saturating_add(structured_bytes(&report.artifacts))
        .saturating_add(structured_bytes(&report.evidence))
        .saturating_add(path_bytes(&report.changed_files))
        .saturating_add(structured_bytes(&report.policy_evaluation))
        .saturating_add(artifact_content_bytes(&report.artifact_contents))
        .saturating_add(file_image_bytes(&report.before_images))
        .saturating_add(file_image_bytes(&report.after_images))
        .saturating_add(structured_bytes(&report.metrics))
}

fn artifact_content_bytes(contents: &[ArtifactContent]) -> usize {
    contents
        .len()
        .saturating_mul(size_of::<ArtifactContent>())
        .saturating_add(
            contents
                .iter()
                .map(|content| content.bytes.capacity())
                .fold(0_usize, usize::saturating_add),
        )
}

fn file_image_bytes(images: &[FileBeforeImage]) -> usize {
    images
        .len()
        .saturating_mul(size_of::<FileBeforeImage>())
        .saturating_add(
            images
                .iter()
                .map(|image| {
                    image
                        .path
                        .as_os_str()
                        .as_encoded_bytes()
                        .len()
                        .saturating_add(image.content.as_ref().map_or(0, std::vec::Vec::capacity))
                        .saturating_add(image.metadata.as_ref().map_or(0, structured_bytes))
                })
                .fold(0_usize, usize::saturating_add),
        )
}

fn path_bytes(paths: &[std::path::PathBuf]) -> usize {
    paths
        .len()
        .saturating_mul(size_of::<std::path::PathBuf>())
        .saturating_add(
            paths
                .iter()
                .map(|path| path.as_os_str().as_encoded_bytes().len())
                .fold(0_usize, usize::saturating_add),
        )
}

fn structured_bytes<T>(value: &T) -> usize
where
    T: Serialize + ?Sized,
{
    let mut counter = ByteCounter::default();
    if serde_json::to_writer(&mut counter, value).is_err() {
        return usize::MAX;
    }
    counter.bytes
}

#[derive(Default)]
struct ByteCounter {
    bytes: usize,
}

impl Write for ByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn live_key(observation: &RuntimeObservation) -> Option<LiveKey> {
    match observation {
        RuntimeObservation::ProviderStreamed {
            request_id,
            provider_id,
            model_id,
            ..
        } => Some(LiveKey::ProviderStream(StreamKey {
            request_id: *request_id,
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
        })),
        RuntimeObservation::ToolProgress(ToolProgress { tool_call_id, .. }) => {
            Some(LiveKey::ToolProgress(*tool_call_id))
        }
        _ => None,
    }
}

fn live_event_bytes(observation: &RuntimeObservation) -> u64 {
    match observation {
        RuntimeObservation::ProviderStreamed { event, .. } => match event {
            ProviderStreamEvent::TextDelta { text }
            | ProviderStreamEvent::ReasoningDelta { text } => {
                u64::try_from(text.len()).unwrap_or(u64::MAX)
            }
            ProviderStreamEvent::ToolCallDelta {
                tool_call_id,
                tool_name,
                ..
            } => tool_call_id
                .as_deref()
                .unwrap_or_default()
                .len()
                .saturating_add(tool_name.as_deref().unwrap_or_default().len())
                .try_into()
                .unwrap_or(u64::MAX),
        },
        RuntimeObservation::ToolProgress(progress) => progress
            .detail
            .as_deref()
            .unwrap_or_default()
            .len()
            .saturating_add(progress.output_excerpt.as_deref().unwrap_or_default().len())
            .try_into()
            .unwrap_or(u64::MAX),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use golutra_agent_core::{
        ProviderRequestId, SessionId, ToolCallId, ToolProgress, ToolProgressPhase,
        ToolRecoveryPolicy,
    };
    use golutra_agent_llm::ProviderStreamEvent;
    use golutra_agent_policy::WorkspacePolicy;
    use golutra_agent_runtime::RuntimeObservation;
    use golutra_agent_tools::{BasicToolExecutor, ToolRequest};
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn streamed(text: &str) -> RuntimeObservation {
        RuntimeObservation::ProviderStreamed {
            request_id: ProviderRequestId::new(),
            provider_id: "provider".to_owned(),
            model_id: "model".to_owned(),
            event: ProviderStreamEvent::TextDelta {
                text: text.to_owned(),
            },
        }
    }

    fn streamed_with_request(request_id: ProviderRequestId, text: &str) -> RuntimeObservation {
        RuntimeObservation::ProviderStreamed {
            request_id,
            provider_id: "provider".to_owned(),
            model_id: "model".to_owned(),
            event: ProviderStreamEvent::TextDelta {
                text: text.to_owned(),
            },
        }
    }

    fn serialized_observation_bytes(observation: &RuntimeObservation) -> usize {
        let wire = match observation {
            RuntimeObservation::ProviderStreamed {
                request_id,
                provider_id,
                model_id,
                event,
            } => json!({
                "type": "provider_streamed",
                "request_id": request_id.to_string(),
                "provider_id": provider_id,
                "model_id": model_id,
                "event": event,
            }),
            RuntimeObservation::ToolProgress(progress) => json!({
                "type": "tool_progress",
                "tool_call_id": progress.tool_call_id.to_string(),
                "tool_name": progress.tool_name,
                "phase": format!("{:?}", progress.phase),
                "elapsed_ms": progress.elapsed_ms,
                "output_bytes": progress.output_bytes,
                "output_lines": progress.output_lines,
                "detail": progress.detail,
                "output_excerpt": progress.output_excerpt,
            }),
            _ => return 0,
        };
        structured_bytes(&wire)
    }

    #[test]
    fn live_byte_estimates_are_conservative_without_json_allocation() {
        let request_id = ProviderRequestId::new();
        let long_text = "x".repeat(4_096);
        for text in ["plain", "中文\n\"\\", long_text.as_str()] {
            let observation = streamed_with_request(request_id, text);
            assert!(
                observation_cost(&observation).total >= serialized_observation_bytes(&observation),
                "stream estimate must cover serialized observation"
            );
        }

        let progress = RuntimeObservation::ToolProgress(ToolProgress {
            tool_call_id: ToolCallId::new(),
            tool_name: "shell_session".to_owned(),
            phase: ToolProgressPhase::Output,
            elapsed_ms: 123,
            output_bytes: 456,
            output_lines: 7,
            detail: Some("\u{0000}中文 detail".to_owned()),
            output_excerpt: Some("line\n\"\\".repeat(512)),
        });
        assert!(observation_cost(&progress).total >= serialized_observation_bytes(&progress));
    }

    #[tokio::test]
    async fn property_stream_partition_preserves_text_and_byte_budget() {
        for unit in ["a", "中文", "👩‍💻", "\0", "\n", "\"", "\\", "\u{001f}"] {
            let input = unit.repeat(64);
            for split in input.char_indices().map(|(i, _)| i).chain([input.len()]) {
                let (sender, receiver) = channel();
                let id = ProviderRequestId::new();
                for part in [&input[..split], &input[split..]] {
                    sender.send(streamed_with_request(id, part)).unwrap();
                }
                sender.close().unwrap();
                let Some(ObservationCommand::Event {
                    observation, bytes, ..
                }) = receiver.next().await
                else {
                    panic!("missing stream");
                };
                assert!(
                    matches!(&*observation, RuntimeObservation::ProviderStreamed {
                    event: ProviderStreamEvent::TextDelta { text }, ..
                } if text == &input)
                );
                assert_eq!(
                    bytes,
                    observation_cost(&observation).total,
                    "{unit:?} at {split}"
                );
                assert!(receiver.next().await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn property_escaped_overload_leaves_the_accepted_prefix_intact() {
        for reasoning in [false, true] {
            let id = ProviderRequestId::new();
            let delta = |value: &str| {
                let mut item = streamed_with_request(id, value);
                if reasoning && let RuntimeObservation::ProviderStreamed { event, .. } = &mut item {
                    *event = ProviderStreamEvent::ReasoningDelta { text: value.into() };
                }
                item
            };
            let limit = observation_cost(&delta("ok\0")).total;
            for budget in [limit - 1, limit] {
                let (sender, receiver) = channel_with_limits(QueueLimits {
                    max_bytes: budget,
                    max_commands: 1,
                    max_pending_live: 1,
                });
                sender.send(delta("ok")).unwrap();
                let result = sender.send(delta("\0"));
                if budget < limit {
                    assert_eq!(result, Err(ObservationSendError::Overloaded));
                } else {
                    result.unwrap();
                }
                sender.close().unwrap();
                let Some(ObservationCommand::Event {
                    observation, bytes, ..
                }) = receiver.next().await
                else {
                    panic!("missing prefix")
                };
                assert_eq!(bytes, observation_cost(&observation).total);
                assert_eq!(bytes, if budget < limit { limit - 6 } else { limit });
                assert!(receiver.next().await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn same_provider_request_coalesces_text_deltas_without_losing_content() {
        let (sender, receiver) = channel();
        let request_id = ProviderRequestId::new();
        sender
            .send(streamed_with_request(request_id, "first"))
            .expect("first delta");
        sender
            .send(streamed_with_request(request_id, "second"))
            .expect("second delta");
        sender.close().expect("close");

        let Some(ObservationCommand::Event {
            observation,
            coalescing,
            ..
        }) = receiver.next().await
        else {
            panic!("coalesced event");
        };
        assert!(matches!(
            *observation,
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::TextDelta { ref text },
                ..
            } if text == "firstsecond"
        ));
        assert_eq!(coalescing.omitted_events, 1);
        assert_eq!(coalescing.omitted_bytes, 0);
        assert!(receiver.next().await.is_none());
    }

    #[tokio::test]
    async fn same_provider_request_preserves_chinese_delta_order() {
        let (sender, receiver) = channel();
        let request_id = ProviderRequestId::new();
        for text in ["当前", "项目", "是一个", "编程代理"] {
            sender
                .send(streamed_with_request(request_id, text))
                .expect("text delta");
        }
        sender.close().expect("close");

        let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await else {
            panic!("coalesced event");
        };
        assert!(matches!(
            *observation,
            RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::TextDelta { ref text },
                ..
            } if text == "当前项目是一个编程代理"
        ));
    }

    #[tokio::test]
    async fn recovery_boundary_flushes_partial_deltas_before_the_next_attempt() {
        use golutra_agent_runtime::{ProviderRecovery, ProviderTransport, RecoveryPhase};
        let (sender, receiver) = channel();
        let request_id = ProviderRequestId::new();
        sender
            .send(streamed_with_request(request_id, "旧片段"))
            .unwrap();
        sender
            .send(RuntimeObservation::ProviderRecovery {
                request_id,
                recovery: ProviderRecovery {
                    phase: RecoveryPhase::Waiting,
                    attempt: 1,
                    delay_ms: 5000,
                    waited_ms: 0,
                    network: true,
                    reset_stream: true,
                    reason: "offline".into(),
                    transport: ProviderTransport::Streaming,
                    error_metadata: None,
                },
            })
            .unwrap();
        sender
            .send(streamed_with_request(request_id, "新回答"))
            .unwrap();
        sender.close().unwrap();
        let mut observations = Vec::new();
        while let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await {
            observations.push(*observation);
        }
        assert_eq!(observations.len(), 3);
        assert!(
            matches!(&observations[0], RuntimeObservation::ProviderStreamed { event: ProviderStreamEvent::TextDelta { text }, .. } if text == "旧片段")
        );
        assert!(
            matches!(&observations[1], RuntimeObservation::ProviderRecovery { recovery, .. } if recovery.reset_stream)
        );
        assert!(
            matches!(&observations[2], RuntimeObservation::ProviderStreamed { event: ProviderStreamEvent::TextDelta { text }, .. } if text == "新回答")
        );
    }

    #[tokio::test]
    async fn provider_stream_kind_changes_do_not_overwrite_text_deltas() {
        let (sender, receiver) = channel();
        let request_id = ProviderRequestId::new();
        sender
            .send(streamed_with_request(request_id, "正文一"))
            .expect("first text");
        sender
            .send(RuntimeObservation::ProviderStreamed {
                request_id,
                provider_id: "provider".to_owned(),
                model_id: "model".to_owned(),
                event: ProviderStreamEvent::ReasoningDelta {
                    text: "internal".to_owned(),
                },
            })
            .expect("reasoning");
        sender
            .send(streamed_with_request(request_id, "正文二"))
            .expect("second text");
        sender.close().expect("close");

        let mut text = String::new();
        while let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await {
            if let RuntimeObservation::ProviderStreamed {
                event: ProviderStreamEvent::TextDelta { text: delta },
                ..
            } = *observation
            {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, "正文一正文二");
    }

    #[tokio::test]
    async fn critical_events_flush_pending_streams_in_order() {
        let (sender, receiver) = channel();
        sender.send(streamed("delta")).expect("stream");
        sender
            .send(RuntimeObservation::AssistantMessage {
                turn_id: golutra_agent_core::TurnId::new(),
                content: "done".to_owned(),
            })
            .expect("assistant event");
        sender.close().expect("close");

        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event {
                observation,
                coalescing: CoalescingSummary { omitted_events: 0, .. },
                ..
            }) if matches!(*observation, RuntimeObservation::ProviderStreamed { .. })
        ));
        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event { observation, .. })
                if matches!(*observation, RuntimeObservation::AssistantMessage { .. })
        ));
    }

    #[tokio::test]
    async fn flush_ack_waits_until_prior_events_are_dequeued() {
        let (sender, receiver) = channel();
        sender.send(streamed("delta")).expect("stream");
        let flush = sender.flush();
        tokio::pin!(flush);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(5), &mut flush)
                .await
                .is_err()
        );
        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event { .. })
        ));
        let Some(ObservationCommand::Flush(ack)) = receiver.next().await else {
            panic!("flush command");
        };
        ack.send(Ok(())).expect("ack");
        flush.await.expect("flush result");
        sender.close().expect("close");
    }

    #[tokio::test]
    async fn dropping_the_receiver_fails_pending_flushes_and_future_sends() {
        let (sender, receiver) = channel();
        let flush = sender.flush();
        drop(receiver);

        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), flush)
                .await
                .expect("flush must not hang")
                .expect_err("closed recorder must fail flush"),
            ObservationSendError::Closed
        );
        assert_eq!(
            sender.send(RuntimeObservation::AssistantMessage {
                turn_id: golutra_agent_core::TurnId::new(),
                content: "late event".to_owned(),
            }),
            Err(ObservationSendError::Closed)
        );
    }

    #[tokio::test]
    async fn dropping_the_last_sender_closes_after_an_ordered_drain() {
        let (sender, receiver) = channel();
        let remaining_sender = sender.clone();
        sender.send(streamed("delta")).expect("stream");
        sender
            .send(RuntimeObservation::AssistantMessage {
                turn_id: golutra_agent_core::TurnId::new(),
                content: "done".to_owned(),
            })
            .expect("assistant event");

        drop(sender);
        drop(remaining_sender);

        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event { observation, .. })
                if matches!(*observation, RuntimeObservation::ProviderStreamed { .. })
        ));
        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event { observation, .. })
                if matches!(*observation, RuntimeObservation::AssistantMessage { .. })
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), receiver.next())
                .await
                .expect("last sender drop must close the receiver")
                .is_none()
        );
    }

    #[tokio::test]
    async fn dropping_a_nonfinal_sender_keeps_ingress_open() {
        let (sender, receiver) = channel();
        let remaining_sender = sender.clone();

        drop(sender);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), receiver.next())
                .await
                .is_err(),
            "a remaining sender must keep the receiver open"
        );

        drop(remaining_sender);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), receiver.next())
                .await
                .expect("last sender drop must close the receiver")
                .is_none()
        );
    }

    #[tokio::test]
    async fn lossless_events_are_retained_when_live_lane_is_full() {
        let (sender, receiver) = channel();
        for _ in 0..(MAX_PENDING_LIVE_OBSERVATIONS + 1) {
            sender
                .send(streamed_with_request(ProviderRequestId::new(), "delta"))
                .expect("live event");
        }
        sender
            .send(RuntimeObservation::ProviderFailed {
                request_id: ProviderRequestId::new(),
                provider_id: "provider".to_owned(),
                model_id: "model".to_owned(),
                error: "terminal provider error".to_owned(),
                metadata: None,
            })
            .expect("lossless terminal event");
        sender.close().expect("close");

        let mut events = 0_usize;
        let mut terminal_seen = false;
        while let Some(command) = receiver.next().await {
            if let ObservationCommand::Event { observation, .. } = command {
                events = events.saturating_add(1);
                terminal_seen |= matches!(
                    *observation,
                    RuntimeObservation::ProviderFailed { ref error, .. }
                        if error == "terminal provider error"
                );
            }
        }
        assert!(terminal_seen);
        assert_eq!(events, MAX_PENDING_LIVE_OBSERVATIONS + 2);
    }

    #[tokio::test]
    async fn lossless_queue_reports_count_overload_instead_of_dropping_a_fact() {
        let (sender, receiver) = channel_with_limits(QueueLimits {
            max_commands: 2,
            max_bytes: usize::MAX,
            max_pending_live: 2,
        });
        for content in ["first", "second"] {
            sender
                .send(RuntimeObservation::AssistantMessage {
                    turn_id: golutra_agent_core::TurnId::new(),
                    content: content.to_owned(),
                })
                .expect("event fits queue");
        }
        assert_eq!(
            sender.send(RuntimeObservation::AssistantMessage {
                turn_id: golutra_agent_core::TurnId::new(),
                content: "third".to_owned(),
            }),
            Err(ObservationSendError::Overloaded)
        );

        sender.close().expect("close");
        let mut retained = 0;
        while let Some(ObservationCommand::Event { .. }) = receiver.next().await {
            retained += 1;
        }
        assert_eq!(retained, 2);
    }

    #[tokio::test]
    async fn maximum_tool_completion_fits_as_one_durable_observation() {
        let workspace = tempdir().expect("workspace");
        let executor = BasicToolExecutor::new(
            WorkspacePolicy::new(workspace.path()).expect("workspace policy"),
        );
        let tool_call_id = ToolCallId::new();
        let mut report = executor.invalid_request_report(
            ToolRequest {
                tool_call_id,
                provider_tool_call_id: None,
                session_id: SessionId::new(),
                turn_id: None,
                tool_name: "shell".to_owned(),
                arguments: serde_json::json!({}),
            },
            "maximum retained report fixture",
        );
        report.artifact_contents[0].bytes = vec![0xff; MAX_TOOL_ARTIFACT_CONTENT_BYTES];
        report.before_images = vec![FileBeforeImage {
            path: workspace.path().join("before.bin"),
            content: Some(vec![0xff; MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES]),
            unix_mode: Some(0o644),
            metadata: None,
        }];
        report.after_images = vec![FileBeforeImage {
            path: workspace.path().join("after.bin"),
            content: Some(vec![0xff; MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES]),
            unix_mode: Some(0o644),
            metadata: None,
        }];
        let observation = RuntimeObservation::ToolCompleted(report);

        assert!(observation_cost(&observation).total < MAX_PENDING_COMMAND_BYTES);
        let (sender, receiver) = channel();
        sender.send(observation).expect("maximum terminal report");
        sender.close().expect("close");

        let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await else {
            panic!("maximum terminal report must remain queued");
        };
        let RuntimeObservation::ToolCompleted(report) = *observation else {
            panic!("queued event must remain a tool completion");
        };
        assert_eq!(report.envelope.tool_call_id, tool_call_id);
        assert_eq!(
            report.artifact_contents[0].bytes.len(),
            MAX_TOOL_ARTIFACT_CONTENT_BYTES
        );
        assert_eq!(
            report.before_images[0].content.as_ref().map(Vec::len),
            Some(MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES)
        );
        assert_eq!(
            report.after_images[0].content.as_ref().map(Vec::len),
            Some(MAX_WORKSPACE_SNAPSHOT_CONTENT_BYTES)
        );
        assert!(receiver.next().await.is_none());
    }

    #[tokio::test]
    async fn queue_reports_byte_overload_before_mutating_pending_live_state() {
        let (sender, receiver) = channel_with_limits(QueueLimits {
            max_commands: 8,
            max_bytes: 1,
            max_pending_live: 2,
        });
        assert_eq!(
            sender.send(streamed("delta")),
            Err(ObservationSendError::Overloaded)
        );
        sender.close().expect("close");
        assert!(receiver.next().await.is_none());
    }

    #[tokio::test]
    async fn tool_progress_coalesces_by_tool_call_without_dropping_lossless_facts() {
        let (sender, receiver) = channel();
        let tool_call_id = ToolCallId::new();
        for phase in [
            ToolProgressPhase::Started,
            ToolProgressPhase::Output,
            ToolProgressPhase::Completed,
        ] {
            sender
                .send(RuntimeObservation::ToolProgress(ToolProgress {
                    tool_call_id,
                    tool_name: "shell".to_owned(),
                    phase,
                    elapsed_ms: 1,
                    output_bytes: 1,
                    output_lines: 1,
                    detail: Some(format!("{phase:?}")),
                    output_excerpt: None,
                }))
                .expect("progress");
        }
        sender
            .send(RuntimeObservation::ToolStarted {
                tool_call_id,
                provider_tool_call_id: None,
                tool_name: "shell".to_owned(),
                display_arguments: serde_json::json!({}),
                recovery_policy: ToolRecoveryPolicy::default(),
            })
            .expect("lossless lifecycle event");
        sender.close().expect("close");

        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event {
                observation,
                coalescing: CoalescingSummary { omitted_events: 2, .. },
                ..
            }) if matches!(
                *observation,
                RuntimeObservation::ToolProgress(ToolProgress {
                    phase: ToolProgressPhase::Completed,
                    ..
                })
            )
        ));
        assert!(matches!(
            receiver.next().await,
            Some(ObservationCommand::Event { observation, .. })
                if matches!(*observation, RuntimeObservation::ToolStarted { .. })
        ));
        assert!(receiver.next().await.is_none());
    }

    #[tokio::test]
    async fn coalesced_live_keys_keep_their_latest_ingress_order() {
        let (sender, receiver) = channel();
        let first_request = ProviderRequestId::new();
        let second_request = ProviderRequestId::new();
        sender
            .send(streamed_with_request(first_request, "first-a"))
            .expect("first stream event");
        sender
            .send(streamed_with_request(second_request, "second"))
            .expect("second stream event");
        sender
            .send(streamed_with_request(first_request, "first-b"))
            .expect("replacement stream event");
        sender.close().expect("close");

        let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await else {
            panic!("second stream event should remain first");
        };
        assert!(matches!(
            *observation,
            RuntimeObservation::ProviderStreamed {
                request_id,
                event: ProviderStreamEvent::TextDelta { ref text },
                ..
            } if request_id == second_request && text == "second"
        ));
        let Some(ObservationCommand::Event { observation, .. }) = receiver.next().await else {
            panic!("latest first stream event");
        };
        assert!(matches!(
            *observation,
            RuntimeObservation::ProviderStreamed {
                request_id,
                event: ProviderStreamEvent::TextDelta { ref text },
                ..
            } if request_id == first_request && text == "first-afirst-b"
        ));
        assert!(receiver.next().await.is_none());
    }
}
