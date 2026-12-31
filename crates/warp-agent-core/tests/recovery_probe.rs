//! T10 probe: fresh-runtime recovery reconciliation over durable T09 state,
//! driven by a fake harness turn observer and scratch paths only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use serde_json::Value;

use warp_agent_core::harness::test_support::{FakeCreateGate, FakeHarness, FakeObserveGate};
use warp_agent_core::harness::{
    ConnectionKind, FormAnswer, FormField, FormFieldKind, FormRequest, Harness,
    HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessError, HarnessEvent, HarnessId,
    HarnessRegistry, InstanceScope, MessageRole, MessageSnapshot, NewSession, PartPayload,
    PartSnapshot, PermissionDecision, PermissionRequest, Prompt, SessionId, SessionState,
    SessionSummary, TurnObservation, TurnObservationRequest,
};
use warp_agent_core::runtime::{
    AutoAllowPolicy, RunPromptRequest, RunRecord, RunState, RuntimePaths, RuntimeService,
    SessionOwnership,
};

const WORKSPACE: &str = "fake-recovery";

fn workspace_capabilities() -> HarnessCapabilities {
    HarnessCapabilities::OPENCODE_V1
}

fn workspace_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(WORKSPACE);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn workspace_registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(WORKSPACE),
            label: "Fake recovery workspace",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: workspace_capabilities(),
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("workspace descriptor registers");
    (registry, HarnessId::new(WORKSPACE))
}

fn scratch(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "warp-agent-recovery-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Recovery chat".into(),
        parent: None,
        directory: Some(directory.to_path_buf()),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
    }
}

fn prompt(text: &str) -> Prompt {
    Prompt {
        text: text.into(),
        choice: Default::default(),
        background: false,
        attachments: Vec::new(),
        command: None,
        skill: None,
    }
}

fn permission_request(session: &str, id: &str) -> PermissionRequest {
    PermissionRequest {
        id: id.into(),
        session: SessionId::new(session),
        action: "bash".into(),
        resources: vec!["ls".into()],
        message: Some("run ls".into()),
        diff: None,
    }
}

fn form_request(session: &str, id: &str) -> FormRequest {
    FormRequest {
        id: id.into(),
        session: SessionId::new(session),
        title: "Proceed?".into(),
        fields: vec![FormField {
            id: "choice".into(),
            title: "Pick".into(),
            kind: FormFieldKind::Text,
            required: true,
            options: vec!["a".into(), "b".into()],
        }],
    }
}

fn message(id: &str, session: &str, role: MessageRole) -> MessageSnapshot {
    MessageSnapshot {
        id: id.into(),
        session: SessionId::new(session),
        role,
        created_ms: 1,
        completed_ms: None,
        provider: None,
        model: None,
        variant: None,
        error: None,
        tokens: None,
        cost_micros: None,
    }
}

fn text_part(part_id: &str, session: &str, message_id: &str, text: &str) -> PartSnapshot {
    PartSnapshot {
        id: part_id.into(),
        session: SessionId::new(session),
        message_id: message_id.into(),
        payload: PartPayload::Text(text.into()),
    }
}

fn send(sender: &Sender<HarnessEvent>, event: HarnessEvent) {
    sender.try_send(event).expect("fake event sends");
}

struct FakeRecords {
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    create_calls: Arc<Mutex<Vec<NewSession>>>,
    permission_replies: Arc<Mutex<Vec<(SessionId, String, PermissionDecision)>>>,
    form_replies: Arc<Mutex<Vec<(SessionId, String, FormAnswer)>>>,
    interrupts: Arc<Mutex<Vec<SessionId>>>,
    deleted_sessions: Arc<Mutex<Vec<SessionId>>>,
    observe_requests: Arc<Mutex<Vec<(SessionId, TurnObservationRequest)>>>,
}

impl FakeRecords {
    fn new(fake: &FakeHarness) -> Self {
        Self {
            prompt_calls: Arc::clone(&fake.prompt_calls),
            create_calls: Arc::clone(&fake.create_calls),
            permission_replies: Arc::clone(&fake.permission_replies),
            form_replies: Arc::clone(&fake.form_replies),
            interrupts: Arc::clone(&fake.interrupts),
            deleted_sessions: Arc::clone(&fake.deleted_sessions),
            observe_requests: Arc::clone(&fake.observe_requests),
        }
    }

    fn prompt_calls(&self) -> Vec<(SessionId, Prompt)> {
        self.prompt_calls.lock().expect("prompt calls").clone()
    }

    fn create_calls(&self) -> Vec<NewSession> {
        self.create_calls.lock().expect("create calls").clone()
    }

    fn permission_replies(&self) -> Vec<(SessionId, String, PermissionDecision)> {
        self.permission_replies
            .lock()
            .expect("permission replies")
            .clone()
    }

