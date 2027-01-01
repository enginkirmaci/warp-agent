//! T09 probe: durable runtime state, per-run journal and idempotency, all on
//! injected scratch paths and deterministic crash seams.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use serde_json::{Value, json};

use warp_agent_core::harness::test_support::{FakeCreateGate, FakeHarness};
use warp_agent_core::harness::{
    Attachment, CommandRun, ConnectionKind, Harness, HarnessCapabilities, HarnessConfig,
    HarnessDescriptor, HarnessEvent, HarnessId, HarnessReattach, HarnessRegistry, InstanceScope,
    ManagedChildIdentity, ManagedChildRecord, MessageRole, MessageSnapshot, ModelChoice,
    NewSession, PartPayload, PartSnapshot, PermissionRequest, Prompt, SessionId, SessionState,
    SessionSummary,
};
use warp_agent_core::runtime::{
    AutoAllowPolicy, JournalFaults, RunId, RunPromptRequest, RunState, RuntimeDiagnosticKind,
    RuntimePaths, RuntimeService, RuntimeServiceConfig, ServiceError, SessionOwnership,
};
use warp_agent_core::settings::AppSettings;

const WORKSPACE: &str = "fake-journal";
const EXTERNAL_WORKSPACE: &str = "fake-journal-ext";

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

fn external_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(EXTERNAL_WORKSPACE);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn registry_with(extra: bool) -> (HarnessRegistry, HarnessId, Option<HarnessId>) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(WORKSPACE),
            label: "Fake journal workspace",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: workspace_capabilities(),
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("workspace descriptor registers");
    let extra_id = if extra {
        registry
            .register(HarnessDescriptor {
                id: HarnessId::new(EXTERNAL_WORKSPACE),
                label: "Fake external workspace",
                default_executable: "fake",
                connection: ConnectionKind::Managed,
                scope: InstanceScope::Workspace,
                capabilities: workspace_capabilities(),
                launch: None,
                factory: Some(external_factory),
            })
            .expect("external descriptor registers");
        Some(HarnessId::new(EXTERNAL_WORKSPACE))
    } else {
        None
    };
    (registry, HarnessId::new(WORKSPACE), extra_id)
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-runtime-journal-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Journal chat".into(),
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
        choice: ModelChoice::default(),
        background: false,
        attachments: Vec::new(),
        command: None,
        skill: None,
    }
}

fn permission_ask(session: &str, id: &str) -> HarnessEvent {
    HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id: id.into(),
            session: SessionId::new(session),
            action: "bash".into(),
            resources: vec!["ls".into()],
            message: Some("run ls".into()),
            diff: None,
        },
    }
}

async fn wait_diagnostics_above(service: &RuntimeService, baseline: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service.diagnostics().await.expect("diagnostics").len() > baseline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("diagnostic written within timeout");
}

async fn wait_run_state(
    service: &RuntimeService,
    run: &warp_agent_core::runtime::RunId,
    state: RunState,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service.get_run(run).await.expect("run").state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("run state within timeout");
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

fn send(sender: &Sender<HarnessEvent>, event: HarnessEvent) {
    sender.try_send(event).expect("fake event sends");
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

struct FakeRecords {
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    create_calls: Arc<Mutex<Vec<NewSession>>>,
    interrupts: Arc<Mutex<Vec<SessionId>>>,
}

impl FakeRecords {
    fn new(fake: &FakeHarness) -> Self {
        Self {
            prompt_calls: Arc::clone(&fake.prompt_calls),
            create_calls: Arc::clone(&fake.create_calls),
            interrupts: Arc::clone(&fake.interrupts),
        }
    }

    fn prompt_calls(&self) -> Vec<(SessionId, Prompt)> {
        self.prompt_calls.lock().expect("prompt calls").clone()
    }

    fn create_calls(&self) -> Vec<NewSession> {
        self.create_calls.lock().expect("create calls").clone()
    }

    fn interrupts(&self) -> Vec<SessionId> {
        self.interrupts.lock().expect("interrupts").clone()
    }
}

struct ReleaseOnDrop(Option<Sender<()>>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.try_send(());
        }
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
    .expect("prompt send within timeout");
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

fn drain_events(
    events: &Receiver<warp_agent_core::runtime::RuntimeEvent>,
) -> Vec<warp_agent_core::runtime::RuntimeEvent> {
    let mut drained = Vec::new();
    while let Ok(event) = events.try_recv() {
        drained.push(event);
    }
    drained
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("document reads"))
        .expect("valid JSON")
}

fn service_with(
    paths: RuntimePaths,
    registry: HarnessRegistry,
    faults: JournalFaults,
) -> RuntimeService {
    let config = RuntimeServiceConfig {
        paths,
        journal_faults: faults,
        ..Default::default()
    };
    RuntimeService::with_config(registry, config)
}

#[tokio::test]
async fn a_durable_run_is_persisted_before_ack_and_idempotency_dedupes_active_and_terminal() {
    let root = scratch("idempotency");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-idem", &directory));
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

    let mut request = RunPromptRequest::follow_up(
        workspace.clone(),
        Some(directory.clone()),
        SessionId::new("s-idem"),
        prompt("do idempotent work"),
    );
    request.idempotency_key = Some("client-key-1".into());
    let submitted = service
        .submit_prompt(request.clone())
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;

    let duplicate = service
        .submit_prompt(request.clone())
        .await
        .expect("active duplicate returns existing");
    assert_eq!(duplicate.id, submitted.id);
    assert_eq!(records.prompt_calls().len(), 1, "no second send");
    assert_eq!(records.create_calls().len(), 0, "follow-up creates nothing");
    let found = service
        .find_run_by_idempotency("client-key-1")
        .await
        .expect("idempotency lookup")
        .expect("mapping exists");
    assert_eq!(found.id, submitted.id);
    assert_eq!(
        read_json(
            &paths
                .runs_dir
                .join(format!("{}.json", submitted.id.as_str()))
        )["idempotency_key"],
        "client-key-1"
    );
    assert!(
        !paths.runtime_state_file.exists()
            || read_json(&paths.runtime_state_file)
                .get("idempotency")
                .is_none(),
        "runtime.json never carries the derived idempotency map"
    );

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-idem"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-a", "s-idem", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-a", "s-idem", "msg-a", "idempotent answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-idem"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run completes")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("idempotent answer"));
    let duplicate = service
        .submit_prompt(request)
        .await
        .expect("terminal duplicate returns existing");
    assert_eq!(duplicate, terminal);
    assert_eq!(records.prompt_calls().len(), 1);

    service.shutdown().await.expect("shutdown");
    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        fresh
            .find_run_by_idempotency("client-key-1")
            .await
            .expect("idempotency lookup")
            .expect("mapping survives restart"),
        terminal
    );
    let mut restart_request = RunPromptRequest::follow_up(
        workspace.clone(),
        Some(directory.clone()),
        SessionId::new("s-idem"),
        prompt("another wording"),
    );
    restart_request.idempotency_key = Some("client-key-1".into());
    let duplicate = fresh
        .submit_prompt(restart_request)
        .await
        .expect("duplicate after restart returns existing");
    assert_eq!(
        duplicate, terminal,
        "a duplicate key never starts a second turn after restart"
    );
    assert_eq!(
        fresh.get_run(&submitted.id).await.expect("durable run"),
        terminal
    );
}

