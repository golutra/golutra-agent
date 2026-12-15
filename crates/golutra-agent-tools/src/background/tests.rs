use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use golutra_agent_policy::WorkspacePolicy;

#[tokio::test]
async fn external_children_share_delivery_but_never_reserve_tool_execution_slots() {
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let session = SessionId::new();
    let mut registrations = Vec::new();
    for _ in 0..MAX_ACTIVE {
        let call = request(session, "subagent", json!({"task":"inspect"}));
        let registration = supervisor
            .register_external(call.clone(), CancellationToken::new(), observer.clone())
            .await
            .unwrap();
        registrations.push((call, registration));
    }
    assert_eq!(supervisor.inner.slots.available_permits(), MAX_ACTIVE);
    assert!(supervisor.has_pending(session, None));
    let root = tempfile::tempdir().unwrap();
    let runtime = ToolRuntime::new(WorkspacePolicy::new(root.path()).unwrap());
    for (call, registration) in registrations {
        let policy = runtime
            .evaluate(&call)
            .unwrap_or_else(|_| PolicyEvaluation {
                policy_ref: golutra_agent_core::PolicyId::new(),
                subject: "tool".into(),
                action: "subagent".into(),
                resource: "child".into(),
                decision: PolicyDecision::Allow,
                block_disposition: None,
                reason: "fixture".into(),
                evidence_refs: vec![],
            });
        registration
            .complete(success_report(
                call,
                "done",
                json!({"child_terminal":true}),
                "done".into(),
                vec![],
                policy,
            ))
            .await;
    }
    assert!(!supervisor.has_pending(session, None));
    assert_eq!(observer.records.lock().unwrap().len(), MAX_ACTIVE);
    assert_eq!(supervisor.inner.slots.available_permits(), MAX_ACTIVE);
}

#[derive(Debug, Default)]
struct Observer {
    admissions: AtomicUsize,
    deliveries: AtomicUsize,
    failures: AtomicUsize,
    reject: AtomicBool,
    records: Mutex<Vec<ToolExecutionReport>>,
    cancellations: Mutex<Vec<(SessionId, Option<TurnId>, ToolCallId)>>,
    admission_gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl BackgroundToolObserver for Observer {
    async fn admit(&self, _: &ToolRequest) -> Result<(), ToolError> {
        self.admissions.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.admission_gate {
            gate.acquire().await.unwrap().forget();
        }
        if self.reject.load(Ordering::SeqCst) {
            return Err(ToolError::Execution("durable admission rejected".into()));
        }
        Ok(())
    }

    async fn complete(
        &self,
        _: &ToolRequest,
        report: &ToolExecutionReport,
    ) -> Result<(), ToolError> {
        self.deliveries.fetch_add(1, Ordering::SeqCst);
        if self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(ToolError::Execution(
                "storage temporarily unavailable".into(),
            ));
        }
        self.records.lock().unwrap().push(report.clone());
        Ok(())
    }

    async fn seal(&self, _: SessionId, _: Option<TurnId>) -> Result<(), ToolError> {
        Ok(())
    }

    async fn cancel(
        &self,
        session: SessionId,
        turn: Option<TurnId>,
        tool_call: ToolCallId,
    ) -> Result<(), ToolError> {
        self.cancellations
            .lock()
            .unwrap()
            .push((session, turn, tool_call));
        Ok(())
    }
}

#[derive(Debug)]
struct GatedBackend {
    calls: AtomicUsize,
    started: Semaphore,
    release: Semaphore,
}

impl GatedBackend {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            started: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

#[async_trait]
impl ExternalToolBackend for GatedBackend {
    fn contracts(&self) -> Vec<ToolContract> {
        let mut contract = crate::ToolRegistry::default()
            .contract("read_file")
            .unwrap()
            .clone();
        contract.tool_name = "fixture_job".into();
        contract.side_effect_type = SideEffectType::ExternalSystem;
        contract.input_schema = json!({"type":"object","properties":{"code":{"type":"string"}},"additionalProperties":false});
        vec![contract]
    }