    fn form_replies(&self) -> Vec<(SessionId, String, FormAnswer)> {
        self.form_replies.lock().expect("form replies").clone()
    }

    fn interrupts(&self) -> Vec<SessionId> {
        self.interrupts.lock().expect("interrupts").clone()
    }

    fn deleted_sessions(&self) -> Vec<SessionId> {
        self.deleted_sessions.lock().expect("deletions").clone()
    }

    fn observe_prompts(&self) -> Vec<(SessionId, Vec<String>)> {
        self.observe_requests
            .lock()
            .expect("observe requests")
            .iter()
            .map(|(session, request)| (session.clone(), request.prompt_texts.clone()))
            .collect()
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("condition within timeout");
}

async fn wait_prompt_calls(records: &FakeRecords, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if records.prompt_calls().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("prompt call within timeout");
}

async fn wait_sent_file(paths: &RuntimePaths, run: &str) {
    let path = paths.runs_dir.join(format!("{run}.json"));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let sent = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.get("sent").and_then(Value::as_bool))
                .unwrap_or(false);
            if sent {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("sent fact written within timeout");
}

async fn wait_run_accepted(service: &RuntimeService, run: &warp_agent_core::runtime::RunId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service.get_run(run).await.expect("run").accepted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("run accepted within timeout");
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("document reads"))
        .expect("valid JSON")
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("document serializes"),
    )
    .expect("document writes");
}

fn run_file(paths: &RuntimePaths, run: &warp_agent_core::runtime::RunId) -> PathBuf {
    paths.runs_dir.join(format!("{}.json", run.as_str()))
}

fn edit_run(
    paths: &RuntimePaths,
    run: &warp_agent_core::runtime::RunId,
    edit: impl FnOnce(&mut Value),
) {
    let path = run_file(paths, run);
    let mut value = read_json(&path);
    edit(&mut value);
    write_json(&path, &value);
}

fn edit_runtime(paths: &RuntimePaths, edit: impl FnOnce(&mut Value)) {
    let mut value = read_json(&paths.runtime_state_file);
    edit(&mut value);
    write_json(&paths.runtime_state_file, &value);
}

fn drain_events(
    events: &Receiver<warp_agent_core::runtime::RuntimeEvent>,
) -> Vec<warp_agent_core::runtime::RuntimeEvent> {
    let mut drained = Vec::new();
    while let Ok(event) = events.try_recv() {
        drained.push(event);
    }
    drained
}

struct DurableSetup {
    root: PathBuf,
    paths: RuntimePaths,
    workspace: HarnessId,
    directory: PathBuf,
    session: SessionId,
    run: RunRecord,
}

/// Create one durable active follow-up run through the real T09 service and
/// then drop the service without shutdown, simulating a host crash.
async fn durable_active_run(tag: &str) -> DurableSetup {
    let root = scratch(tag);
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace) = workspace_registry();
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let session = SessionId::new("s-run");
    let submitted = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                session.clone(),
                prompt("original prompt"),
            )
            .with_idempotency_key(format!("key-{tag}")),
        )
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run = service.get_run(&submitted.id).await.expect("active run");
    drop(service);
    drop(sender);
    DurableSetup {
        root,
        paths,
        workspace,
        directory,
        session,
        run,
    }
}

/// Create one durable active background new-session run and drop the service
/// without shutdown, simulating a host crash with a runtime-created session.
async fn durable_background_run(tag: &str) -> DurableSetup {
    let root = scratch(tag);
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace) = workspace_registry();
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("original background prompt"),
            )
            .with_background(true)
            .with_idempotency_key(format!("key-{tag}")),
        )
        .await
        .expect("background run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-run"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run = service.get_run(&submitted.id).await.expect("active run");
    assert!(run.background, "the durable setup is a background run");
    assert!(run.session_created_by_run);
    drop(service);
    drop(sender);
    DurableSetup {
        root,
        paths,
        workspace,
        directory,
        session: SessionId::new("s-run"),
        run,
    }
}

fn fresh_service(
    paths: &RuntimePaths,
    fake: FakeHarness,
) -> (RuntimeService, FakeRecords, Sender<HarnessEvent>) {
    let (registry, _) = workspace_registry();
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fresh fake registers");
    (service, records, sender)
}

fn fresh_fake(directory: &Path) -> FakeHarness {
    FakeHarness::new(WORKSPACE)
        .scoped(directory.to_path_buf())
        .seed_session(summary("s-run", directory))
}

fn instant_auto_allow() -> AutoAllowPolicy {
    AutoAllowPolicy {
        enabled: true,
        instant: true,
        ..AutoAllowPolicy::default()
    }
}