#[tokio::test]
async fn a_missing_idempotency_key_mints_distinct_runs_and_invalid_keys_are_rejected() {
    let root = scratch("missing-key");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-keys", &directory));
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

    for invalid in [
        String::new(),
        "   ".into(),
        "bad\nkey".into(),
        "x".repeat(129),
    ] {
        let mut request = RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-keys"),
            prompt("invalid key"),
        );
        request.idempotency_key = Some(invalid);
        let error = service
            .submit_prompt(request)
            .await
            .expect_err("invalid idempotency key is refused");
        assert!(matches!(error, ServiceError::Invalid(_)), "{error:?}");
        assert!(error.to_string().starts_with("invalid:"), "{error}");
    }
    assert!(records.prompt_calls().is_empty());
    assert!(service.list_runs().await.expect("runs").is_empty());
    assert!(
        !paths.runs_dir.exists(),
        "invalid submissions create no run journal files"
    );
    assert!(
        !paths.runtime_state_file.exists()
            || read_json(&paths.runtime_state_file)
                .get("idempotency")
                .is_none(),
        "invalid submissions persist no idempotency map"
    );

    let first = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-keys"),
            prompt("first"),
        ))
        .await
        .expect("first run");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, first.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-keys"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-1", "s-keys", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("p-1", "s-keys", "msg-1", "one"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-keys"),
            state: SessionState::Idle,
        },
    );
    let first = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&first.id))
        .await
        .expect("first completes")
        .expect("record");
    let second = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-keys"),
            prompt("second"),
        ))
        .await
        .expect("second run");
    assert_ne!(first.id, second.id, "missing key mints a new run");
    assert_ne!(first.id.as_str(), "");
    for id in [first.id.as_str(), second.id.as_str()] {
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "run id must be filesystem-safe: {id}"
        );
    }
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_run_is_persisted_before_prompt_send_and_failed_persistence_blocks_the_send() {
    let root = scratch("persist-before-send");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-before-send", &directory));
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("persist first"),
            )
            .with_new_session(NewSession {
                title: Some("Persist first".into()),
                parent: None,
                directory: Some(directory.clone()),
                choice: ModelChoice::default(),
            }),
        )
        .await
        .expect("run accepted");
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let initial = read_json(&run_file);
    assert_eq!(initial["state"], "queued");
    assert_eq!(initial["sent"], false);
    assert_eq!(initial["accepted"], false);
    assert_eq!(initial["workspace"], directory.to_string_lossy().as_ref());
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    let after_send = read_json(&run_file);
    assert_eq!(after_send["sent"], true, "the send fact is durable");
    assert_eq!(
        after_send["session"], "s-before-send",
        "the session id is persisted after creation"
    );
    assert_eq!(after_send["session_created_by_run"], true);
    service.shutdown().await.expect("shutdown");

    let root = scratch("persist-failure-blocks-send");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-blocked-send", &directory));
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    faults.fail_next_run_write();
    let error = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory),
            prompt("never send"),
        ))
        .await
        .expect_err("initial run intent persistence fails");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().starts_with("unavailable:"), "{error}");
    assert!(records.prompt_calls().is_empty());
    assert!(
        !paths.runtime_state_file.exists(),
        "no state is acknowledged when the run file cannot be persisted"
    );

    let root = scratch("state-failure-rolls-back");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-state-fail", &directory));
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let runtime_before =
        std::fs::read(&paths.runtime_state_file).expect("runtime state after refresh");
    faults.fail_next_runtime_state_write();
    let error = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-state-fail"),
            prompt("state write fails"),
        ))
        .await
        .expect_err("runtime state persistence fails");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert!(records.prompt_calls().is_empty());
    assert!(
        service.list_runs().await.expect("runs").is_empty(),
        "no run is acknowledged when the ownership/runtime-state batch cannot be persisted"
    );
    assert!(
        std::fs::read(&paths.runtime_state_file).expect("runtime state bytes") == runtime_before,
        "the failed submit leaves runtime.json unchanged"
    );
    assert!(
        std::fs::read_dir(&paths.runs_dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "the per-run file is rolled back when the runtime index write fails"
    );
}

#[tokio::test]
async fn a_persist_failure_after_session_creation_blocks_the_prompt_send() {
    let root = scratch("pre-send-gate");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-gated-send", &directory))
        .with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        });
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let release_guard = ReleaseOnDrop(Some(release_tx));
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory.clone()),
            prompt("blocked after create"),
        ))
        .await
        .expect("run accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("session creation reaches the gate")
        .expect("gate sends");
    assert!(records.prompt_calls().is_empty());

    faults.fail_next_run_write();
    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("persistence failure still settles a terminal record")
        .expect("run record");
    assert_ne!(
        terminal.state,
        RunState::Completed,
        "a failed session binding never sends the prompt"
    );
    assert!(records.prompt_calls().is_empty());
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    assert_ne!(read_json(&run_file)["state"], "completed");
}

#[tokio::test]
async fn terminal_state_is_persisted_before_the_completion_event_and_waiter_wakeup() {
    let root = scratch("terminal-fault");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-terminal", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let events = service.subscribe();
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory.clone()),
            prompt("terminal ordering"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-t", "s-terminal", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("p-t", "s-terminal", "msg-t", "terminal answer"),
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // The text is the last of them, and its own write must be over
            // before the next one is made to fail.
            if drain_events(&events).iter().any(|event| {
                matches!(
                    event,
                    warp_agent_core::runtime::RuntimeEvent::Harness {
                        event: HarnessEvent::PartSnapshot { .. },
                        ..
                    }
                )
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("accepted/progress persisted in memory");
    // Drain the expected harness/progress events before the failed settle.
    let _ = drain_events(&events);
    faults.fail_next_run_write();
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal"),
            state: SessionState::Idle,
        },
    );
    wait_until(|| faults.failed_run_writes() >= 1).await;
    let still_running = service.get_run(&submitted.id).await.expect("run");
    assert_eq!(
        still_running.state,
        RunState::Running,
        "a failed terminal write must not expose a terminal in-memory record"
    );
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.id == submitted.id && record.state == RunState::Completed
        )),
        "no completion event before the terminal record is durable"
    );
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    assert_eq!(read_json(&run_file)["state"], "running");

    // The failed write was one-shot; another idle settles and delivers once.
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("retry settles")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("terminal answer"));
    assert_eq!(read_json(&run_file)["state"], "completed");
    assert_eq!(read_json(&run_file)["result"], "terminal answer");
    assert!(
        drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.id == submitted.id && record.state == RunState::Completed
        )),
        "the completion event lands once the terminal record is durable"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_intent_is_persisted_before_interrupt_and_survives_restart() {
    let root = scratch("cancel-intent");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel", &directory));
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
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-cancel"),
            prompt("cancel me"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel"),
            state: SessionState::Busy,
        },
    );
    let cancelled = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches");
    assert!(
        !cancelled.is_terminal(),
        "the turn is still active after the cancel intent"
    );
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    assert_eq!(
        read_json(&run_file)["cancel_requested"],
        true,
        "cancel intent is durable before settlement/interrupt"
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("cancelled run settles")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Cancelled);
    assert!(terminal.cancel_requested);
    service.shutdown().await.expect("shutdown");
    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    let restored = fresh
        .get_run(&submitted.id)
        .await
        .expect("durable cancelled run");
    assert_eq!(restored.state, RunState::Cancelled);
    assert!(restored.cancel_requested);
}