    fn timeout(&self, _: &ToolRequest) -> Duration {
        Duration::from_secs(10)
    }

    async fn call(
        &self,
        _: &ToolRequest,
        cancel: CancellationToken,
    ) -> Result<ExternalToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.add_permits(1);
        tokio::select! {
            () = cancel.cancelled() => {
                return Err(ToolError::Execution("cancelled".into()));
            },
            permit = self.release.acquire() => permit.unwrap().forget(),
        }
        Ok(ExternalToolOutput {
            summary: "backend finished".into(),
            content: "observed result".into(),
            structured_facts: json!({"observed":true}),
            is_error: false,
            images: vec![],
        })
    }
}

impl ToolRuntime {
    async fn submit_fixture(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
    ) -> Result<ToolExecutionReport, ToolError> {
        let binding = self.background.as_ref().unwrap();
        let policy = self.evaluate(&request)?;
        binding
            .supervisor
            .submit(
                self.clone(),
                ToolInvocation::new(request, policy, false),
                binding.observer.clone(),
                cancel,
            )
            .await
    }
}

fn request(session: SessionId, tool: &str, arguments: Value) -> ToolRequest {
    ToolRequest {
        tool_call_id: ToolCallId::new(),
        provider_tool_call_id: None,
        session_id: session,
        turn_id: Some(TurnId::new()),
        tool_name: tool.into(),
        arguments,
    }
}

fn runtime(
    root: &std::path::Path,
    supervisor: &BackgroundToolSupervisor,
    observer: Arc<Observer>,
    backend: Arc<GatedBackend>,
) -> ToolRuntime {
    ToolRuntime::new(WorkspacePolicy::new(root).unwrap())
        .with_unrestricted_access(true)
        .with_external_backend(backend)
        .unwrap()
        .with_background_supervisor(supervisor.clone(), observer)
        .unwrap()
}

async fn settled(supervisor: &BackgroundToolSupervisor, session: SessionId) {
    let mut activity = supervisor.subscribe();
    tokio::time::timeout(Duration::from_secs(15), async {
        while supervisor.has_pending(session, None) {
            activity.changed().await.unwrap();
        }
    })
    .await
    .expect("background job did not durably settle");
}