#[tokio::test]
async fn completed_observation_settles_the_result_without_a_prompt() {
    let setup = durable_active_run("completed").await;
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation(TurnObservation::completed("recovered answer"));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    let events = service.subscribe();
    service.recover().await.expect("recover");
    let terminal = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("recovered answer"));
    assert!(
        records.prompt_calls().is_empty(),
        "completed turns are never re-prompted"
    );
    assert!(drain_events(&events).iter().any(|event| matches!(
        event,
        warp_agent_core::runtime::RuntimeEvent::Run(
            warp_agent_core::runtime::RunEvent::Updated(record)
        ) if record.state == RunState::Completed && record.result.as_deref() == Some("recovered answer")
    )));
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["state"],
        "completed"
    );
}

#[tokio::test]
async fn active_observation_reattaches_and_follows_without_a_prompt() {
    let setup = durable_active_run("active").await;
    let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::active());
    let (service, records, sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let attached = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(attached.state, RunState::Running);
    assert!(
        records.prompt_calls().is_empty(),
        "active turns are never re-prompted"
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-active", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-active", "s-run", "msg-active", "followed answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&setup.run.id))
        .await
        .expect("reattached turn completes")
        .expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("followed answer"));
    assert!(records.prompt_calls().is_empty());
}

#[tokio::test]
async fn concurrent_shutdown_blocks_completed_recovery_settlement() {
    let setup = durable_active_run("shutdown-completed").await;
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation(TurnObservation::completed("would settle"))
        .with_observation_gate(FakeObserveGate {
            entered: entered_tx,
            release: release_rx,
        });
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    let events = service.subscribe();
    let recover = {
        let service = service.clone();
        tokio::spawn(async move { service.recover().await })
    };
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("observation reaches the gate")
        .expect("gate sends");
    let shutdown = {
        let service = service.clone();
        tokio::spawn(async move { service.shutdown().await })
    };
    wait_until(|| service.is_shutdown()).await;
    let _ = release_tx.try_send(());
    tokio::time::timeout(Duration::from_secs(2), shutdown)
        .await
        .expect("shutdown completes after observation returns")
        .expect("shutdown task joins")
        .expect("shutdown succeeds");
    let _report = tokio::time::timeout(Duration::from_secs(2), recover)
        .await
        .expect("recovery joins")
        .expect("recovery task joins")
        .expect("recovery reports blocked instead of settling");
    let preserved = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(preserved.state, RunState::Running);
    assert!(!preserved.is_terminal());
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["state"],
        "running"
    );
    assert!(records.prompt_calls().is_empty());
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.id == setup.run.id && record.is_terminal()
        )),
        "concurrent shutdown publishes no terminal recovery outcome"
    );
}

#[tokio::test]
async fn concurrent_shutdown_blocks_recovery_continuation_prompt() {
    let setup = durable_active_run("shutdown-continue").await;
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation(TurnObservation::idle_with_prompt())
        .with_observation_gate(FakeObserveGate {
            entered: entered_tx,
            release: release_rx,
        });
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    let recover = {
        let service = service.clone();
        tokio::spawn(async move { service.recover().await })
    };
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("observation reaches the gate")
        .expect("gate sends");
    let shutdown = {
        let service = service.clone();
        tokio::spawn(async move { service.shutdown().await })
    };
    wait_until(|| service.is_shutdown()).await;
    let _ = release_tx.try_send(());
    tokio::time::timeout(Duration::from_secs(2), shutdown)
        .await
        .expect("shutdown completes after observation returns")
        .expect("shutdown task joins")
        .expect("shutdown succeeds");
    let _report = tokio::time::timeout(Duration::from_secs(2), recover)
        .await
        .expect("recovery joins")
        .expect("recovery task joins")
        .expect("recovery reports blocked instead of sending");
    let preserved = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(preserved.state, RunState::Running);
    assert_eq!(preserved.recovery_attempts, 0);
    assert!(
        records.prompt_calls().is_empty(),
        "concurrent shutdown prevents a recovery continuation prompt"
    );
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["state"],
        "running"
    );
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["recovery_attempts"],
        0
    );
}