#[tokio::test]
async fn fresh_runtime_restores_runs_sessions_ownership_defaults_workspaces_and_prompt() {
    let root = scratch("restore");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let raw_directory = PathBuf::from(format!("{}/", directory.display()));
    let (registry, workspace, external_workspace) = registry_with(true);
    let external_workspace = external_workspace.expect("external descriptor");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(raw_directory.clone())
        .seed_session(summary("s-restore", &raw_directory));
    let ext_fake = FakeHarness::new(EXTERNAL_WORKSPACE)
        .scoped(raw_directory.clone())
        .seed_session(summary("s-external", &raw_directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .register_instance(Box::new(ext_fake))
        .expect("ext fake registers");
    service
        .refresh_sessions(&workspace, Some(&raw_directory))
        .await
        .expect("workspace session indexed");
    service
        .refresh_sessions(&external_workspace, Some(&raw_directory))
        .await
        .expect("external session indexed");
    service
        .set_session_ownership(
            &external_workspace,
            &SessionId::new("s-external"),
            SessionOwnership::External,
        )
        .await
        .expect("external ownership recorded");

    let rich_prompt = Prompt {
        text: "restore this prompt".into(),
        choice: ModelChoice {
            model: Some("provider/model".into()),
            agent: Some("agent-x".into()),
            variant: Some("high".into()),
        },
        background: false,
        attachments: vec![Attachment {
            filename: "note.txt".into(),
            mime: "text/plain".into(),
            bytes: Arc::new(vec![1, 2, 3, 4]),
        }],
        command: Some(CommandRun {
            name: "review".into(),
            text: "/review all".into(),
        }),
        skill: None,
    };
    let new_session = NewSession {
        title: Some("Durable title".into()),
        parent: None,
        directory: Some(directory.clone()),
        choice: rich_prompt.choice.clone(),
    };
    let request = RunPromptRequest::follow_up(
        workspace.clone(),
        Some(raw_directory.clone()),
        SessionId::new("s-restore"),
        rich_prompt.clone(),
    )
    .with_new_session(new_session.clone())
    .with_idempotency_key("restore-key");
    let submitted = service
        .submit_prompt(request.clone())
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    assert!(
        !submitted.prompt_fingerprint.is_empty(),
        "a prompt fingerprint is recorded"
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-restore"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-restore", "s-restore", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part(
                "part-restore",
                "s-restore",
                "msg-restore",
                "restored answer",
            ),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-restore"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run completes")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Completed);
    assert!(terminal.sent);
    assert!(terminal.accepted);
    assert!(!terminal.session_created_by_run);
    assert_eq!(terminal.recovery_attempts, 0);
    assert!(terminal.last_progress.is_some());
    assert_eq!(terminal.model.as_deref(), Some("provider/model"));
    assert_eq!(terminal.variant.as_deref(), Some("high"));
    assert_eq!(terminal.agent.as_deref(), Some("agent-x"));
    assert_eq!(terminal.prompt.choice, rich_prompt.choice);
    assert!(terminal.prompt.text.is_empty());
    assert!(terminal.prompt.attachments.is_empty());
    assert!(
        terminal
            .prompt
            .command
            .as_ref()
            .is_some_and(|command| command.name == "review" && command.text.is_empty())
    );
    assert_eq!(terminal.new_session, new_session);

    let workspaces = service.workspaces().await.expect("workspaces");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].path, directory.to_string_lossy());
    let runtime_doc = read_json(&paths.runtime_state_file);
    assert_eq!(runtime_doc["schema_version"], 1);
    assert_eq!(
        runtime_doc["workspaces"][0]["path"],
        directory.to_string_lossy().as_ref()
    );
    assert_eq!(runtime_doc["sessions"].as_array().map(Vec::len), Some(2));
    assert!(
        runtime_doc.get("runs").is_none(),
        "runtime.json no longer writes the derived run index: {runtime_doc}"
    );
    assert!(
        runtime_doc.get("idempotency").is_none(),
        "runtime.json no longer writes the derived idempotency map: {runtime_doc}"
    );
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let durable = read_json(&run_file);
    assert_eq!(durable["schema_version"], 1);
    assert_eq!(durable["prompt_stripped"], true);
    assert_eq!(durable["prompt"]["text"], "");
    assert!(
        durable["prompt"]["attachments"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert_eq!(durable["prompt"]["command"]["name"], "review");
    assert_eq!(durable["prompt"]["command"]["text"], "");
    assert_eq!(durable["prompt_fingerprint"], submitted.prompt_fingerprint);
    assert_eq!(durable["new_session"]["title"], "Durable title");
    assert_eq!(durable["session_ownership"], "runtime");
    assert_eq!(durable["accepted"], true);
    assert_eq!(durable["sent"], true);
    assert!(
        !std::fs::read_to_string(&run_file)
            .expect("run bytes")
            .contains('\n'),
        "run records are compact single-line JSON"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&paths.runtime_state_file)
                .expect("runtime state metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&run_file)
                .expect("run metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(
        std::fs::read_dir(&paths.runs_dir)
            .expect("runs dir")
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".tmp")),
        "atomic temp files are cleaned up"
    );

    service.shutdown().await.expect("shutdown");
    let (registry, _, _) = registry_with(true);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        fresh.get_run(&submitted.id).await.expect("restored run"),
        terminal
    );
    assert_eq!(
        fresh.list_runs().await.expect("restored list"),
        vec![terminal.clone()]
    );
    let sessions = fresh.list_sessions().await.expect("restored sessions");
    assert_eq!(sessions.len(), 2);
    let runtime_session = sessions
        .iter()
        .find(|session| session.id == SessionId::new("s-restore"))
        .expect("runtime session restored");
    assert_eq!(runtime_session.ownership, SessionOwnership::Runtime);
    assert_eq!(runtime_session.directory, Some(raw_directory.clone()));
    let external_session = sessions
        .iter()
        .find(|session| session.id == SessionId::new("s-external"))
        .expect("external session restored");
    assert_eq!(external_session.ownership, SessionOwnership::External);
    assert_eq!(
        fresh.workspaces().await.expect("restored workspaces"),
        workspaces
    );
    assert_eq!(
        fresh
            .find_run_by_idempotency("restore-key")
            .await
            .expect("idempotency lookup")
            .expect("mapping restored"),
        terminal
    );
    assert_eq!(
        fresh
            .submit_prompt(request)
            .await
            .expect("duplicate after restart"),
        terminal,
        "a duplicate key returns the restored terminal run"
    );
    assert!(fresh.list_runs().await.expect("runs").len() == 1);
}

#[tokio::test]
async fn corrupt_and_unsupported_documents_are_left_untouched_and_reported() {
    let root = scratch("diagnostics");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-valid", &directory));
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
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory.clone()),
            prompt("valid run"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-valid"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-valid", "s-valid", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-valid", "s-valid", "msg-valid", "valid answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-valid"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("valid run completes")
        .expect("terminal run");
    service.shutdown().await.expect("shutdown");
    let valid_run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));

    let corrupt_runtime = "{not json";
    std::fs::write(&paths.runtime_state_file, corrupt_runtime).expect("corrupt runtime");
    let unsupported_run_path = paths.runs_dir.join("run_unsupported.json");
    let unsupported_run = r#"{"schema_version":99,"run":"run_unsupported","harness":"fake-journal","state":"running"}"#;
    std::fs::write(&unsupported_run_path, unsupported_run).expect("unsupported run");
    let corrupt_run_path = paths.runs_dir.join("run_corrupt.json");
    let corrupt_run = "{broken";
    std::fs::write(&corrupt_run_path, corrupt_run).expect("corrupt run");
    let valid_run_before = std::fs::read(&valid_run_file).expect("valid run bytes");

    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    let diagnostics = fresh.diagnostics().await.expect("diagnostics");
    let find = |path: &Path| {
        diagnostics
            .iter()
            .find(|diagnostic| diagnostic.path == path)
            .unwrap_or_else(|| panic!("diagnostic for {}", path.display()))
    };
    assert_eq!(
        find(&paths.runtime_state_file).kind,
        RuntimeDiagnosticKind::Corrupt
    );
    assert_eq!(
        find(&unsupported_run_path).kind,
        RuntimeDiagnosticKind::Newer
    );
    assert_eq!(find(&corrupt_run_path).kind, RuntimeDiagnosticKind::Corrupt);
    assert_eq!(
        std::fs::read_to_string(&paths.runtime_state_file).expect("runtime bytes"),
        corrupt_runtime
    );
    assert_eq!(
        std::fs::read_to_string(&unsupported_run_path).expect("unsupported bytes"),
        unsupported_run
    );
    assert_eq!(
        std::fs::read_to_string(&corrupt_run_path).expect("corrupt bytes"),
        corrupt_run
    );
    assert_eq!(
        std::fs::read(&valid_run_file).expect("valid run bytes"),
        valid_run_before,
        "the valid run file is not rewritten on load"
    );
    assert_eq!(
        fresh
            .get_run(&submitted.id)
            .await
            .expect("valid run loaded"),
        terminal
    );
    assert!(
        fresh.list_sessions().await.expect("sessions").is_empty(),
        "the corrupt runtime directory is not imported"
    );
    assert!(
        fresh
            .list_runs()
            .await
            .expect("runs")
            .iter()
            .all(|run| run.id != warp_agent_core::runtime::RunId::new("run_unsupported")),
        "unsupported run files are not imported"
    );
    assert!(
        !paths.runtime_state_file.with_extension("json.bad").exists()
            && !unsupported_run_path.with_extension("json.bad").exists()
            && !corrupt_run_path.with_extension("json.bad").exists(),
        "documents are not moved aside"
    );
}