async fn started(backend: &GatedBackend) {
    tokio::time::timeout(Duration::from_secs(10), backend.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

#[tokio::test]
async fn result_delivery_retries_do_not_repeat_backend_effects() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    observer.failures.store(2, Ordering::SeqCst);
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    let initial = runtime
        .submit_fixture(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        initial.envelope.structured_facts["background_task_id"],
        call.tool_call_id.to_string()
    );
    assert_eq!(initial.envelope.structured_facts["terminal"], false);
    started(&backend).await;
    assert!(supervisor.has_pending(call.session_id, call.turn_id));
    let duplicate = runtime
        .submit_fixture(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        duplicate.envelope.structured_facts["background_task_id"],
        call.tool_call_id.to_string()
    );
    backend.release.add_permits(1);
    settled(&supervisor, call.session_id).await;
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(observer.admissions.load(Ordering::SeqCst), 1);
    assert_eq!(observer.deliveries.load(Ordering::SeqCst), 3);
    assert_eq!(observer.records.lock().unwrap().len(), 1);
    assert_eq!(
        supervisor
            .status(call.session_id, call.tool_call_id)
            .unwrap()
            .status,
        BackgroundTaskStatus::Succeeded
    );
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn cancelled_caller_during_durable_admission_leaves_a_terminal_record() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let gate = Arc::new(Semaphore::new(0));
    let observer = Arc::new(Observer {
        admission_gate: Some(gate.clone()),
        ..Observer::default()
    });
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    let cancellation = CancellationToken::new();
    let owned_call = call.clone();
    let owned_cancel = cancellation.clone();
    let submitting =
        tokio::spawn(async move { runtime.submit_fixture(owned_call, owned_cancel).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while observer.admissions.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancellation.cancel();
    submitting.abort();
    let _ = submitting.await;
    gate.add_permits(1);
    settled(&supervisor, call.session_id).await;
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        observer.records.lock().unwrap()[0].envelope.status,
        ToolResultStatus::Cancelled
    );
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn control_handles_are_published_only_after_durable_admission() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let gate = Arc::new(Semaphore::new(0));
    let observer = Arc::new(Observer {
        admission_gate: Some(gate.clone()),
        ..Observer::default()
    });
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    let submitting = {
        let runtime = runtime.clone();
        let call = call.clone();
        tokio::spawn(async move { runtime.submit_fixture(call, CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while observer.admissions.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Internal ownership includes the admission phase, but a control handle cannot
    // be published while the host's durable task record may still be absent.
    assert!(supervisor.has_pending(call.session_id, call.turn_id));
    assert!(supervisor.list(call.session_id).is_empty());
    assert!(
        supervisor
            .status(call.session_id, call.tool_call_id)
            .is_none()
    );
    let listed = runtime
        .execute(
            request(call.session_id, "background_task", json!({"action":"list"})),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(listed.envelope.structured_facts["tasks"], json!([]));
    assert!(!submitting.is_finished());
    assert!(observer.cancellations.lock().unwrap().is_empty());

    gate.add_permits(1);
    let receipt = submitting.await.unwrap().unwrap();
    assert_eq!(
        receipt.envelope.structured_facts["background_task_id"],
        call.tool_call_id.to_string()
    );
    assert!(
        supervisor
            .status(call.session_id, call.tool_call_id)
            .is_some()
    );
    assert_eq!(supervisor.list(call.session_id).len(), 1);
    started(&backend).await;
    let stopped = runtime
        .execute(
            request(
                call.session_id,
                "background_task",
                json!({"action":"cancel","task_id":call.tool_call_id}),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stopped.envelope.structured_facts["cancel_requested"], true);
    assert_eq!(
        *observer.cancellations.lock().unwrap(),
        vec![(call.session_id, call.turn_id, call.tool_call_id)]
    );
    settled(&supervisor, call.session_id).await;
    assert!(!supervisor.has_pending(call.session_id, call.turn_id));
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn failed_admission_never_executes_and_reused_call_id_cannot_change_arguments() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    observer.reject.store(true, Ordering::SeqCst);
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    assert!(
        runtime
            .submit_fixture(call.clone(), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert!(!supervisor.has_pending(call.session_id, None));
    observer.reject.store(false, Ordering::SeqCst);
    runtime
        .submit_fixture(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    let mut changed = call.clone();
    changed.arguments["code"] = json!("different()");
    assert!(
        runtime
            .submit_fixture(changed, CancellationToken::new())
            .await
            .is_err()
    );
    supervisor.cancel_session(call.session_id);
    settled(&supervisor, call.session_id).await;
    assert!(backend.calls.load(Ordering::SeqCst) <= 1);
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn controls_are_session_scoped_and_cancel_pending_delivery_without_replay() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer, backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    runtime
        .submit_fixture(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        supervisor
            .status(SessionId::new(), call.tool_call_id)
            .is_none()
    );
    assert!(!supervisor.cancel(SessionId::new(), call.tool_call_id));
    let control = request(
        call.session_id,
        "background_task",
        json!({"action":"cancel","task_id":call.tool_call_id}),
    );
    let result = runtime
        .execute(control, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.envelope.structured_facts["cancel_requested"], true);
    settled(&supervisor, call.session_id).await;
    let status = supervisor
        .status(call.session_id, call.tool_call_id)
        .unwrap();
    assert!(matches!(
        status.status,
        BackgroundTaskStatus::Cancelled | BackgroundTaskStatus::OutcomeUnknown
    ));
    assert!(backend.calls.load(Ordering::SeqCst) <= 1);
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn cancel_after_completion_revokes_wake_without_rewriting_result() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    backend.release.add_permits(1);
    runtime
        .submit_fixture(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    settled(&supervisor, call.session_id).await;
    let result = runtime
        .execute(
            request(
                call.session_id,
                "background_task",
                json!({"action":"cancel","task_id":call.tool_call_id}),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.envelope.structured_facts["cancel_requested"], false);
    assert_eq!(
        result.envelope.structured_facts["task"]["status"],
        "succeeded"
    );
    assert_eq!(
        *observer.cancellations.lock().unwrap(),
        vec![(call.session_id, call.turn_id, call.tool_call_id)]
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        supervisor
            .take_completed_report(call.session_id, call.tool_call_id)
            .unwrap()
            .envelope
            .status,
        ToolResultStatus::Ok
    );
    supervisor.shutdown_and_wait().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shell_background_uses_existing_process_and_reports_real_terminal_output() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let runtime = runtime(
        root.path(),
        &supervisor,
        observer.clone(),
        Arc::new(GatedBackend::new()),
    );
    let call = request(
        SessionId::new(),
        "shell",
        json!({"command":"printf x >> effect.txt; sleep 0.05; printf finished","background":true,"timeout_ms":5000}),
    );
    let initial = runtime
        .execute(call.clone(), CancellationToken::new())
        .await
        .unwrap();
    let projection = model_visible_tool_result(&initial.envelope);
    assert!(projection.contains("background_task_id"));
    assert!(projection.contains(&call.tool_call_id.to_string()));
    settled(&supervisor, call.session_id).await;
    {
        let records = observer.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].envelope.structured_facts["terminal"], true);
        assert_eq!(records[0].envelope.structured_facts["exit_code"], 0);
        assert!(
            records[0]
                .envelope
                .model_visible_excerpt
                .as_ref()
                .unwrap()
                .contains("finished")
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.path().join("effect.txt")).unwrap(),
        "x"
    );
    let retained = runtime
        .take_background_completed_report(call.session_id, call.tool_call_id)
        .unwrap();
    assert!(retained.before_images.is_empty());
    assert!(retained.after_images.is_empty());
    assert!(
        retained
            .artifact_contents
            .iter()
            .any(|artifact| String::from_utf8_lossy(&artifact.bytes).contains("finished"))
    );
    assert!(
        runtime
            .take_background_completed_report(call.session_id, call.tool_call_id)
            .is_none()
    );
    supervisor.shutdown_and_wait().await;
}

#[tokio::test]
async fn expired_job_deadline_prevents_backend_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let backend = Arc::new(GatedBackend::new());
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    let policy = runtime.evaluate(&call).unwrap();
    supervisor
        .submit(
            runtime,
            ToolInvocation::new(call.clone(), policy, false)
                .with_deadline(tokio::time::Instant::now()),
            observer.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    settled(&supervisor, call.session_id).await;
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        observer.records.lock().unwrap()[0].envelope.status,
        ToolResultStatus::Timeout
    );
    supervisor.shutdown_and_wait().await;
}

#[test]
fn oversized_verification_output_is_explicitly_incomplete_instead_of_sliced() {
    let call = request(SessionId::new(), "shell", json!({"command":"test"}));
    let policy = crate::execution_policy(&call, PolicyDecision::Allow, "test");
    let report = success_report(
        call,
        "success",
        json!({"exit_code":0}),
        "x".repeat(MAX_VERIFICATION_OUTPUT_BYTES + 1),
        vec![],
        policy,
    );
    let compact = verification_report(&report);
    assert!(compact.artifact_contents.is_empty());
    assert_eq!(
        compact.envelope.structured_facts["background_verification_output_incomplete"],
        true
    );
    assert!(!report.artifact_contents.is_empty());
}

#[test]
fn retained_screenshots_keep_bytes_and_image_budget_is_released() {
    let call = request(
        SessionId::new(),
        "fixture_job",
        json!({"code":"screenshot()"}),
    );
    let policy = crate::execution_policy(&call, PolicyDecision::Allow, "test");
    let mut report = success_report(
        call.clone(),
        "screenshot",
        json!({}),
        String::new(),
        vec![],
        policy,
    );
    let bytes = b"\x89PNG\r\n\x1a\nfixture".to_vec();
    crate::append_external_images(
        &mut report,
        &call,
        vec![crate::ExternalToolImage {
            mime_type: "image/png".into(),
            bytes: bytes.clone(),
        }],
    )
    .unwrap();
    let compact = verification_report(&report);
    assert!(
        compact
            .artifact_contents
            .iter()
            .any(|content| content.bytes == bytes)
    );
    assert!(
        compact
            .envelope
            .structured_facts
            .get("background_image_omitted")
            .is_none()
    );
    let used = Arc::new(AtomicUsize::new(0));
    let reservation = ImageRetention::reserve(&used, MAX_RETAINED_IMAGE_BYTES).unwrap();
    assert!(ImageRetention::reserve(&used, 1).is_none());
    drop(reservation);
    assert_eq!(used.load(Ordering::Acquire), 0);
    assert!(ImageRetention::reserve(&used, 1).is_some());
}

#[test]
fn waiting_for_user_requires_an_explicit_signal() {
    let call = request(SessionId::new(), "fixture_job", json!({}));
    let policy = crate::execution_policy(&call, PolicyDecision::Allow, "test");
    let mut report = success_report(call, "done", json!({}), String::new(), vec![], policy);
    for facts in [
        json!({"waiting_for_user":true}),
        json!({"phase":"waiting_for_user"}),
    ] {
        report.envelope.structured_facts = facts;
        assert_eq!(
            background_report_status(&report),
            BackgroundTaskStatus::WaitingForUser
        );
    }
    report.envelope.structured_facts = json!({"code":"waiting_for_user", "phase":"done"});
    assert_eq!(
        background_report_status(&report),
        BackgroundTaskStatus::Succeeded
    );
    report.envelope.status = ToolResultStatus::Error;
    assert_eq!(
        background_report_status(&report),
        BackgroundTaskStatus::Failed
    );
}

#[test]
fn unknown_effects_are_not_reported_as_success() {
    let call = request(SessionId::new(), "fixture_job", json!({"code":"effect"}));
    let policy = crate::execution_policy(&call, PolicyDecision::Allow, "test");
    let report = success_report(
        call,
        "uncertain",
        json!({"outcome_unknown":true}),
        String::new(),
        vec![],
        policy,
    );
    assert_eq!(
        background_report_status(&report),
        BackgroundTaskStatus::OutcomeUnknown
    );
}

#[tokio::test]
async fn capacity_does_not_evict_unconsumed_verification_reports() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = BackgroundToolSupervisor::new();
    let observer = Arc::new(Observer::default());
    let backend = Arc::new(GatedBackend::new());
    backend.release.add_permits(MAX_RETAINED);
    let runtime = runtime(root.path(), &supervisor, observer.clone(), backend.clone());
    let session = SessionId::new();
    let mut first = None;
    for _ in 0..MAX_RETAINED {
        let call = request(session, "fixture_job", json!({"code":"read"}));
        first.get_or_insert(call.tool_call_id);
        runtime
            .submit_fixture(call, CancellationToken::new())
            .await
            .unwrap();
    }
    settled(&supervisor, session).await;
    let extra = request(session, "fixture_job", json!({"code":"read"}));
    assert!(
        runtime
            .submit_fixture(extra.clone(), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(observer.admissions.load(Ordering::SeqCst), MAX_RETAINED);
    assert!(
        runtime
            .take_background_completed_report(session, first.unwrap())
            .is_some()
    );
    backend.release.add_permits(1);
    runtime
        .submit_fixture(extra, CancellationToken::new())
        .await
        .unwrap();
    settled(&supervisor, session).await;
    assert_eq!(
        supervisor.discard_completed_reports(session, None),
        MAX_RETAINED
    );
    assert_eq!(supervisor.discard_completed_reports(session, None), 0);
    supervisor.shutdown_and_wait().await;
}