#[tokio::test]
async fn idle_with_recorded_prompt_sends_one_distinct_continuation_in_the_same_session() {
    let setup = durable_active_run("idle-continue").await;
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    wait_prompt_calls(&records, 1).await;
    let calls = records.prompt_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0, setup.session,
        "continuation targets the same session"
    );
    assert_ne!(
        calls[0].1.text, setup.run.prompt.text,
        "continuation text differs from the original"
    );
    assert!(calls[0].1.text.contains("restart") || calls[0].1.text.contains("continue"));
    let observing = records.observe_prompts();
    assert_eq!(observing.len(), 1);
    assert!(
        observing[0]
            .1
            .iter()
            .any(|text| text == &setup.run.prompt.text)
    );
    assert!(observing[0].1.iter().any(|text| text == &calls[0].1.text));
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Running);
    assert_eq!(record.recovery_attempts, 1);
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["recovery_attempts"],
        1
    );
    assert!(records.create_calls().is_empty());
    assert!(records.interrupts().is_empty());
    // The recorded continuation is followed as a new turn; assistant progress
    // resets the attempt budget.
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-cont", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-cont", "s-run", "msg-cont", "continued"),
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service
                .get_run(&setup.run.id)
                .await
                .expect("run")
                .recovery_attempts
                == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("progress resets the recovery attempt budget");
    wait_until(|| {
        read_json(&run_file(&setup.paths, &setup.run.id))["recovery_attempts"].as_u64() == Some(0)
    })
    .await;
    assert_eq!(
        service
            .get_run(&setup.run.id)
            .await
            .expect("run")
            .recovery_attempts,
        0
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&setup.run.id))
        .await
        .expect("continued turn completes")
        .expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("continued"));
    assert_eq!(terminal.recovery_attempts, 0);
}

#[tokio::test]
async fn recovery_attempt_limit_interrupts_without_a_prompt() {
    let setup = durable_active_run("attempt-limit").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["recovery_attempts"] = 3.into();
    });
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    let reason = record.error.expect("interruption reason persisted");
    assert!(
        reason.contains("attempt") || reason.contains("limit"),
        "{reason}"
    );
    assert!(
        records.prompt_calls().is_empty(),
        "the attempt limit never prompts"
    );
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["state"],
        "interrupted"
    );
}

#[tokio::test]
async fn second_recovery_in_the_same_restart_does_not_send_another_continuation() {
    let setup = durable_active_run("one-per-restart").await;
    let fake = fresh_fake(&setup.directory).with_turn_observations(vec![
        TurnObservation::idle_with_prompt(),
        TurnObservation::idle_with_prompt(),
    ]);
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("first recover");
    wait_prompt_calls(&records, 1).await;
    service.recover().await.expect("second recover");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "one recovery prompt per run per restart"
    );
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    assert!(
        record.error.is_some(),
        "the no-progress attempt records a reason"
    );
}

#[tokio::test]
async fn never_accepted_prompt_resubmits_the_original_once_in_the_same_session() {
    let setup = durable_active_run("never-accepted").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["sent"] = false.into();
        doc["accepted"] = false.into();
        doc["state"] = "running".into();
    });
    let fake = fresh_fake(&setup.directory).with_turn_observations(vec![
        TurnObservation::never_accepted(),
        TurnObservation::never_accepted(),
    ]);
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    wait_prompt_calls(&records, 1).await;
    let calls = records.prompt_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, setup.session);
    assert_eq!(
        calls[0].1.text, setup.run.prompt.text,
        "the original prompt is resubmitted"
    );
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Running);
    assert_eq!(record.recovery_attempts, 1);
    service.recover().await.expect("second recover");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "the original is resubmitted at most once"
    );
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
}

#[tokio::test]
async fn durable_send_facts_block_never_accepted_resubmission() {
    for (tag, sent, accepted) in [
        ("never-accepted-sent", true, false),
        ("never-accepted-accepted", false, true),
        ("never-accepted-both", true, true),
    ] {
        let setup = durable_active_run(tag).await;
        edit_run(&setup.paths, &setup.run.id, |doc| {
            doc["sent"] = sent.into();
            doc["accepted"] = accepted.into();
        });
        let fake =
            fresh_fake(&setup.directory).with_turn_observation(TurnObservation::never_accepted());
        let (service, records, _sender) = fresh_service(&setup.paths, fake);
        service.recover().await.expect("recover");
        let record = service.get_run(&setup.run.id).await.expect("run");
        assert_eq!(record.state, RunState::Interrupted, "{tag}");
        assert!(
            records.prompt_calls().is_empty(),
            "{tag}: durable send facts forbid resubmitting the original prompt"
        );
        assert_eq!(record.recovery_attempts, 0, "{tag}");
    }
}