#[tokio::test]
async fn unsupported_runtime_versions_are_reported_and_a_removed_run_file_is_simply_gone() {
    for (tag, document, kind) in [
        (
            "unversioned",
            r#"{"sessions":[],"runs":[]}"#,
            RuntimeDiagnosticKind::Unsupported,
        ),
        (
            "older",
            r#"{"schema_version":0,"sessions":[],"runs":[]}"#,
            RuntimeDiagnosticKind::Unsupported,
        ),
        (
            "newer",
            r#"{"schema_version":99,"sessions":[],"runs":[]}"#,
            RuntimeDiagnosticKind::Newer,
        ),
    ] {
        let root = scratch(&format!("runtime-version-{tag}"));
        std::fs::create_dir_all(&root).expect("root");
        let paths = RuntimePaths::under(&root);
        std::fs::write(&paths.runtime_state_file, document).expect("runtime doc");
        let (registry, _, _) = registry_with(false);
        let service = RuntimeService::with_paths(registry, paths.clone());
        let diagnostics = service.diagnostics().await.expect("diagnostics");
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.path == paths.runtime_state_file)
            .unwrap_or_else(|| panic!("{tag}: runtime diagnostic"));
        assert_eq!(diagnostic.kind, kind, "{tag}");
        assert_eq!(
            std::fs::read_to_string(&paths.runtime_state_file).expect("runtime bytes"),
            document
        );
    }

    let root = scratch("missing-run-file");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-missing", &directory));
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory),
            prompt("missing later"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    service.shutdown().await.expect("shutdown");
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    std::fs::remove_file(&run_file).expect("remove run file");
    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths);
    let diagnostics = fresh.diagnostics().await.expect("diagnostics");
    assert!(
        diagnostics.iter().all(|diagnostic| {
            diagnostic.kind != RuntimeDiagnosticKind::MissingRun
                || !diagnostic.message.contains(submitted.id.as_str())
        }),
        "a removed run file is no longer an index inconsistency: {diagnostics:?}"
    );
    assert!(fresh.list_runs().await.expect("runs").is_empty());
}

#[tokio::test]
async fn fresh_runtime_dedupes_an_active_run_without_starting_a_second_turn() {
    let root = scratch("active-restart");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-active", &directory));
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
    let request = RunPromptRequest::follow_up(
        workspace.clone(),
        Some(directory.clone()),
        SessionId::new("s-active"),
        prompt("active work"),
    )
    .with_idempotency_key("active-restart-key");
    let submitted = service
        .submit_prompt(request.clone())
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-active"),
            state: SessionState::Busy,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let run = service.get_run(&submitted.id).await.expect("run");
            if run.accepted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("active run accepted");
    let active = service.get_run(&submitted.id).await.expect("active run");
    assert_eq!(active.state, RunState::Running);
    assert!(active.idempotency_key.is_some());
    drop(service);

    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    let restored = fresh
        .get_run(&submitted.id)
        .await
        .expect("restored active run");
    assert_eq!(restored, active);
    let duplicate = fresh
        .submit_prompt(request)
        .await
        .expect("active duplicate after restart returns existing");
    assert_eq!(duplicate.id, active.id);
    assert_eq!(duplicate.state, RunState::Running);
    assert_eq!(
        fresh
            .find_run_by_idempotency("active-restart-key")
            .await
            .expect("lookup")
            .expect("mapping"),
        active
    );
    fresh.shutdown().await.expect("fresh shutdown");
}

#[tokio::test]
async fn current_schema_unknown_keys_survive_runtime_and_run_saves() {
    let root = scratch("unknown-state-keys");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-unknown", &directory));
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
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-unknown"),
            prompt("unknown keys"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));

    let mut runtime = read_json(&paths.runtime_state_file);
    runtime["future_state"] = json!({"kept": true});
    std::fs::write(
        &paths.runtime_state_file,
        serde_json::to_string_pretty(&runtime).expect("runtime json"),
    )
    .expect("write runtime");
    let mut run = read_json(&run_file);
    run["future_run"] = json!({"kept": 7});
    std::fs::write(
        &run_file,
        serde_json::to_string_pretty(&run).expect("run json"),
    )
    .expect("write run");

    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-unknown"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-u", "s-unknown", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-u", "s-unknown", "msg-u", "unknown answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-unknown"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run completes")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(read_json(&run_file)["future_run"]["kept"], 7);
    assert_eq!(
        read_json(&paths.runtime_state_file)["future_state"]["kept"],
        true
    );
    assert_eq!(read_json(&run_file)["state"], "completed");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn corrupt_and_noncurrent_runtime_state_is_never_replaced_by_normal_changes() {
    for (tag, original) in [
        ("corrupt", "{not json"),
        (
            "unversioned",
            r#"{"sessions":[],"runs":[],"idempotency":{}}"#,
        ),
        (
            "older",
            r#"{"schema_version":0,"sessions":[],"runs":[],"idempotency":{}}"#,
        ),
        (
            "newer",
            r#"{"schema_version":99,"sessions":[],"runs":[],"idempotency":{}}"#,
        ),
    ] {
        let root = scratch(&format!("state-untouched-{tag}"));
        let paths = RuntimePaths::under(&root);
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(&paths.runtime_state_file, original).expect("seed runtime state");
        let directory = root.join("project");
        std::fs::create_dir_all(&directory).expect("project dir");
        let (registry, workspace, _) = registry_with(false);
        let fake = FakeHarness::new(WORKSPACE)
            .scoped(directory.clone())
            .seed_session(summary("s-untouched", &directory));
        let records = FakeRecords::new(&fake);
        let service = RuntimeService::with_paths(registry, paths.clone());
        let before = service.diagnostics().await.expect("diagnostics").len();
        service
            .register_instance(Box::new(fake))
            .expect("fake registers");
        let _ = service.refresh_sessions(&workspace, Some(&directory)).await;
        assert_eq!(
            std::fs::read_to_string(&paths.runtime_state_file).expect("runtime bytes"),
            original,
            "{tag}: a session change must not replace a non-current runtime document"
        );
        let after_session = service.diagnostics().await.expect("diagnostics").len();
        assert!(
            after_session > before,
            "{tag}: refusing the session write records a diagnostic"
        );
        let error = service
            .create_session_with_ownership(
                &workspace,
                Some(&directory),
                NewSession {
                    title: Some("attempted state change".into()),
                    ..NewSession::default()
                },
                SessionOwnership::Runtime,
            )
            .await
            .expect_err("a runtime-state change must refuse the non-current runtime document");
        assert!(
            matches!(error, ServiceError::Unavailable(_)),
            "{tag}: {error:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&paths.runtime_state_file).expect("runtime bytes"),
            original,
            "{tag}: a state change must not replace a non-current runtime document"
        );
        assert!(
            records.prompt_calls().is_empty(),
            "{tag}: a refused state change sends no prompt"
        );
        let after_run = service.diagnostics().await.expect("diagnostics").len();
        assert!(
            after_run > after_session,
            "{tag}: refusing the state write records a diagnostic"
        );
        let run_files: Vec<PathBuf> = std::fs::read_dir(&paths.runs_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            run_files.is_empty(),
            "{tag}: a refused state change leaves no run file; found {run_files:?}"
        );
    }
}

#[tokio::test]
async fn startup_retention_prunes_expired_terminal_runs_and_their_idempotency() {
    let root = scratch("retention-recovery");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-retain", &directory));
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
    let submitted = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace,
                Some(directory),
                SessionId::new("s-retain"),
                prompt("retention candidate"),
            )
            .with_idempotency_key("retain-key"),
        )
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-retain"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-retain", "s-retain", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-retain", "s-retain", "msg-retain", "retained answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-retain"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run completes")
        .expect("terminal run");
    assert_eq!(terminal.state, RunState::Completed);
    service.shutdown().await.expect("shutdown");

    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let mut doc = read_json(&run_file);
    doc["created_ms"] = json!(1);
    doc["updated_ms"] = json!(1);
    std::fs::write(&run_file, serde_json::to_string(&doc).expect("run json"))
        .expect("expired run written");

    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        fresh
            .get_run(&submitted.id)
            .await
            .expect("loaded before recovery")
            .state,
        RunState::Completed
    );
    assert_eq!(
        fresh
            .find_run_by_idempotency("retain-key")
            .await
            .expect("lookup")
            .expect("mapping")
            .id,
        submitted.id
    );

    fresh.recover().await.expect("recover");
    assert_eq!(
        fresh
            .get_run(&submitted.id)
            .await
            .expect("a live session protects its run records")
            .state,
        RunState::Completed
    );
    assert!(
        run_file.exists(),
        "an old run whose session still exists is never pruned (pinned sessions included)"
    );
    assert_eq!(
        fresh
            .find_run_by_idempotency("retain-key")
            .await
            .expect("lookup")
            .expect("mapping")
            .id,
        submitted.id
    );
    fresh.shutdown().await.expect("shutdown");

    // With the session deleted from the runtime index, the old terminal run
    // is orphaned and retention may remove it.
    let mut runtime_doc = read_json(&paths.runtime_state_file);
    runtime_doc["sessions"] = json!([]);
    std::fs::write(
        &paths.runtime_state_file,
        serde_json::to_string_pretty(&runtime_doc).expect("runtime json"),
    )
    .expect("runtime sessions removed");
    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    fresh.recover().await.expect("recover");
    assert!(
        fresh.get_run(&submitted.id).await.is_err(),
        "the expired orphaned terminal run is pruned"
    );
    assert!(!run_file.exists(), "the pruned run file is removed");
    assert!(
        fresh
            .find_run_by_idempotency("retain-key")
            .await
            .expect("lookup")
            .is_none(),
        "the pruned run's idempotency mapping is gone"
    );
}