#[tokio::test]
async fn non_assistant_or_step_parts_do_not_reset_the_recovery_attempt_budget() {
    let setup = durable_active_run("progress-filter").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["recovery_attempts"] = 2.into();
    });
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    wait_prompt_calls(&records, 1).await;
    assert_eq!(
        service
            .get_run(&setup.run.id)
            .await
            .expect("run")
            .recovery_attempts,
        3
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("user-echo", "s-run", MessageRole::User),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("user-echo-part", "s-run", "user-echo", "original prompt"),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: PartSnapshot {
                id: "step-start".into(),
                session: setup.session.clone(),
                message_id: "assistant-step".into(),
                payload: PartPayload::StepStart,
            },
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: PartSnapshot {
                id: "step-finish".into(),
                session: setup.session.clone(),
                message_id: "assistant-step".into(),
                payload: PartPayload::StepFinish,
            },
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service
                .get_run(&setup.run.id)
                .await
                .expect("run")
                .last_progress
                .as_deref()
                == Some("part:step-finish")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("non-progress parts observed");
    assert_eq!(
        service
            .get_run(&setup.run.id)
            .await
            .expect("run")
            .recovery_attempts,
        3,
        "user echoes and step markers must not reset the attempt budget"
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("assistant-progress", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part(
                "assistant-progress-part",
                "s-run",
                "assistant-progress",
                "work",
            ),
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service
                .get_run(&setup.run.id)
                .await
                .expect("run")
                .recovery_attempts
                == 0
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("real assistant progress resets the budget");
}

#[tokio::test]
async fn background_recovery_prompt_is_masked_for_a_non_background_adapter() {
    let setup = durable_background_run("background-recovery").await;
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    wait_prompt_calls(&records, 1).await;
    let calls = records.prompt_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, setup.session);
    assert!(
        !calls[0].1.background,
        "a non-background-capable adapter must not receive background=true on recovery"
    );
    assert_ne!(calls[0].1.text, setup.run.prompt.text);
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-background", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part(
                "part-background",
                "s-run",
                "msg-background",
                "background done",
            ),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&setup.run.id))
        .await
        .expect("background continuation completes")
        .expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("background done"));
    wait_until(|| records.deleted_sessions().contains(&setup.session)).await;
    assert!(
        service.list_sessions().await.expect("sessions").is_empty(),
        "the background session stays retired and is not recreated by recovery"
    );
}

#[tokio::test]
async fn cancel_after_recovery_created_a_session_retires_it() {
    let setup = durable_active_run("cancel-created-session").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["session"] = Value::Null;
        doc["session_created_by_run"] = false.into();
        doc["sent"] = false.into();
        doc["accepted"] = false.into();
        doc["state"] = "queued".into();
    });
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = fresh_fake(&setup.directory).with_create_gate(FakeCreateGate {
        entered: entered_tx,
        release: release_rx,
    });
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    let recovering = service.clone();
    let task = tokio::spawn(async move { recovering.recover().await });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("create session entered")
        .expect("gate signal");
    service
        .cancel_run(&setup.run.id)
        .await
        .expect("cancel latches while creation is in flight");
    release_tx.try_send(()).expect("release create");
    let report = task.await.expect("recover task").expect("recover succeeds");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Cancelled);
    assert!(
        report
            .outcome(&setup.run.id)
            .is_some_and(|outcome| matches!(
                outcome,
                warp_agent_core::recovery::RecoveryOutcome::Cancelled { .. }
            ))
    );
    assert!(
        records.prompt_calls().is_empty(),
        "cancel wins before the original prompt is sent"
    );
    assert_eq!(records.create_calls().len(), 1);
    assert_eq!(
        records.deleted_sessions(),
        vec![setup.session.clone()],
        "the session created during recovery is deleted, not leaked"
    );
    assert!(service.list_sessions().await.expect("sessions").is_empty());
}

#[tokio::test]
async fn never_accepted_prompt_creates_a_session_and_sends_the_original_once() {
    let setup = durable_active_run("never-accepted-create").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["session"] = Value::Null;
        doc["session_created_by_run"] = false.into();
        doc["sent"] = false.into();
        doc["accepted"] = false.into();
        doc["state"] = "queued".into();
    });
    let fake = fresh_fake(&setup.directory);
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    wait_prompt_calls(&records, 1).await;
    assert_eq!(
        records.create_calls().len(),
        1,
        "creation never happened, so recovery creates it"
    );
    let calls = records.prompt_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, setup.session);
    assert_eq!(calls[0].1.text, setup.run.prompt.text);
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.session.as_ref(), Some(&setup.session));
    assert!(record.session_created_by_run);
    assert_eq!(record.state, RunState::Running);
    assert_eq!(record.recovery_attempts, 1);
    assert!(
        records.observe_prompts().is_empty(),
        "there was no session to observe"
    );
}

#[tokio::test]
async fn missing_session_marks_interrupted_without_a_prompt_or_replacement() {
    let setup = durable_active_run("missing-session").await;
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::missing_session());
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    let reason = record.error.expect("missing-session reason");
    assert!(reason.contains("session"), "{reason}");
    assert!(records.prompt_calls().is_empty());
    assert!(
        records.create_calls().is_empty(),
        "recovery never creates a replacement session"
    );
    assert!(records.deleted_sessions().is_empty());
}