#[tokio::test]
async fn recovery_compacts_legacy_consumed_run_files_and_cleans_runtime_json() {
    let root = scratch("legacy-compaction");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("workspace");
    std::fs::create_dir_all(&directory).expect("workspace dir");
    std::fs::create_dir_all(&paths.runs_dir).expect("runs dir");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let run_id = "run-legacy-compact";

    let runtime = json!({
        "schema_version": 1,
        "workspaces": [],
        "sessions": [],
        "runs": [{"run": run_id, "owner": "runtime", "harness": WORKSPACE, "state": "completed"}],
        "idempotency": {"legacy-key": run_id},
        "children": [],
        "future_state": {"kept": true}
    });
    std::fs::write(
        &paths.runtime_state_file,
        serde_json::to_string_pretty(&runtime).expect("runtime json"),
    )
    .expect("legacy runtime written");
    let run = json!({
        "schema_version": 1,
        "run": run_id,
        "owner": "runtime",
        "harness": WORKSPACE,
        "workspace": directory.to_string_lossy(),
        "state": "completed",
        "accepted": true,
        "sent": true,
        "idempotency_key": "file-key",
        "created_ms": now,
        "updated_ms": now,
        "prompt": {
            "text": "legacy prompt body",
            "choice": {"model": "provider/model", "agent": null, "variant": null},
            "background": false,
            "attachments": [{"filename": "a.txt", "mime": "text/plain", "bytes": [1, 2, 3]}],
            "command": null
        }
    });
    let run_file = paths.runs_dir.join(format!("{run_id}.json"));
    std::fs::write(
        &run_file,
        serde_json::to_string_pretty(&run).expect("run json"),
    )
    .expect("legacy run written");

    let (registry, _, _) = registry_with(false);
    let service = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        service
            .find_run_by_idempotency("file-key")
            .await
            .expect("lookup")
            .map(|record| record.id),
        Some(RunId::new(run_id)),
        "the run file's idempotency key is the source of truth"
    );
    assert!(
        service
            .find_run_by_idempotency("legacy-key")
            .await
            .expect("lookup")
            .is_none(),
        "the legacy runtime.json idempotency map is ignored"
    );

    service.recover().await.expect("recover");
    let runtime_doc = read_json(&paths.runtime_state_file);
    assert!(
        runtime_doc.get("runs").is_none(),
        "recovery removes the legacy run index: {runtime_doc}"
    );
    assert!(
        runtime_doc.get("idempotency").is_none(),
        "recovery removes the legacy idempotency map: {runtime_doc}"
    );
    assert_eq!(
        runtime_doc["future_state"]["kept"], true,
        "unknown runtime keys still survive the cleanup"
    );
    let compact = std::fs::read_to_string(&run_file).expect("run bytes");
    assert!(
        !compact.contains('\n'),
        "the consumed run file is rewritten as compact single-line JSON"
    );
    let run_doc = read_json(&run_file);
    assert_eq!(run_doc["prompt_stripped"], true);
    assert_eq!(run_doc["prompt"]["text"], "");
    assert!(
        run_doc["prompt"]["attachments"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        run_doc["prompt_fingerprint"]
            .as_str()
            .is_some_and(|fingerprint| !fingerprint.is_empty())
    );
    let restored = service
        .get_run(&RunId::new(run_id))
        .await
        .expect("run still loads");
    assert_eq!(restored.state, RunState::Completed);
    assert!(restored.prompt.text.is_empty());
}

async fn orphan_duplicate_case(tag: &str, active: bool, new_session: bool) {
    let root = scratch(&format!("orphan-{tag}"));
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-orphan", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    if !new_session {
        service
            .refresh_sessions(&workspace, Some(&directory))
            .await
            .expect("session indexed");
    }
    let mut request = if new_session {
        RunPromptRequest::new(
            workspace,
            Some(directory.clone()),
            prompt("orphan new session"),
        )
    } else {
        RunPromptRequest::follow_up(
            workspace,
            Some(directory.clone()),
            SessionId::new("s-orphan"),
            prompt("orphan follow-up"),
        )
    };
    request.idempotency_key = Some(format!("orphan-key-{tag}"));
    let submitted = service
        .submit_prompt(request.clone())
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    let expected = if active {
        send(
            &sender,
            HarnessEvent::SessionStatus {
                session: SessionId::new("s-orphan"),
                state: SessionState::Busy,
            },
        );
        wait_run_accepted(&service, &submitted.id).await;
        service.get_run(&submitted.id).await.expect("active run")
    } else {
        send(
            &sender,
            HarnessEvent::SessionStatus {
                session: SessionId::new("s-orphan"),
                state: SessionState::Busy,
            },
        );
        send(
            &sender,
            HarnessEvent::MessageSnapshot {
                message: message("msg-orphan", "s-orphan", MessageRole::Assistant),
            },
        );
        send(
            &sender,
            HarnessEvent::PartSnapshot {
                part: text_part("part-orphan", "s-orphan", "msg-orphan", "done"),
            },
        );
        send(
            &sender,
            HarnessEvent::SessionStatus {
                session: SessionId::new("s-orphan"),
                state: SessionState::Idle,
            },
        );
        tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
            .await
            .expect("run completes")
            .expect("terminal run")
    };
    std::fs::remove_file(&paths.runtime_state_file).expect("runtime state removed");
    drop(service);

    let (registry, _, _) = registry_with(false);
    let fresh_fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-orphan", &directory));
    let fresh_records = FakeRecords::new(&fresh_fake);
    let fresh = RuntimeService::with_paths(registry, paths.clone());
    fresh
        .register_instance(Box::new(fresh_fake))
        .expect("fresh fake registers");
    let restored = fresh
        .get_run(&submitted.id)
        .await
        .expect("orphan run file imported");
    assert_eq!(restored, expected, "{tag}: orphan run restores same record");
    assert!(
        fresh
            .diagnostics()
            .await
            .expect("diagnostics")
            .iter()
            .all(|diagnostic| diagnostic.kind != RuntimeDiagnosticKind::MissingRun),
        "{tag}: run files are the source of truth, not orphan index entries"
    );
    let duplicate = fresh
        .submit_prompt(request)
        .await
        .expect("orphan idempotency key returns the existing run");
    assert_eq!(duplicate.id, submitted.id, "{tag}: same run id");
    assert_eq!(duplicate.state, expected.state, "{tag}: same state");
    assert!(
        fresh_records.prompt_calls().is_empty(),
        "{tag}: no second prompt is sent"
    );
    assert_eq!(
        fresh
            .find_run_by_idempotency(&format!("orphan-key-{tag}"))
            .await
            .expect("lookup")
            .expect("rebuilt mapping")
            .id,
        submitted.id,
        "{tag}: run-file key rebuilds the mapping"
    );
    fresh.shutdown().await.expect("fresh shutdown");
}

#[tokio::test]
async fn orphan_run_files_rebuild_active_idempotency_for_new_session_and_follow_up() {
    orphan_duplicate_case("active-new", true, true).await;
    orphan_duplicate_case("active-follow", true, false).await;
}

#[tokio::test]
async fn orphan_run_files_rebuild_terminal_idempotency_for_new_session_and_follow_up() {
    orphan_duplicate_case("terminal-new", false, true).await;
    orphan_duplicate_case("terminal-follow", false, false).await;
}

#[tokio::test]
async fn conflicting_idempotency_mappings_are_diagnosed_and_resolved_deterministically() {
    let root = scratch("idempotency-conflict");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-conflict", &directory));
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
    let first_request = RunPromptRequest::follow_up(
        workspace.clone(),
        Some(directory.clone()),
        SessionId::new("s-conflict"),
        prompt("first"),
    )
    .with_idempotency_key("conflict-key");
    let first = service
        .submit_prompt(first_request)
        .await
        .expect("first run");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, first.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-conflict"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-first", "s-conflict", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-first", "s-conflict", "msg-first", "first answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-conflict"),
            state: SessionState::Idle,
        },
    );
    let first_terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&first.id))
        .await
        .expect("first completes")
        .expect("terminal run");
    assert_eq!(first_terminal.state, RunState::Completed);

    let second_request = RunPromptRequest::follow_up(
        workspace,
        Some(directory),
        SessionId::new("s-conflict"),
        prompt("second"),
    );
    let second = service
        .submit_prompt(second_request)
        .await
        .expect("second run");
    wait_prompt_calls(&records, 2).await;
    wait_sent_file(&paths, second.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-conflict"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-second", "s-conflict", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-second", "s-conflict", "msg-second", "second answer"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-conflict"),
            state: SessionState::Idle,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), service.wait_run(&second.id))
        .await
        .expect("second completes")
        .expect("terminal run");
    let second_file = paths.runs_dir.join(format!("{}.json", second.id.as_str()));
    let mut second_doc = read_json(&second_file);
    second_doc["idempotency_key"] = json!("conflict-key");
    std::fs::write(
        &second_file,
        serde_json::to_string_pretty(&second_doc).expect("run json"),
    )
    .expect("conflicting run file written");
    drop(service);

    let (registry, _, _) = registry_with(false);
    let fresh = RuntimeService::with_paths(registry, paths);
    let diagnostics = fresh.diagnostics().await.expect("diagnostics");
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.kind == RuntimeDiagnosticKind::Inconsistent
                && diagnostic.message.contains("idempotency")
                && diagnostic.message.contains("conflict")
        }),
        "conflicting idempotency mappings are diagnosed: {diagnostics:?}"
    );
    let mapped = fresh
        .find_run_by_idempotency("conflict-key")
        .await
        .expect("lookup")
        .expect("deterministic winner");
    assert_eq!(
        mapped, first_terminal,
        "the earliest imported run deterministically wins a mapping conflict"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_duplicate_keys_submit_one_run_and_one_prompt() {
    let root = scratch("concurrent-duplicate");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-concurrent", &directory));
    let records = FakeRecords::new(&fake);
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let request = RunPromptRequest::follow_up(
        workspace,
        Some(directory),
        SessionId::new("s-concurrent"),
        prompt("only once"),
    )
    .with_idempotency_key("concurrent-key");
    let mut handles = Vec::new();
    for _ in 0..8 {
        let service = service.clone();
        let request = request.clone();
        handles.push(tokio::spawn(
            async move { service.submit_prompt(request).await },
        ));
    }
    let mut run_ids = Vec::new();
    for handle in handles {
        let run = handle.await.expect("submit task").expect("submit accepted");
        run_ids.push(run.id);
    }
    assert!(
        run_ids.iter().all(|id| id == &run_ids[0]),
        "all concurrent duplicates return one run: {run_ids:?}"
    );
    wait_prompt_calls(&records, 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "only one prompt is ever sent"
    );
    assert_eq!(
        service.list_runs().await.expect("runs").len(),
        1,
        "only one run is recorded"
    );
    assert_eq!(
        service
            .find_run_by_idempotency("concurrent-key")
            .await
            .expect("lookup")
            .expect("mapping")
            .id,
        run_ids[0]
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_second_write_failure_rolls_back_both_files_and_retry_latches() {
    let root = scratch("cancel-rollback");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel-rb", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-cancel-rb"),
            prompt("cancel rollback"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel-rb"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let run_before = read_json(&run_file);
    let runtime_before = read_json(&paths.runtime_state_file);
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Running));
    let error = service
        .cancel_run(&submitted.id)
        .await
        .expect_err("second write failure refuses the cancel latch");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert_eq!(
        read_json(&run_file),
        run_before,
        "the run file is unchanged when the cancel write fails"
    );
    assert_eq!(
        read_json(&paths.runtime_state_file),
        runtime_before,
        "runtime.json is untouched when the cancel latch cannot persist"
    );
    assert!(
        !service
            .get_run(&submitted.id)
            .await
            .expect("run")
            .cancel_requested
    );
    assert!(
        records.interrupts().is_empty(),
        "no interrupt is sent for an unpersisted cancel latch"
    );
    let latched = service
        .cancel_run(&submitted.id)
        .await
        .expect("retry latches the cancel");
    assert!(!latched.state.is_terminal());
    assert_eq!(read_json(&run_file)["cancel_requested"], true);
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel-rb"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("cancelled run settles")
        .expect("terminal run");
    assert_eq!(terminal.state, RunState::Cancelled);
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn targeted_terminal_run_write_fault_is_not_consumed_by_progress_and_rolls_back() {
    let root = scratch("targeted-run-terminal");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-target-run", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-target-run"),
            prompt("targeted terminal"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-target-run"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let baseline = service.diagnostics().await.expect("diagnostics").len();
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Completed));
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-target", "s-target-run", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-target", "s-target-run", "msg-target", "target answer"),
        },
    );
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if read_json(&run_file)["last_progress"]
                .as_str()
                .is_some_and(|progress| progress.starts_with("part:"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("progress persisted");
    assert_eq!(
        faults.failed_run_writes(),
        0,
        "a Running progress write does not consume a terminal-targeted fault"
    );
    let events = service.subscribe();
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-target-run"),
            state: SessionState::Idle,
        },
    );
    wait_diagnostics_above(&service, baseline).await;
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running,
        "a failed terminal write leaves memory nonterminal"
    );
    assert_eq!(read_json(&run_file)["state"], "running");
    assert!(
        read_json(&paths.runtime_state_file).get("runs").is_none(),
        "runtime.json no longer indexes run state"
    );
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.state == RunState::Completed
        )),
        "no completion event is published before the terminal write succeeds"
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-target-run"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run completes on retry")
        .expect("terminal run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(read_json(&run_file)["state"], "completed");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn terminal_second_write_failure_rolls_back_the_run_file_and_event() {
    let root = scratch("terminal-state-rollback");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-terminal-rb", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-terminal-rb"),
            prompt("terminal rollback"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal-rb"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let run_before = read_json(&run_file);
    let runtime_before = read_json(&paths.runtime_state_file);
    let baseline = service.diagnostics().await.expect("diagnostics").len();
    let events = service.subscribe();
    faults.fail_next_runtime_state_write_for(&submitted.id);
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal-rb"),
            state: SessionState::Idle,
        },
    );
    wait_diagnostics_above(&service, baseline).await;
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running
    );
    assert_eq!(read_json(&run_file), run_before);
    assert_eq!(read_json(&paths.runtime_state_file), runtime_before);
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.state == RunState::Completed
        )),
        "the terminal event is suppressed on second-write failure"
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-terminal-rb"),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("retry completes")
        .expect("terminal run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(read_json(&run_file)["state"], "completed");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn blocked_terminal_write_keeps_the_state_lock_free_and_publish_pending() {
    let root = scratch("terminal-barrier");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-barrier", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-barrier"),
            prompt("barrier"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-barrier"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let events = service.subscribe();
    faults.block_next_run_write_for(&submitted.id, Some(RunState::Completed));
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-barrier"),
            state: SessionState::Idle,
        },
    );
    wait_until(|| faults.blocked_run_writes() == 1).await;
    let while_blocked =
        tokio::time::timeout(Duration::from_millis(250), service.get_run(&submitted.id))
            .await
            .expect("the state lock is not held across journal writes")
            .expect("run");
    assert_eq!(while_blocked.state, RunState::Running);
    assert_eq!(read_json(&run_file)["state"], "running");
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.state == RunState::Completed
        )),
        "nothing is published while the terminal write is blocked"
    );
    faults.release_run_write_block();
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("blocked run completes")
        .expect("terminal run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(read_json(&run_file)["state"], "completed");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn progress_events_update_the_run_file_without_rewriting_runtime_state() {
    let root = scratch("progress-no-runtime-rewrite");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-progress", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-progress"),
            prompt("progress only"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-progress"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let runtime_bytes = std::fs::read(&paths.runtime_state_file).expect("runtime bytes");
    let state_attempts = faults.runtime_state_write_attempts();
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-progress", "s-progress", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-progress", "s-progress", "msg-progress", "streamed"),
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if read_json(&run_file)["last_progress"]
                .as_str()
                .is_some_and(|progress| progress.starts_with("part:"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("progress persisted to the run file");
    assert_eq!(
        faults.runtime_state_write_attempts(),
        state_attempts,
        "progress does not write the runtime index"
    );
    assert_eq!(
        std::fs::read(&paths.runtime_state_file).expect("runtime bytes"),
        runtime_bytes,
        "progress leaves runtime.json byte-identical"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_harness_event_write_rolls_back_session_and_ask_state_and_publishes_nothing() {
    let root = scratch("harness-event-rollback");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-event-rb", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory),
            SessionId::new("s-event-rb"),
            prompt("event rollback"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-event-rb"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let events = service.subscribe();
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let run_before = read_json(&run_file);

    let baseline = service.diagnostics().await.expect("diagnostics").len();
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Waiting));
    send(&sender, permission_ask("s-event-rb", "ask-rollback"));
    wait_diagnostics_above(&service, baseline).await;
    assert!(
        service.pending_asks().await.expect("asks").is_empty(),
        "a failed event write rolls back the pending ask"
    );
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running,
        "a failed waiting transition leaves the run Running"
    );
    assert_eq!(read_json(&run_file), run_before);
    assert!(
        drain_events(&events).is_empty(),
        "no harness/ask/run event is published for a failed transition"
    );
    send(&sender, permission_ask("s-event-rb", "ask-rollback"));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service.pending_asks().await.expect("asks").len() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("retried ask is pending");
    wait_run_state(&service, &submitted.id, RunState::Waiting).await;
    let _ = drain_events(&events);

    let baseline = service.diagnostics().await.expect("diagnostics").len();
    faults.fail_next_runtime_state_write();
    send(
        &sender,
        HarnessEvent::SessionCreated {
            session: SessionId::new("s-event-rolled"),
            title: Some("Rolled".into()),
            parent: None,
            agent: None,
        },
    );
    wait_diagnostics_above(&service, baseline).await;
    assert!(
        service
            .list_sessions()
            .await
            .expect("sessions")
            .iter()
            .all(|session| session.id != SessionId::new("s-event-rolled")),
        "a failed session event write rolls back the session index"
    );
    assert!(
        drain_events(&events).is_empty(),
        "no session event is published for a failed harness event"
    );
    send(
        &sender,
        HarnessEvent::SessionCreated {
            session: SessionId::new("s-event-rolled"),
            title: Some("Rolled".into()),
            parent: None,
            agent: None,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if service
                .get_session(&workspace, &SessionId::new("s-event-rolled"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("retried session event lands");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn clean_shutdown_does_not_write_a_terminal_run_state() {
    let root = scratch("shutdown-rollback");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-shutdown-rb", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-shutdown-rb"),
            prompt("shutdown rollback"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-shutdown-rb"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let run_before = read_json(&run_file);
    let events = service.subscribe();
    let baseline = service.diagnostics().await.expect("diagnostics").len();
    // A terminal-state write fault is never consumed: clean shutdown does
    // not settle active runs. Progress/state and the run file stay intact.
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Interrupted));
    service
        .shutdown()
        .await
        .expect("clean shutdown preserves the active run without a terminal write");
    assert!(service.is_shutdown());
    let preserved = service.get_run(&submitted.id).await.expect("run");
    assert_eq!(preserved.state, RunState::Running);
    assert_eq!(read_json(&run_file), run_before);
    assert_eq!(
        service.diagnostics().await.expect("diagnostics").len(),
        baseline
    );
    assert!(
        !drain_events(&events).iter().any(|event| matches!(
            event,
            warp_agent_core::runtime::RuntimeEvent::Run(
                warp_agent_core::runtime::RunEvent::Updated(record)
            ) if record.state == RunState::Interrupted
        )),
        "clean shutdown publishes no interrupted event"
    );
}

#[tokio::test]
async fn current_schema_run_files_missing_required_fields_or_owner_are_rejected() {
    let root = scratch("schema-template");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-template", &directory));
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
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace,
            Some(directory),
            SessionId::new("s-template"),
            prompt("schema template"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-template"),
            state: SessionState::Busy,
        },
    );
    send(
        &sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-template", "s-template", MessageRole::Assistant),
        },
    );
    send(
        &sender,
        HarnessEvent::PartSnapshot {
            part: text_part("part-template", "s-template", "msg-template", "template"),
        },
    );
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-template"),
            state: SessionState::Idle,
        },
    );
    tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("template completes")
        .expect("terminal run");
    let template = read_json(
        &paths
            .runs_dir
            .join(format!("{}.json", submitted.id.as_str())),
    );
    drop(service);

    for (tag, missing, owner) in [
        ("missing-owner", Some("owner"), None),
        ("missing-state", Some("state"), None),
        ("missing-prompt", Some("prompt"), None),
        ("unknown-owner", None, Some("not-an-owner")),
    ] {
        let root = scratch(&format!("schema-{tag}"));
        let paths = RuntimePaths::under(&root);
        let run_file = paths
            .runs_dir
            .join(format!("{}.json", submitted.id.as_str()));
        std::fs::create_dir_all(&paths.runs_dir).expect("runs dir");
        let mut document = template.clone();
        if let Some(missing) = missing {
            document
                .as_object_mut()
                .expect("run object")
                .remove(missing);
        }
        if let Some(owner) = owner {
            document["owner"] = json!(owner);
        }
        std::fs::write(
            &run_file,
            serde_json::to_string_pretty(&document).expect("run json"),
        )
        .expect("run file");
        let (registry, _, _) = registry_with(false);
        let fresh = RuntimeService::with_paths(registry, paths);
        let diagnostics = fresh.diagnostics().await.expect("diagnostics");
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.kind == RuntimeDiagnosticKind::Corrupt && diagnostic.path == run_file
            }),
            "{tag}: current-schema run document is diagnosed as corrupt: {diagnostics:?}"
        );
        assert!(
            fresh.list_runs().await.expect("runs").is_empty(),
            "{tag}: a rejected run is never imported as a default Runtime-owned run"
        );
        assert!(
            fresh.get_run(&submitted.id).await.is_err(),
            "{tag}: the rejected run id is unknown"
        );
    }
}