#[tokio::test]
async fn missing_harness_marks_failed_without_a_prompt_or_replacement() {
    let setup = durable_active_run("missing-harness").await;
    let service = RuntimeService::with_paths(HarnessRegistry::new(), setup.paths.clone());
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Failed);
    let reason = record.error.expect("harness reason");
    assert!(
        reason.contains("harness") || reason.contains("unknown"),
        "{reason}"
    );
    assert_eq!(
        read_json(&run_file(&setup.paths, &setup.run.id))["state"],
        "failed"
    );
}

#[tokio::test]
async fn indeterminate_observation_marks_interrupted_with_the_reason() {
    let setup = durable_active_run("indeterminate").await;
    let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::indeterminate(
        "backend cannot establish turn state",
    ));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    let reason = record.error.expect("indeterminate reason");
    assert!(
        reason.contains("backend cannot establish turn state"),
        "{reason}"
    );
    assert!(records.prompt_calls().is_empty());
}

#[tokio::test]
async fn an_adapter_without_observation_evidence_interrupts_conservatively() {
    let setup = durable_active_run("unsupported-observe").await;
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation_error(HarnessError::Unsupported("observe_turn"));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    let reason = record.error.expect("conservative reason");
    assert!(reason.contains("observe"), "{reason}");
    assert!(records.prompt_calls().is_empty());
}

#[tokio::test]
async fn a_concrete_observation_error_marks_failed_with_the_reason() {
    let setup = durable_active_run("failed-observe").await;
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation_error(HarnessError::Failed("backend down".into()));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Failed);
    let reason = record.error.expect("concrete failure reason");
    assert!(reason.contains("backend down"), "{reason}");
    assert!(records.prompt_calls().is_empty());
}

#[tokio::test]
async fn waiting_permission_restores_the_ask_and_manual_reply_resumes() {
    let setup = durable_active_run("waiting-permission").await;
    let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::waiting(
        vec![permission_request("s-run", "perm-1")],
        Vec::new(),
    ));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.set_auto_allow_policy(AutoAllowPolicy {
        enabled: false,
        ..AutoAllowPolicy::default()
    });
    let events = service.subscribe();
    service.recover().await.expect("recover");
    assert!(
        drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Ask(
                warp_agent_core::runtime::AskEvent::Asked(ask)
            ) if ask.id == "perm-1"
        )),
        "restored asks are exposed to current subscribers"
    );
    let asks = service.pending_asks().await.expect("asks");
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].kind, warp_agent_core::runtime::AskKind::Permission);
    assert_eq!(asks[0].auto_countdown, None);
    assert_eq!(
        service.get_run(&setup.run.id).await.expect("run").state,
        RunState::Waiting
    );
    assert!(records.prompt_calls().is_empty());
    assert!(
        records.permission_replies().is_empty(),
        "recovery itself never answers"
    );
    service.tick_auto_allow().await.expect("tick");
    assert!(records.permission_replies().is_empty(), "auto-allow is off");
    let resolution = service
        .reply_permission("perm-1", PermissionDecision::Once)
        .await
        .expect("manual permission reply");
    assert_eq!(resolution.id, "perm-1");
    assert_eq!(records.permission_replies().len(), 1);
    assert_eq!(records.permission_replies()[0].2, PermissionDecision::Once);
    assert!(service.pending_asks().await.expect("asks").is_empty());
    assert_eq!(
        service.get_run(&setup.run.id).await.expect("run").state,
        RunState::Running
    );
}

#[tokio::test]
async fn waiting_permission_uses_current_auto_allow_and_answers_only_through_the_tick() {
    let setup = durable_active_run("waiting-auto-allow").await;
    let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::waiting(
        vec![permission_request("s-run", "perm-auto")],
        Vec::new(),
    ));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.set_auto_allow_policy(instant_auto_allow());
    service.recover().await.expect("recover");
    let asks = service.pending_asks().await.expect("asks");
    assert_eq!(asks.len(), 1);
    assert_eq!(
        asks[0].auto_countdown,
        Some(0),
        "instant auto-allow arms immediately"
    );
    assert!(
        records.permission_replies().is_empty(),
        "recovery does not answer the ask itself"
    );
    assert!(records.prompt_calls().is_empty());
    service.tick_auto_allow().await.expect("tick");
    assert_eq!(records.permission_replies().len(), 1);
    assert_eq!(
        records.permission_replies()[0].2,
        PermissionDecision::Always
    );
    assert!(service.pending_asks().await.expect("asks").is_empty());
    assert!(records.prompt_calls().is_empty());
}