fn child_state_document(directory: &Path, children: Option<Value>) -> Value {
    let mut document = json!({
        "schema_version": 1,
        "workspaces": [
            {"path": directory.to_string_lossy(), "created_ms": 5, "updated_ms": 10}
        ],
        "sessions": [
            {
                "id": "s-child-schema",
                "harness": WORKSPACE,
                "workspace": directory.to_string_lossy(),
                "title": "Child schema chat",
                "parent": null,
                "running": false,
                "ownership": "runtime",
                "created_ms": 5,
                "updated_ms": 10,
                "origin": null
            }
        ],
        "runs": [],
        "idempotency": {}
    });
    if let Some(children) = children {
        document["children"] = children;
    }
    document
}

async fn assert_child_state_survives(
    tag: &str,
    children: Option<Value>,
) -> (
    RuntimeService,
    HarnessId,
    Vec<warp_agent_core::runtime::RuntimeDiagnostic>,
    RuntimePaths,
    Vec<u8>,
) {
    let root = scratch(&format!("child-schema-{tag}"));
    let paths = RuntimePaths::under(&root);
    let directory = root.join("workspace");
    std::fs::create_dir_all(&directory).expect("workspace dir");
    let document = child_state_document(&directory, children);
    std::fs::create_dir_all(root.as_path()).expect("state root");
    std::fs::write(
        &paths.runtime_state_file,
        serde_json::to_string_pretty(&document).expect("runtime state json"),
    )
    .expect("runtime state writes");
    let before = std::fs::read(&paths.runtime_state_file).expect("state bytes");
    let (registry, workspace, _) = registry_with(false);
    let service = RuntimeService::with_paths(registry, paths.clone());
    let sessions = service.list_sessions().await.expect("sessions");
    assert_eq!(
        sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-child-schema"],
        "{tag}: a bad child record must not drop valid sessions"
    );
    assert_eq!(sessions[0].ownership, SessionOwnership::Runtime);
    assert!(
        service
            .workspaces()
            .await
            .expect("workspaces")
            .iter()
            .any(|workspace| { workspace.path == directory.to_string_lossy() }),
        "{tag}: valid workspaces survive"
    );
    assert_eq!(
        std::fs::read(&paths.runtime_state_file).expect("state bytes"),
        before,
        "{tag}: loading is read-only"
    );
    let diagnostics = service.diagnostics().await.expect("diagnostics");
    (service, workspace, diagnostics, paths, before)
}

#[tokio::test]
async fn malformed_child_records_are_diagnosed_per_record_without_dropping_valid_state() {
    for (tag, children) in [
        (
            "missing-fields",
            json!([{"harness": WORKSPACE, "reattach": {"base_url": "http://127.0.0.1:1"}}]),
        ),
        (
            "wrong-types",
            json!([{
                "harness": WORKSPACE,
                "directory": null,
                "reattach": {
                    "base_url": "http://127.0.0.1:1",
                    "identity": {"pid": "not-a-pid"}
                }
            }]),
        ),
        ("not-an-object", json!(["not-a-child-record"])),
        ("not-an-array", json!("not-a-child-list")),
    ] {
        let (service, workspace, diagnostics, _paths, before) =
            assert_child_state_survives(tag, Some(children)).await;
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.kind == RuntimeDiagnosticKind::Corrupt
                    && diagnostic.path.ends_with("runtime.json")
                    && diagnostic.message.to_ascii_lowercase().contains("child")
            }),
            "{tag}: malformed child record is diagnosed per record: {diagnostics:?}"
        );
        // A later persisted state write accepts the document with the bad
        // child entry (valid state was loaded) and replaces it with clean data.
        let directory = PathBuf::from(
            service
                .workspaces()
                .await
                .expect("workspaces")
                .first()
                .expect("workspace")
                .path
                .clone(),
        );
        let fake = FakeHarness::new(WORKSPACE)
            .scoped(directory.clone())
            .seed_session(summary("s-child-write", &directory));
        service
            .register_instance(Box::new(fake))
            .expect("fake registers for the state write");
        service
            .create_session_with_ownership(
                &workspace,
                Some(&directory),
                NewSession {
                    title: Some("writes runtime state".into()),
                    ..NewSession::default()
                },
                SessionOwnership::Runtime,
            )
            .await
            .expect("state write accepts a document with a bad child record");
        assert!(
            std::fs::read(&_paths.runtime_state_file).expect("state bytes") != before,
            "{tag}: the later state write repaired runtime.json"
        );
    }
}

#[tokio::test]
async fn duplicate_child_records_are_diagnosed_and_one_copy_is_kept() {
    let root = scratch("child-schema-duplicate");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("workspace");
    std::fs::create_dir_all(&directory).expect("workspace dir");
    let record = ManagedChildRecord {
        harness: HarnessId::new(WORKSPACE),
        directory: Some(directory.clone()),
        reattach: HarnessReattach {
            base_url: "http://127.0.0.1:4567".into(),
            identity: ManagedChildIdentity {
                pid: 4242,
                start_time: 7,
                argv: vec![
                    "opencode".into(),
                    "serve".into(),
                    "--hostname".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "4567".into(),
                ],
                executable: Some("/usr/bin/opencode".into()),
                cwd: Some(directory.to_string_lossy().into_owned()),
            },
        },
    };
    let child = serde_json::to_value(&record).expect("child json");
    let document = child_state_document(&directory, Some(json!([child, child])));
    std::fs::write(
        &paths.runtime_state_file,
        serde_json::to_string_pretty(&document).expect("runtime state json"),
    )
    .expect("runtime state writes");
    let (registry, _workspace, _) = registry_with(false);
    let service = RuntimeService::with_paths(registry, paths.clone());
    assert_eq!(
        service
            .list_sessions()
            .await
            .expect("sessions")
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-child-schema"]
    );
    let diagnostics = service.diagnostics().await.expect("diagnostics");
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.kind == RuntimeDiagnosticKind::Inconsistent
                && diagnostic.message.contains("duplicate managed-child")
        }),
        "duplicate child record is diagnosed: {diagnostics:?}"
    );
    // A later state write persists the single kept copy, not both.
    let directory = directory;
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-child-duplicate-write", &directory));
    service
        .register_instance(Box::new(fake))
        .expect("fake registers for the state write");
    service
        .create_session_with_ownership(
            &HarnessId::new(WORKSPACE),
            Some(&directory),
            NewSession {
                title: Some("writes once".into()),
                ..NewSession::default()
            },
            SessionOwnership::Runtime,
        )
        .await
        .expect("state write succeeds");
    let children = read_json(&paths.runtime_state_file)["children"]
        .as_array()
        .cloned()
        .expect("children array");
    assert_eq!(children.len(), 1, "one duplicate copy is kept");
    assert_eq!(children[0]["harness"], WORKSPACE);
}

#[tokio::test]
async fn runtime_state_without_children_is_schema_compatible() {
    let (_service, _workspace, diagnostics, _paths, _before) =
        assert_child_state_survives("absent", None).await;
    assert!(
        !diagnostics.iter().any(|diagnostic| {
            diagnostic.path.ends_with("runtime.json") && diagnostic.message.contains("child")
        }),
        "an older schema-1 document without children loads cleanly: {diagnostics:?}"
    );
}

#[tokio::test]
async fn failed_disconnect_event_rolls_back_send_abort_and_the_prompt_still_sends() {
    let root = scratch("harness-event-send-abort");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-abort", &directory))
        .with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    let baseline = service.diagnostics().await.expect("diagnostics").len();
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory),
            prompt("still sends"),
        ))
        .await
        .expect("run accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("create gate entered")
        .expect("gate signal");
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Failed));
    send(
        &sender,
        HarnessEvent::Disconnected {
            reason: Some("lost".into()),
        },
    );
    wait_diagnostics_above(&service, baseline).await;
    assert!(
        !service
            .get_run(&submitted.id)
            .await
            .expect("run")
            .is_terminal(),
        "a failed disconnect event does not settle the run"
    );
    release_tx.try_send(()).expect("release create gate");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "the rolled-back send_abort does not suppress the prompt send"
    );
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stop_harness_refuses_and_retries_when_run_persistence_fails() {
    let root = scratch("stop-rollback");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let faults = JournalFaults::new();
    let (registry, workspace, _) = registry_with(false);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-stop-rb", &directory));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    let service = service_with(paths.clone(), registry, faults.clone());
    service
        .register_instance(Box::new(fake))
        .expect("fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-stop-rb"),
            prompt("stop rollback"),
        ))
        .await
        .expect("run accepted");
    wait_prompt_calls(&records, 1).await;
    wait_sent_file(&paths, submitted.id.as_str()).await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-stop-rb"),
            state: SessionState::Busy,
        },
    );
    wait_run_accepted(&service, &submitted.id).await;
    let run_file = paths
        .runs_dir
        .join(format!("{}.json", submitted.id.as_str()));
    let run_before = read_json(&run_file);
    faults.fail_next_run_write_for(&submitted.id, Some(RunState::Interrupted));
    let error = service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect_err("stop refuses when terminal run state cannot persist");
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error:?}");
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running,
        "a refused stop leaves the run active"
    );
    assert_eq!(read_json(&run_file), run_before);
    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("stop retry succeeds");
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Interrupted
    );
    assert_eq!(read_json(&run_file)["state"], "interrupted");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn settings_and_auto_allow_are_not_rewritten_by_the_run_journal() {
    let root = scratch("settings-isolation");
    let paths = RuntimePaths::under(&root);
    let (registry, _, _) = registry_with(false);
    let service = RuntimeService::with_paths(registry, paths.clone());
    let candidate = AppSettings {
        show_tooltips: false,
        ..AppSettings::default()
    };
    service
        .set_settings(candidate.clone())
        .await
        .expect("settings saved");
    let settings_before = std::fs::read(&paths.settings_file).expect("settings bytes");
    assert_eq!(
        service.auto_allow_policy(),
        AutoAllowPolicy::from_settings(&candidate)
    );
    assert!(
        !paths.runtime_state_file.exists(),
        "settings-only activity creates no runtime journal"
    );
    assert!(!paths.runs_dir.exists());
    assert_eq!(
        std::fs::read(&paths.settings_file).expect("settings bytes"),
        settings_before
    );
}