#[tokio::test]
async fn waiting_question_restores_but_is_never_auto_answered() {
    let setup = durable_active_run("waiting-question").await;
    let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::waiting(
        Vec::new(),
        vec![form_request("s-run", "form-1")],
    ));
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.set_auto_allow_policy(instant_auto_allow());
    service.recover().await.expect("recover");
    let asks = service.pending_asks().await.expect("asks");
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].kind, warp_agent_core::runtime::AskKind::Question);
    assert_eq!(asks[0].auto_countdown, None);
    assert_eq!(
        service.get_run(&setup.run.id).await.expect("run").state,
        RunState::Waiting
    );
    service.tick_auto_allow().await.expect("tick");
    assert!(
        records.form_replies().is_empty(),
        "questions are never auto-answered"
    );
    assert_eq!(service.pending_asks().await.expect("asks").len(), 1);
    let answer = FormAnswer {
        values: std::collections::BTreeMap::from([("choice".to_string(), serde_json::json!("a"))]),
    };
    service
        .reply_question("form-1", answer)
        .await
        .expect("manual form reply");
    assert_eq!(records.form_replies().len(), 1);
    assert!(service.pending_asks().await.expect("asks").is_empty());
}

#[tokio::test]
async fn waiting_run_keeps_waiting_with_reason_when_the_backend_no_longer_exposes_the_ask() {
    for (tag, observation) in [
        (
            "waiting-empty-ask",
            TurnObservation::waiting(Vec::new(), Vec::new()),
        ),
        ("waiting-idle-ask", TurnObservation::idle_with_prompt()),
    ] {
        let setup = durable_active_run(tag).await;
        edit_run(&setup.paths, &setup.run.id, |doc| {
            doc["state"] = "waiting".into();
        });
        let fake = fresh_fake(&setup.directory).with_turn_observation(observation);
        let (service, records, _sender) = fresh_service(&setup.paths, fake);
        service.recover().await.expect("recover");
        let record = service.get_run(&setup.run.id).await.expect("run");
        assert_eq!(record.state, RunState::Waiting, "{tag}");
        let reason = record.error.expect("waiting reason");
        assert!(
            reason.contains("waiting") || reason.contains("ask"),
            "{tag}: {reason}"
        );
        assert!(service.pending_asks().await.expect("asks").is_empty());
        assert!(
            records.prompt_calls().is_empty(),
            "{tag}: no continuation past an unresolved ask"
        );
        assert_eq!(
            read_json(&run_file(&setup.paths, &setup.run.id))["state"],
            "waiting"
        );
    }
}

#[tokio::test]
async fn persisted_cancel_wins_before_observation_or_prompt() {
    let setup = durable_active_run("persisted-cancel").await;
    edit_run(&setup.paths, &setup.run.id, |doc| {
        doc["cancel_requested"] = true.into();
    });
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Cancelled);
    assert!(records.prompt_calls().is_empty());
    assert!(
        records.observe_prompts().is_empty(),
        "persisted cancel short-circuits recovery"
    );
}

#[tokio::test]
async fn cancel_arriving_during_observation_wins_and_sends_no_prompt() {
    let setup = durable_active_run("cancel-during-recovery").await;
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = fresh_fake(&setup.directory)
        .with_turn_observation(TurnObservation::idle_with_prompt())
        .with_observation_gate(FakeObserveGate {
            entered: entered_tx,
            release: release_rx,
        });
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    let recovering = service.clone();
    let task = tokio::spawn(async move { recovering.recover().await });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("observer entered")
        .expect("gate signal");
    let cancelling = service.clone();
    let cancel_run = setup.run.id.clone();
    let cancel_task = tokio::spawn(async move { cancelling.cancel_run(&cancel_run).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service
                .get_run(&setup.run.id)
                .await
                .expect("run")
                .cancel_requested
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("cancel intent persisted while observation is blocked");
    release_tx.try_send(()).expect("release observer");
    let report = task.await.expect("recover task").expect("recover succeeds");
    let cancel_result = cancel_task
        .await
        .expect("cancel task")
        .expect("cancel returns");
    assert!(
        report
            .outcome(&setup.run.id)
            .is_some_and(|outcome| matches!(
                outcome,
                warp_agent_core::recovery::RecoveryOutcome::Cancelled { .. }
            )),
        "{report:?}"
    );
    let _ = cancel_result;
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Cancelled);
    assert!(
        records.prompt_calls().is_empty(),
        "cancel wins before any recovery prompt"
    );
}

#[tokio::test]
async fn external_unmanaged_and_client_owned_turns_are_never_touched() {
    for (tag, mode) in [
        ("external-session", "external"),
        ("unmanaged-session", "unmanaged"),
        ("client-owned-run", "client"),
    ] {
        let setup = durable_active_run(tag).await;
        if mode == "client" {
            edit_run(&setup.paths, &setup.run.id, |doc| {
                doc["owner"] = "client".into();
            });
        } else {
            edit_runtime(&setup.paths, |doc| {
                doc["sessions"][0]["ownership"] = mode.into();
            });
        }
        let before = read_json(&run_file(&setup.paths, &setup.run.id));
        let fake = fresh_fake(&setup.directory).with_turn_observation(TurnObservation::waiting(
            vec![permission_request("s-run", "perm-guard")],
            vec![form_request("s-run", "form-guard")],
        ));
        let (service, records, _sender) = fresh_service(&setup.paths, fake);
        service.recover().await.expect("recover");
        let record = service.get_run(&setup.run.id).await.expect("run");
        assert_eq!(record.state, RunState::Running, "{tag}");
        assert_eq!(
            read_json(&run_file(&setup.paths, &setup.run.id)),
            before,
            "{tag}: ineligible run record is untouched"
        );
        assert!(records.prompt_calls().is_empty(), "{tag}");
        assert!(records.create_calls().is_empty(), "{tag}");
        assert!(records.deleted_sessions().is_empty(), "{tag}");
        assert!(records.permission_replies().is_empty(), "{tag}");
        assert!(records.form_replies().is_empty(), "{tag}");
        assert!(
            service.pending_asks().await.expect("asks").is_empty(),
            "{tag}"
        );
        let sessions = service.list_sessions().await.expect("sessions");
        assert_eq!(sessions.len(), 1, "{tag}");
        if mode != "client" {
            assert_eq!(
                sessions[0].ownership,
                if mode == "external" {
                    SessionOwnership::External
                } else {
                    SessionOwnership::Unmanaged
                }
            );
        } else {
            assert_eq!(sessions[0].ownership, SessionOwnership::Runtime);
        }
        let _ = (setup.root, setup.workspace);
    }
}

#[tokio::test]
async fn three_restarts_allow_three_continuations_and_the_fourth_recovery_interrupts() {
    let setup = durable_active_run("three-restarts").await;
    for attempt in 1..=3u32 {
        let fake =
            fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
        let (service, records, sender) = fresh_service(&setup.paths, fake);
        service.recover().await.expect("recover");
        wait_prompt_calls(&records, 1).await;
        assert_eq!(records.prompt_calls().len(), 1, "attempt {attempt}");
        let record = service.get_run(&setup.run.id).await.expect("run");
        assert_eq!(record.state, RunState::Running, "attempt {attempt}");
        assert_eq!(record.recovery_attempts, attempt, "attempt {attempt}");
        wait_until(|| {
            read_json(&run_file(&setup.paths, &setup.run.id))["recovery_attempts"].as_u64()
                == Some(attempt as u64)
        })
        .await;
        drop(service);
        drop(sender);
    }
    let fake =
        fresh_fake(&setup.directory).with_turn_observation(TurnObservation::idle_with_prompt());
    let (service, records, _sender) = fresh_service(&setup.paths, fake);
    service.recover().await.expect("fourth recover");
    let record = service.get_run(&setup.run.id).await.expect("run");
    assert_eq!(record.state, RunState::Interrupted);
    let reason = record.error.expect("attempt limit reason");
    assert!(
        reason.contains("attempt") || reason.contains("limit"),
        "{reason}"
    );
    assert!(
        records.prompt_calls().is_empty(),
        "the fourth recovery must not send a fourth continuation"
    );
    assert_eq!(record.recovery_attempts, 3);
}

#[test]
fn recovery_state_machine_has_no_adapter_specific_branches_or_names() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for relative in [
        "src/recovery/mod.rs",
        "src/recovery/reconcile.rs",
        "src/recovery/adopt.rs",
        "src/harness/observation.rs",
    ] {
        let text = std::fs::read_to_string(root.join(relative)).expect("recovery source reads");
        let lower = text.to_ascii_lowercase();
        for forbidden in ["opencode", "fake-recovery"] {
            assert!(
                !lower.contains(forbidden),
                "{relative} must stay adapter-neutral; found {forbidden}"
            );
        }
        assert!(
            !text.contains("HarnessId::new("),
            "{relative} must not branch on a concrete harness id"
        );
    }
    let service =
        std::fs::read_to_string(root.join("src/runtime/service.rs")).expect("service source reads");
    // Test modules may name concrete harness ids in their fakes; the runtime
    // *recovery* logic must not. Only the production source is scanned.
    let service = service
        .split("#[cfg(test)]")
        .next()
        .unwrap_or(service.as_str());
    let lower = service.to_ascii_lowercase();
    for forbidden in ["opencode", "opencode-v2"] {
        assert!(
            !lower.contains(forbidden),
            "runtime recovery must not name adapter {forbidden}"
        );
    }
}
