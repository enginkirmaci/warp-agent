//! Runtime prompt-turn probe: runtime-owned runs create or adopt sessions,
//! stream events, settle on idle/error, cancel before and after the prompt is
//! sent, retire background sessions, and finish without a subscriber.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender};

use warp_agent_core::harness::test_support::{FakeCreateGate, FakeHarness, FakeSendGate};
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessError,
    HarnessEvent, HarnessId, HarnessRegistry, InstanceScope, MessageRole, MessageSnapshot,
    ModelChoice, NewSession, PartPayload, PartSnapshot, Prompt, SessionId, SessionState,
    SessionSummary,
};
use warp_agent_core::runtime::{
    RunEvent, RunId, RunOwnership, RunPromptRequest, RunState, RuntimeEvent, RuntimePaths,
    RuntimeService, ServiceError, SessionEvent, SessionOwnership,
};

const WORKSPACE: &str = "fake-prompt";

static SCRATCH_SERVICE: AtomicU64 = AtomicU64::new(0);

fn scratch_paths() -> RuntimePaths {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-runtime-prompt-scratch-{}-{}",
        std::process::id(),
        SCRATCH_SERVICE.fetch_add(1, Ordering::SeqCst)
    ));
    debug_assert!(root.starts_with(std::env::temp_dir()));
    RuntimePaths::under(root)
}

fn workspace_capabilities() -> HarnessCapabilities {
    let mut capabilities = HarnessCapabilities::OPENCODE_V1;
    capabilities.background_sessions = true;
    capabilities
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
            label: "Fake prompt workspace",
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

fn workspace_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "warp-agent-runtime-prompt-{}-{tag}",
        std::process::id()
    ))
}

fn summary(id: &str, title: &str, directory: Option<&Path>) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: title.into(),
        parent: None,
        directory: directory.map(Path::to_path_buf),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
    }
}

fn message(id: &str, session: &str, role: MessageRole) -> MessageSnapshot {
    MessageSnapshot {
        id: id.into(),
        session: SessionId::new(session),
        role,
        created_ms: 1,
        completed_ms: Some(2),
        provider: None,
        model: None,
        variant: None,
        error: None,
        tokens: None,
        cost_micros: None,
    }
}

fn text_part(id: &str, session: &str, message_id: &str, text: &str) -> PartSnapshot {
    PartSnapshot {
        id: id.into(),
        session: SessionId::new(session),
        message_id: message_id.into(),
        payload: PartPayload::Text(text.into()),
    }
}

/// A complete fake turn: a busy status, an echoed user message/part that must
/// not become the answer, one assistant message with the given text parts (a
/// repeated part id is a live snapshot update), and the final idle.
fn scripted_reply(session: &str, parts: &[(&str, &str)]) -> Vec<HarnessEvent> {
    let session_id = SessionId::new(session);
    let mut events = vec![
        HarnessEvent::SessionStatus {
            session: session_id.clone(),
            state: SessionState::Busy,
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-user", session, MessageRole::User),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("user-part", session, "msg-user", "the user prompt echo"),
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-assistant", session, MessageRole::Assistant),
        },
    ];
    for (part_id, text) in parts {
        events.push(HarnessEvent::PartSnapshot {
            part: text_part(part_id, session, "msg-assistant", text),
        });
    }
    events.push(HarnessEvent::SessionStatus {
        session: session_id,
        state: SessionState::Idle,
    });
    events
}

struct FakeRecords {
    create_calls: Arc<Mutex<Vec<NewSession>>>,
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    interrupts: Arc<Mutex<Vec<SessionId>>>,
    deleted_sessions: Arc<Mutex<Vec<SessionId>>>,
}

impl FakeRecords {
    fn new(fake: &FakeHarness) -> Self {
        Self {
            create_calls: Arc::clone(&fake.create_calls),
            prompt_calls: Arc::clone(&fake.prompt_calls),
            interrupts: Arc::clone(&fake.interrupts),
            deleted_sessions: Arc::clone(&fake.deleted_sessions),
        }
    }

    fn create_calls(&self) -> Vec<NewSession> {
        self.create_calls.lock().expect("create calls").clone()
    }

    fn prompt_calls(&self) -> Vec<(SessionId, Prompt)> {
        self.prompt_calls.lock().expect("prompt calls").clone()
    }

    fn interrupts(&self) -> Vec<SessionId> {
        self.interrupts.lock().expect("interrupts").clone()
    }

    fn deleted_sessions(&self) -> Vec<SessionId> {
        self.deleted_sessions.lock().expect("deletions").clone()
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
    .expect("condition reached within timeout");
}

fn drain_events(events: &Receiver<RuntimeEvent>) -> Vec<RuntimeEvent> {
    let mut drained = Vec::new();
    while let Ok(event) = events.try_recv() {
        drained.push(event);
    }
    drained
}

async fn next_event(events: &Receiver<RuntimeEvent>) -> RuntimeEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("runtime event within timeout")
        .expect("runtime event stream stays open")
}

async fn wait_for(
    events: &Receiver<RuntimeEvent>,
    mut predicate: impl FnMut(&RuntimeEvent) -> bool,
) -> RuntimeEvent {
    loop {
        let event = next_event(events).await;
        if predicate(&event) {
            return event;
        }
    }
}

fn prompt(text: &str, choice: ModelChoice) -> Prompt {
    Prompt {
        text: text.into(),
        choice,
        ..Prompt::default()
    }
}

#[tokio::test]
async fn a_new_session_run_streams_events_collects_final_text_and_records_runtime_ownership() {
    let directory = workspace_dir("new-run");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-1", "Seed", Some(&directory)))
        .scripted(scripted_reply(
            "s-1",
            &[("p-1", "Hello"), ("p-1", "Hello world"), ("p-2", "!")],
        ));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let choice = ModelChoice {
        model: Some("provider/model".into()),
        agent: Some("build".into()),
        variant: Some("high".into()),
    };
    let request = RunPromptRequest::new(
        workspace.clone(),
        Some(directory.clone()),
        prompt("say hi", choice.clone()),
    )
    .with_new_session(NewSession {
        title: Some("Run chat".into()),
        parent: None,
        directory: None,
        choice: ModelChoice::default(),
    });

    let submitted = service
        .submit_prompt(request)
        .await
        .expect("prompt submitted");
    assert!(
        !submitted.id.as_str().is_empty(),
        "run id is opaque and non-empty"
    );
    assert_eq!(submitted.state, RunState::Queued);
    assert_eq!(submitted.owner, RunOwnership::Runtime);
    assert_eq!(submitted.harness, workspace);
    assert_eq!(submitted.directory, Some(directory.clone()));
    assert_eq!(submitted.session, None);
    assert_eq!(submitted.session_ownership, Some(SessionOwnership::Runtime));
    assert_eq!(submitted.prompt.text, "say hi");
    assert_eq!(submitted.prompt.choice, choice);
    assert!(!submitted.background);
    assert_eq!(submitted.result, None);
    assert_eq!(submitted.error, None);
    assert!(submitted.created_ms > 0);
    assert!(submitted.updated_ms >= submitted.created_ms);

    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("the run reaches a terminal state");
    assert_eq!(terminal.id, submitted.id);
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.session, Some(SessionId::new("s-1")));
    assert_eq!(terminal.result.as_deref(), Some("Hello world!"));
    assert_eq!(terminal.error, None);
    assert_eq!(terminal.owner, RunOwnership::Runtime);
    assert_eq!(terminal.session_ownership, Some(SessionOwnership::Runtime));
    assert!(terminal.updated_ms >= terminal.created_ms);

    let session = service
        .get_session(&workspace, &SessionId::new("s-1"))
        .await
        .expect("the runtime-created session is indexed");
    assert_eq!(session.ownership, SessionOwnership::Runtime);
    assert_eq!(session.title, "Run chat");
    assert_eq!(session.directory, Some(directory.clone()));

    let create_calls = records.create_calls();
    assert_eq!(create_calls.len(), 1);
    assert_eq!(create_calls[0].title.as_deref(), Some("Run chat"));
    assert_eq!(create_calls[0].directory, Some(directory.clone()));
    assert_eq!(
        create_calls[0].choice, choice,
        "the new session inherits the prompt's model choice"
    );
    let prompt_calls = records.prompt_calls();
    assert_eq!(prompt_calls.len(), 1);
    assert_eq!(prompt_calls[0].0, SessionId::new("s-1"));
    assert_eq!(prompt_calls[0].1.text, "say hi");
    assert_eq!(prompt_calls[0].1.choice, choice);
    assert!(!prompt_calls[0].1.background);

    assert_eq!(
        service.get_run(&submitted.id).await.expect("run query"),
        terminal
    );
    assert_eq!(
        service.list_runs().await.expect("run list"),
        vec![terminal.clone()]
    );

    let drained = drain_events(&events);
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Run(RunEvent::Submitted(record))
            if record.id == submitted.id && record.state == RunState::Queued
    )));
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Run(RunEvent::Updated(record))
            if record.id == submitted.id && record.state == RunState::Running
    )));
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Session(SessionEvent::Created(record))
            if record.id.as_str() == "s-1" && record.ownership == SessionOwnership::Runtime
    )));
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Harness {
            harness,
            directory: event_directory,
            event: HarnessEvent::PartSnapshot { part },
        } if *harness == workspace
            && event_directory.as_deref() == Some(directory.as_path())
            && part.message_id == "msg-assistant"
    )));
    let idle_index = drained
        .iter()
        .position(|event| {
            matches!(
                event,
                RuntimeEvent::Harness {
                    event: HarnessEvent::SessionStatus {
                        state: SessionState::Idle,
                        ..
                    },
                    ..
                }
            )
        })
        .expect("the turn idle is on the stream");
    let completed_index = drained
        .iter()
        .position(|event| {
            matches!(
                event,
                RuntimeEvent::Run(RunEvent::Updated(record))
                    if record.id == submitted.id && record.state == RunState::Completed
            )
        })
        .expect("the run completion is on the stream");
    assert!(
        idle_index < completed_index,
        "the harness idle precedes the run completion"
    );
    service.shutdown().await.expect("service shuts down");
}

/// A late Busy frame from a cancelled turn must not refuse the next follow-up:
/// the session row is referenced only by a terminal run, so submit_prompt
/// heals it before deciding the session is busy.
#[tokio::test]
async fn a_late_busy_after_the_terminal_run_does_not_refuse_the_next_follow_up() {
    let directory = workspace_dir("late-busy-followup");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let session = SessionId::new("s-late-busy");
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-late-busy", "Late busy chat", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("the seeded session is indexed");

    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            session.clone(),
            prompt("first", ModelChoice::default()),
        ))
        .await
        .expect("first follow-up is accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if service.get_run(&submitted.id).await.expect("run").sent {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first prompt is recorded as sent");

    let _ = service.cancel_run(&submitted.id).await.expect("cancel");
    wait_until(|| records.interrupts().len() == 1).await;
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Idle,
        })
        .expect("cancel idle queued");
    let first = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("the cancelled run settles")
        .expect("run record");
    assert_eq!(first.state, RunState::Cancelled);

    // The old turn's late Busy re-marks the durable session row running.
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        })
        .expect("late busy queued");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if service
                .get_session(&workspace, &session)
                .await
                .expect("session")
                .running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the late Busy reaches the session row");

    let second = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            session.clone(),
            prompt("second", ModelChoice::default()),
        ))
        .await
        .expect("the steered follow-up is accepted despite the stale Busy");
    assert_ne!(second.id, submitted.id);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_follow_up_adopts_an_unmanaged_session_and_keeps_runtime_ownership() {
    let directory = workspace_dir("follow-up");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-1", "Discovered", None))
        .scripted(scripted_reply("s-1", &[("p-1", "First answer")]));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let refreshed = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("the discovered session is indexed");
    assert_eq!(refreshed[0].ownership, SessionOwnership::Unmanaged);

    let first = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-1"),
            prompt("follow up", ModelChoice::default()),
        ))
        .await
        .expect("the follow-up run is accepted");
    assert_eq!(first.session, Some(SessionId::new("s-1")));
    assert_eq!(first.session_ownership, Some(SessionOwnership::Runtime));
    let first_done = service.wait_run(&first.id).await.expect("first follow-up");
    assert_eq!(first_done.state, RunState::Completed);
    assert_eq!(first_done.result.as_deref(), Some("First answer"));
    assert_eq!(
        service
            .get_session(&workspace, &SessionId::new("s-1"))
            .await
            .expect("adopted session")
            .ownership,
        SessionOwnership::Runtime,
        "an explicit runtime prompt promotes the unmanaged session"
    );
    assert_eq!(records.create_calls().len(), 0, "no session was created");
    let drained = drain_events(&events);
    assert!(drained.iter().any(|event| matches!(
        event,
        RuntimeEvent::Session(SessionEvent::Updated(record))
            if record.id.as_str() == "s-1" && record.ownership == SessionOwnership::Runtime
    )));

    let second = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-1"),
            prompt("one more", ModelChoice::default()),
        ))
        .await
        .expect("the second follow-up run is accepted");
    wait_until(|| records.prompt_calls().len() == 2).await;
    for event in scripted_reply("s-1", &[("p-2", "Second answer")]) {
        sender.try_send(event).expect("second turn event is queued");
    }
    let second_done = service
        .wait_run(&second.id)
        .await
        .expect("second follow-up");
    assert_eq!(second_done.state, RunState::Completed);
    assert_eq!(second_done.result.as_deref(), Some("Second answer"));
    let session = service
        .get_session(&workspace, &SessionId::new("s-1"))
        .await
        .expect("follow-up session stays indexed");
    assert_eq!(session.ownership, SessionOwnership::Runtime);
    assert!(records.deleted_sessions().is_empty());
    assert_eq!(records.prompt_calls().len(), 2);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn an_external_session_is_refused_without_prompting_or_deleting() {
    let directory = workspace_dir("external");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-ext", "External chat", Some(&directory)));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let external = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("External chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("harness namespace create");
    assert_eq!(external.ownership, SessionOwnership::External);
    assert_eq!(
        records.create_calls().len(),
        1,
        "the external session went through the harness create path"
    );

    let error = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                SessionId::new("s-ext"),
                prompt("must not send", ModelChoice::default()),
            )
            .with_background(true),
        )
        .await
        .expect_err("an external session cannot be prompted by the runtime");
    assert!(matches!(error, ServiceError::Invalid(_)));
    assert!(
        error.to_string().starts_with("invalid:"),
        "external refusal keeps the invalid prefix: {error}"
    );
    assert!(records.prompt_calls().is_empty(), "no prompt was sent");
    assert!(
        records.deleted_sessions().is_empty(),
        "the external session was not deleted"
    );
    assert!(
        service.list_runs().await.expect("run list").is_empty(),
        "no run was accepted"
    );
    let unchanged = service
        .get_session(&workspace, &SessionId::new("s-ext"))
        .await
        .expect("external session stays indexed");
    assert_eq!(unchanged, external);

    let unknown = service
        .get_run(&RunId::new("missing-run"))
        .await
        .expect_err("an unknown run is typed");
    assert!(matches!(unknown, ServiceError::UnknownRun(_)));
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_background_run_retires_its_created_session_and_preserves_the_result() {
    let directory = workspace_dir("background");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-bg", "Background chat", Some(&directory)))
        .scripted(scripted_reply("s-bg", &[("p-1", "secret answer")]));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("background work", ModelChoice::default()),
            )
            .with_background(true),
        )
        .await
        .expect("background run is accepted");
    assert!(submitted.background);
    assert!(submitted.prompt.background);
    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("background run settles");
    assert_eq!(terminal.state, RunState::Completed);
    assert!(terminal.background);
    assert_eq!(terminal.session, Some(SessionId::new("s-bg")));
    assert_eq!(terminal.result.as_deref(), Some("secret answer"));
    assert_eq!(terminal.error, None);

    assert_eq!(records.prompt_calls().len(), 1, "the prompt was sent once");
    assert!(
        records.prompt_calls()[0].1.background,
        "a background-capable adapter receives the background flag"
    );
    assert_eq!(
        records.deleted_sessions(),
        vec![SessionId::new("s-bg")],
        "the runtime-created background session is retired through the adapter"
    );
    let gone = service
        .get_session(&workspace, &SessionId::new("s-bg"))
        .await
        .expect_err("the retired session leaves the index");
    assert!(matches!(gone, ServiceError::UnknownSession { .. }));
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list")
            .is_empty()
    );
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run kept"),
        terminal,
        "the completed run record and result survive retirement"
    );
    assert_eq!(
        service.list_runs().await.expect("run list"),
        vec![terminal.clone()]
    );

    let drained = drain_events(&events);
    let removed_index = drained
        .iter()
        .position(|event| {
            matches!(
                event,
                RuntimeEvent::Session(SessionEvent::Removed(record))
                    if record.id.as_str() == "s-bg"
            )
        })
        .expect("the session removal is on the stream");
    let completed_index = drained
        .iter()
        .position(|event| {
            matches!(
                event,
                RuntimeEvent::Run(RunEvent::Updated(record))
                    if record.id == submitted.id && record.state == RunState::Completed
            )
        })
        .expect("the completed run is on the stream");
    assert!(
        removed_index < completed_index,
        "the retired session is removed before the run reports completion"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_background_run_does_not_delete_a_preexisting_session() {
    let directory = workspace_dir("background-existing");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-existing", "Existing chat", Some(&directory)))
        .scripted(scripted_reply("s-existing", &[("p-1", "existing answer")]));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("the existing session is indexed");

    let submitted = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                SessionId::new("s-existing"),
                prompt("background follow-up", ModelChoice::default()),
            )
            .with_background(true),
        )
        .await
        .expect("background follow-up is accepted");
    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("background follow-up settles");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("existing answer"));
    assert_eq!(terminal.session, Some(SessionId::new("s-existing")));
    assert!(
        records.deleted_sessions().is_empty(),
        "a pre-existing session is never deleted by a background run"
    );
    let session = service
        .get_session(&workspace, &SessionId::new("s-existing"))
        .await
        .expect("the pre-existing session stays indexed");
    assert_eq!(session.ownership, SessionOwnership::Runtime);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_turn_has_no_final_result() {
    let directory = workspace_dir("failed-turn");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let script = vec![
        HarnessEvent::SessionStatus {
            session: SessionId::new("s-fail"),
            state: SessionState::Busy,
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-assistant", "s-fail", MessageRole::Assistant),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("p-1", "s-fail", "msg-assistant", "partial text"),
        },
        HarnessEvent::Error {
            session: Some(SessionId::new("s-fail")),
            message: "model exploded".into(),
            retryable: false,
        },
    ];
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-fail", "Failing chat", Some(&directory)))
        .scripted(script);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("fail please", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("the failed run settles");
    assert_eq!(terminal.state, RunState::Failed);
    assert_eq!(
        terminal.result, None,
        "a failed turn never exposes a final result"
    );
    assert_eq!(terminal.error.as_deref(), Some("model exploded"));
    assert_eq!(terminal.session, Some(SessionId::new("s-fail")));
    assert_eq!(records.prompt_calls().len(), 1);
    assert!(
        records.deleted_sessions().is_empty(),
        "a non-background failed run keeps its session"
    );
    assert!(
        service
            .get_session(&workspace, &SessionId::new("s-fail"))
            .await
            .is_ok()
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_send_failure_settles_the_run_failed() {
    let directory = workspace_dir("send-failure");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-send", "Send failure", Some(&directory)))
        .failing_send(HarnessError::Unavailable("prompt refused".into()));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("refused prompt", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("the send failure settles");
    assert_eq!(terminal.state, RunState::Failed);
    assert_eq!(terminal.result, None);
    let error = terminal.error.expect("the failure is reported");
    assert!(
        error.starts_with("unavailable:"),
        "the prefixed send failure is preserved: {error}"
    );
    assert!(error.contains("prompt refused"));
    assert_eq!(records.prompt_calls().len(), 1);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn cancel_before_session_creation_latches_and_never_sends_the_prompt() {
    let directory = workspace_dir("cancel-before-create");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel", "Cancelled chat", Some(&directory)))
        .scripted(scripted_reply("s-cancel", &[("p-1", "never sent")]))
        .with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        });
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let release_guard = ReleaseOnDrop(Some(release_tx));

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("do not send", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("the session creation reaches the gate")
        .expect("the gate sends");

    let latched = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches while session creation is in flight");
    assert_eq!(
        latched.state,
        RunState::Cancelled,
        "an unsent run settles cancelled immediately instead of waiting on a slow session creation"
    );
    assert!(records.prompt_calls().is_empty());

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    let terminal = service
        .wait_run(&submitted.id)
        .await
        .expect("the latched cancel settles the run");
    assert_eq!(terminal.state, RunState::Cancelled);
    assert_eq!(terminal.result, None);
    assert_eq!(terminal.error, None);
    assert_eq!(
        terminal.session, None,
        "the cancelled prompt never binds a chat session"
    );
    // The in-flight session creation finishes after the run already settled
    // cancelled and retires the just-created chat on its own worker.
    wait_until(|| records.deleted_sessions().len() == 1).await;
    assert!(
        records.prompt_calls().is_empty(),
        "no prompt is sent after a latched cancel"
    );
    assert!(
        records.interrupts().is_empty(),
        "no interrupt is sent when no turn started"
    );
    assert_eq!(
        records.deleted_sessions(),
        vec![SessionId::new("s-cancel")],
        "the runtime-created session of a cancelled prompt is retired"
    );
    assert_eq!(records.create_calls().len(), 1);
    assert!(matches!(
        service
            .get_session(&workspace, &SessionId::new("s-cancel"))
            .await,
        Err(ServiceError::UnknownSession { .. })
    ));

    let repeated = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancelling a terminal run is a no-op");
    assert_eq!(repeated, terminal);
    assert_eq!(
        records.deleted_sessions().len(),
        1,
        "the repeated cancel does not delete twice"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn cancel_after_send_interrupts_the_session_and_settles_cancelled() {
    let directory = workspace_dir("cancel-after-send");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel-send", "Running chat", Some(&directory)))
        .scripted(vec![HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel-send"),
            state: SessionState::Busy,
        }]);
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("start a turn", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;

    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel after send latches on the running turn");
    assert!(
        !latch.state.is_terminal(),
        "the run waits for the turn to actually stop: {:?}",
        latch.state
    );
    wait_until(|| records.interrupts().len() == 1).await;
    assert_eq!(records.prompt_calls().len(), 1);
    assert_eq!(
        records.interrupts(),
        vec![SessionId::new("s-cancel-send")],
        "the running session is interrupted"
    );
    let still_active = service.get_run(&submitted.id).await.expect("active run");
    assert!(
        !still_active.state.is_terminal(),
        "no idle has arrived, so the cancelled run is still observing the turn"
    );
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel-send"),
            state: SessionState::Idle,
        })
        .expect("the turn idle is queued");
    let cancelled = service
        .wait_run(&submitted.id)
        .await
        .expect("the idle settles the cancelled run");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.result, None);
    assert_eq!(cancelled.error, None);
    assert_eq!(cancelled.session, Some(SessionId::new("s-cancel-send")));
    assert!(
        records.deleted_sessions().is_empty(),
        "a non-background cancelled session stays indexed"
    );
    let session = service
        .get_session(&workspace, &SessionId::new("s-cancel-send"))
        .await
        .expect("the visible session stays indexed");
    assert_eq!(session.ownership, SessionOwnership::Runtime);

    let repeated = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel is idempotent");
    assert_eq!(repeated, cancelled);
    assert_eq!(
        records.interrupts().len(),
        1,
        "a repeated cancel does not interrupt twice"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_run_finishes_without_any_subscriber() {
    let directory = workspace_dir("no-subscriber");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-nosub", "Unobserved chat", Some(&directory)))
        .scripted(scripted_reply("s-nosub", &[("p-1", "Unobserved answer")]));
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let text = service
        .run_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("nobody is watching", ModelChoice::default()),
        ))
        .await
        .expect("the convenience API returns the final text");
    assert_eq!(text, "Unobserved answer");
    let runs = service.list_runs().await.expect("run list");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, RunState::Completed);
    assert_eq!(runs[0].result.as_deref(), Some("Unobserved answer"));
    assert_eq!(
        service
            .get_session(&workspace, &SessionId::new("s-nosub"))
            .await
            .expect("session stays indexed")
            .ownership,
        SessionOwnership::Runtime
    );
    let late_subscriber = service.subscribe();
    drop(late_subscriber);
    let _late = service.subscribe();
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn the_convenience_api_surfaces_a_failed_run_as_a_terminal_error() {
    let directory = workspace_dir("convenience-failure");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-conv", "Failing chat", Some(&directory)))
        .failing_send(HarnessError::Unavailable("convenience refused".into()));
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let error = service
        .run_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("fail", ModelChoice::default()),
        ))
        .await
        .expect_err("a failed run is an error for the final-text API");
    assert!(matches!(
        error,
        ServiceError::RunTerminated {
            state: RunState::Failed,
            ..
        }
    ));
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the terminal error keeps the unavailable prefix: {error}"
    );
    let runs = service.list_runs().await.expect("run list");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, RunState::Failed);
    assert_eq!(runs[0].result, None);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn shutdown_mid_run_preserves_the_run_and_never_sends_the_prompt() {
    let directory = workspace_dir("shutdown-mid-run");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-shutdown", "Shutdown chat", Some(&directory)))
        .scripted(scripted_reply("s-shutdown", &[("p-1", "never sent")]))
        .with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        });
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let release_guard = ReleaseOnDrop(Some(release_tx));

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("do not send", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("session creation reaches the gate")
        .expect("the gate sends");
    let waiter = {
        let service = service.clone();
        let id = submitted.id.clone();
        tokio::spawn(async move { service.wait_run(&id).await })
    };

    let shutdown_service = service.clone();
    let shutdown_task = tokio::spawn(async move { shutdown_service.shutdown().await });
    wait_until(|| service.is_shutdown()).await;
    let woken = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("clean stop wakes run waiters while creation is blocked")
        .expect("waiter joins")
        .expect("nonterminal record");
    assert_eq!(woken.state, RunState::Running);
    assert!(!woken.is_terminal());
    let preserved = service.get_run(&submitted.id).await.expect("run record");
    assert_eq!(
        preserved.state,
        RunState::Running,
        "clean shutdown leaves the active run recoverable"
    );
    assert_eq!(preserved.result, None);
    assert!(preserved.error.is_none());
    assert!(
        records.prompt_calls().is_empty(),
        "no prompt is sent while session creation is blocked"
    );

    // The adapter's create call still holds its lock; releasing the gate lets
    // shutdown stop the harness without waiting on a wedged adapter forever.
    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    tokio::time::timeout(Duration::from_secs(2), shutdown_task)
        .await
        .expect("shutdown completes once the in-flight adapter call returns")
        .expect("the shutdown task joins")
        .expect("shutdown succeeds");
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running,
        "releasing the blocked creation after shutdown never settles the run"
    );
    assert!(
        records.prompt_calls().is_empty(),
        "releasing the blocked creation after shutdown never sends the prompt"
    );
}

#[tokio::test]
async fn stop_harness_mid_run_wakes_the_waiter_and_never_sends_the_prompt() {
    let directory = workspace_dir("stop-mid-run");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-stop", "Stopped chat", Some(&directory)))
        .scripted(scripted_reply("s-stop", &[("p-1", "never sent")]))
        .with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        });
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let release_guard = ReleaseOnDrop(Some(release_tx));

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("do not send", ModelChoice::default()),
        ))
        .await
        .expect("run is accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("session creation reaches the gate")
        .expect("the gate sends");

    let stop_service = service.clone();
    let stop_workspace = workspace.clone();
    let stop_directory = directory.clone();
    let stop_task = tokio::spawn(async move {
        stop_service
            .stop_harness(&stop_workspace, Some(&stop_directory))
            .await
    });
    let interrupted = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("stopping the harness wakes the waiter while session creation is blocked")
        .expect("run record");
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.result, None);
    let message = interrupted.error.expect("the interruption is named");
    assert!(message.contains("stopped"), "{message}");
    assert!(
        records.prompt_calls().is_empty(),
        "no prompt is sent while session creation is blocked"
    );

    let _ = release_guard
        .0
        .as_ref()
        .expect("release channel")
        .try_send(());
    stop_task
        .await
        .expect("the stop task joins")
        .expect("the stop succeeds");
    assert!(
        records.prompt_calls().is_empty(),
        "releasing the blocked creation after stop never sends the prompt"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn shutdown_preserves_a_running_turn_without_hanging() {
    let directory = workspace_dir("shutdown-running-turn");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-running", "Running chat", Some(&directory)))
        .scripted(vec![HarnessEvent::SessionStatus {
            session: SessionId::new("s-running"),
            state: SessionState::Busy,
        }]);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("never idles", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;

    let waiter = {
        let service = service.clone();
        let id = submitted.id.clone();
        tokio::spawn(async move { service.wait_run(&id).await })
    };
    tokio::time::timeout(Duration::from_secs(2), service.shutdown())
        .await
        .expect("clean shutdown completes while the turn is running")
        .expect("shutdown succeeds");
    let woken = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("clean stop wakes run waiters")
        .expect("waiter joins")
        .expect("nonterminal record");
    assert_eq!(woken.state, RunState::Running);
    assert!(!woken.is_terminal());
    let preserved = service.get_run(&submitted.id).await.expect("run");
    assert_eq!(
        preserved.state,
        RunState::Running,
        "clean shutdown leaves the running turn recoverable, not interrupted"
    );
    assert_eq!(preserved.result, None);
    assert!(preserved.error.is_none());
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "no prompt is sent after shutdown"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running harnesses")
            .is_empty(),
        "clean shutdown stops the harness"
    );
}

#[tokio::test]
async fn clean_shutdown_wakes_wait_run_with_the_nonterminal_record() {
    let directory = workspace_dir("shutdown-waiter");
    let (registry, workspace) = workspace_registry();
    let paths = scratch_paths();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-waiter", "Waiter chat", Some(&directory)))
        .scripted(vec![HarnessEvent::SessionStatus {
            session: SessionId::new("s-waiter"),
            state: SessionState::Busy,
        }]);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory),
            prompt("still running", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    wait_until(|| {
        std::fs::read_to_string(paths.runs_dir.join(format!("{}.json", submitted.id)))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("state")
                    .and_then(|state| state.as_str().map(str::to_string))
            })
            .as_deref()
            == Some("running")
    })
    .await;

    let waiter = {
        let service = service.clone();
        let id = submitted.id.clone();
        tokio::spawn(async move { service.wait_run(&id).await })
    };
    service.shutdown().await.expect("clean shutdown");
    let preserved = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("clean stop wakes wait_run")
        .expect("waiter joins")
        .expect("nonterminal record");
    assert_eq!(preserved.state, RunState::Running);
    assert!(!preserved.is_terminal());
    assert_eq!(
        service.get_run(&submitted.id).await.expect("run").state,
        RunState::Running
    );
    let durable = std::fs::read_to_string(paths.runs_dir.join(format!("{}.json", submitted.id)))
        .expect("run file");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&durable).expect("json")["state"],
        "running",
        "waking the waiter never writes a terminal state"
    );
}

#[tokio::test]
async fn clean_shutdown_wakes_run_prompt_with_a_typed_shutdown_result() {
    let directory = workspace_dir("shutdown-run-prompt");
    let (registry, workspace) = workspace_registry();
    let paths = scratch_paths();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run-prompt", "Run prompt chat", Some(&directory)))
        .scripted(vec![HarnessEvent::SessionStatus {
            session: SessionId::new("s-run-prompt"),
            state: SessionState::Busy,
        }]);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let prompt_task = {
        let service = service.clone();
        let workspace = workspace.clone();
        let directory = directory.clone();
        tokio::spawn(async move {
            service
                .run_prompt(RunPromptRequest::new(
                    workspace,
                    Some(directory),
                    prompt("still running", ModelChoice::default()),
                ))
                .await
        })
    };
    wait_until(|| records.prompt_calls().len() == 1).await;
    let run_id = wait_for_run_id(&service).await;
    service.shutdown().await.expect("clean shutdown");
    let result = tokio::time::timeout(Duration::from_secs(2), prompt_task)
        .await
        .expect("clean stop wakes run_prompt")
        .expect("run_prompt task joins");
    assert!(
        matches!(result, Err(ServiceError::Shutdown)),
        "run_prompt reports shutdown, not a terminal run: {result:?}"
    );
    let preserved = service.get_run(&run_id).await.expect("run");
    assert_eq!(preserved.state, RunState::Running);
    assert!(!preserved.is_terminal());
    let durable =
        std::fs::read_to_string(paths.runs_dir.join(format!("{run_id}.json"))).expect("run file");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&durable).expect("json")["state"],
        "running"
    );
}

#[tokio::test]
async fn shutdown_during_an_in_flight_prompt_send_preserves_the_run_and_wakes_waiters() {
    let directory = workspace_dir("shutdown-in-flight-send");
    let (registry, workspace) = workspace_registry();
    let paths = scratch_paths();
    let service = RuntimeService::with_paths(registry, paths.clone());
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-in-flight", "In-flight chat", Some(&directory)))
        .with_send_gate(FakeSendGate {
            entered: entered_tx,
            release: release_rx,
        });
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory),
            prompt("committed send", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("send reaches the gate")
        .expect("gate sends");
    let waiter = {
        let service = service.clone();
        let id = submitted.id.clone();
        tokio::spawn(async move { service.wait_run(&id).await })
    };
    let shutdown = {
        let service = service.clone();
        tokio::spawn(async move { service.shutdown().await })
    };
    wait_until(|| service.is_shutdown()).await;
    let preserved = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("clean stop wakes wait_run while the send is in flight")
        .expect("waiter joins")
        .expect("record");
    assert_eq!(preserved.state, RunState::Running);
    assert!(!preserved.is_terminal());
    let _ = release_tx.try_send(());
    tokio::time::timeout(Duration::from_secs(2), shutdown)
        .await
        .expect("shutdown completes after the in-flight send returns")
        .expect("shutdown task joins")
        .expect("shutdown succeeds");
    assert_eq!(records.prompt_calls().len(), 1);
    let after = service.get_run(&submitted.id).await.expect("run");
    assert_eq!(after.state, RunState::Running);
    assert!(!after.is_terminal());
    let durable = std::fs::read_to_string(paths.runs_dir.join(format!("{}.json", submitted.id)))
        .expect("run file");
    let durable = serde_json::from_str::<serde_json::Value>(&durable).expect("json");
    assert_eq!(durable["state"], "running");
    let mut terminal_events = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Run(RunEvent::Updated(record)) = event
            && record.id == submitted.id
            && record.is_terminal()
        {
            terminal_events.push(record);
        }
    }
    assert!(
        terminal_events.is_empty(),
        "shutdown never publishes a terminal run for an in-flight send: {terminal_events:?}"
    );
}

async fn wait_for_run_id(service: &RuntimeService) -> RunId {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(run) = service.list_runs().await.expect("runs").into_iter().next() {
                return run.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("run id within timeout")
}

#[tokio::test]
async fn stop_harness_settles_a_running_turn_without_hanging() {
    let directory = workspace_dir("stop-running-turn");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-stop-running", "Running chat", Some(&directory)))
        .scripted(vec![HarnessEvent::SessionStatus {
            session: SessionId::new("s-stop-running"),
            state: SessionState::Busy,
        }]);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("never idles", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;

    let stop_service = service.clone();
    let stop_workspace = workspace.clone();
    let stop_directory = directory.clone();
    let stop_task = tokio::spawn(async move {
        stop_service
            .stop_harness(&stop_workspace, Some(&stop_directory))
            .await
    });
    let interrupted = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("stopping the harness wakes the running-turn waiter")
        .expect("run record");
    assert_eq!(interrupted.state, RunState::Interrupted);
    assert_eq!(interrupted.result, None);
    stop_task
        .await
        .expect("the stop task joins")
        .expect("the stop succeeds");
    assert_eq!(
        records.prompt_calls().len(),
        1,
        "no prompt is sent after stop"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn harness_death_settles_active_runs() {
    let cases = [
        ("exited", HarnessEvent::Exited, "exited"),
        (
            "disconnected",
            HarnessEvent::Disconnected {
                reason: Some("stream closed".into()),
            },
            "stream closed",
        ),
    ];
    for (tag, event, expected) in cases {
        let directory = workspace_dir(&format!("death-{tag}"));
        let (registry, workspace) = workspace_registry();
        let service = RuntimeService::with_paths(registry, scratch_paths());
        let session = format!("s-{tag}");
        let fake = FakeHarness::new(WORKSPACE)
            .scoped(directory.clone())
            .seed_session(summary(&session, "Death chat", Some(&directory)));
        let sender = fake.event_sender();
        let records = FakeRecords::new(&fake);
        service
            .register_instance(Box::new(fake))
            .expect("workspace fake registers");
        let submitted = service
            .submit_prompt(RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("live", ModelChoice::default()),
            ))
            .await
            .expect("run accepted");
        wait_until(|| records.prompt_calls().len() == 1).await;
        sender.try_send(event).expect("death event is queued");
        let terminal =
            tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
                .await
                .unwrap_or_else(|_| panic!("{tag} settles the active run"))
                .expect("run record");
        assert_eq!(terminal.state, RunState::Failed, "{tag}");
        assert_eq!(terminal.result, None, "{tag}");
        let error = terminal.error.expect("death error is recorded");
        assert!(error.contains(expected), "{tag}: {error}");
        service.shutdown().await.expect("shutdown");
    }
}

/// An error that names no session (a broken SKILL.md) is a warning: the turns
/// around it go on and end by their own events.
#[tokio::test]
async fn an_error_without_a_session_leaves_runs_alone() {
    let directory = workspace_dir("sessionless-error");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-warned", "Warned chat", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace,
            Some(directory.clone()),
            prompt("live", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    sender
        .try_send(HarnessEvent::Error {
            session: None,
            message: "bad SKILL.md".into(),
            retryable: false,
        })
        .expect("error is queued");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await.expect("event"),
            RuntimeEvent::Harness {
                event: HarnessEvent::Error { session: None, .. },
                ..
            }
        ) {}
    })
    .await
    .expect("the warning is published");
    let run = service.get_run(&submitted.id).await.expect("run");
    assert!(!run.is_terminal(), "{run:?}");
    service.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_busy_session_refuses_a_follow_up() {
    let directory = workspace_dir("busy-follow-up");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let mut busy = summary("s-busy", "Busy chat", Some(&directory));
    busy.running = true;
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(busy);
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let indexed = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("busy session indexed");
    assert!(indexed[0].running);

    let error = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-busy"),
            prompt("second", ModelChoice::default()),
        ))
        .await
        .expect_err("a busy session refuses a follow-up");
    assert!(matches!(error, ServiceError::SessionBusy { .. }));
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the busy refusal is typed with a prefix: {error}"
    );
    assert!(records.prompt_calls().is_empty());
    assert!(
        service.list_runs().await.expect("run list").is_empty(),
        "no run is accepted"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn events_from_an_old_turn_cannot_settle_a_new_follow_up() {
    let directory = workspace_dir("old-events");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-old", "Old turn", Some(&directory)))
        .scripted(scripted_reply("s-old", &[("p-1", "First answer")]));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    let first = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-old"),
            prompt("first", ModelChoice::default()),
        ))
        .await
        .expect("first follow-up accepted");
    let first_done = service.wait_run(&first.id).await.expect("first follow-up");
    assert_eq!(first_done.result.as_deref(), Some("First answer"));

    let events = service.subscribe();
    let second = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-old"),
            prompt("second", ModelChoice::default()),
        ))
        .await
        .expect("second follow-up accepted");
    wait_until(|| records.prompt_calls().len() == 2).await;
    sender
        .try_send(HarnessEvent::MessageSnapshot {
            message: message("msg-old", "s-old", MessageRole::Assistant),
        })
        .expect("stale message queued");
    sender
        .try_send(HarnessEvent::PartSnapshot {
            part: text_part("old-part", "s-old", "msg-old", "stale old answer"),
        })
        .expect("stale part queued");
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-old"),
            state: SessionState::Idle,
        })
        .expect("stale idle queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PartSnapshot { part },
                ..
            } if part.id == "old-part"
        )
    })
    .await;
    let still_running = service.get_run(&second.id).await.expect("second run");
    assert!(
        !still_running.state.is_terminal(),
        "stale old-turn events cannot settle the new follow-up: {:?}",
        still_running
    );
    assert_eq!(still_running.result, None);

    for event in scripted_reply("s-old", &[("p-new", "Second answer")]) {
        sender.try_send(event).expect("new turn event queued");
    }
    let second_done = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&second.id))
        .await
        .expect("the new turn completes")
        .expect("run record");
    assert_eq!(second_done.state, RunState::Completed);
    assert_eq!(second_done.result.as_deref(), Some("Second answer"));
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn delayed_busy_cancel_keeps_observing_until_idle() {
    let directory = workspace_dir("delayed-busy-cancel");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-delayed", "Delayed busy", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("race the interrupt", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches");
    assert!(
        !latch.state.is_terminal(),
        "cancel does not settle before the turn stops: {:?}",
        latch.state
    );
    wait_until(|| !records.interrupts().is_empty()).await;
    assert!(
        !service
            .get_run(&submitted.id)
            .await
            .expect("run")
            .state
            .is_terminal(),
        "the run keeps observing after the interrupt"
    );
    let interrupt_count = records.interrupts().len();
    let repeated = service
        .cancel_run(&submitted.id)
        .await
        .expect("repeated cancel while pending");
    assert!(!repeated.state.is_terminal());
    assert_eq!(
        records.interrupts().len(),
        interrupt_count,
        "a repeated cancel while pending does not interrupt again"
    );

    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-delayed"),
            state: SessionState::Busy,
        })
        .expect("delayed busy queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::SessionStatus {
                    state: SessionState::Busy,
                    ..
                },
                ..
            }
        )
    })
    .await;
    // One cancel intent runs at most one interrupt worker: a repeated cancel or
    // a late Busy/Retry frame while that worker is still observing must not
    // spawn parallel interrupt workers racing the first one's settle loop.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        records.interrupts().len(),
        interrupt_count,
        "a late busy while the first cancel worker is pending does not duplicate interrupts"
    );
    let after_busy = service.get_run(&submitted.id).await.expect("run");
    assert!(
        !after_busy.state.is_terminal(),
        "the run keeps observing after the coalesced busy interrupt without settling early: {:?}",
        after_busy
    );
    sender
        .try_send(HarnessEvent::MessageSnapshot {
            message: message("msg-delayed", "s-delayed", MessageRole::Assistant),
        })
        .expect("late message queued");
    sender
        .try_send(HarnessEvent::PartSnapshot {
            part: text_part("p-delayed", "s-delayed", "msg-delayed", "late text"),
        })
        .expect("late part queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::PartSnapshot { part },
                ..
            } if part.id == "p-delayed"
        )
    })
    .await;
    let still_observing = service.get_run(&submitted.id).await.expect("run");
    assert!(!still_observing.state.is_terminal());
    assert_eq!(still_observing.result, None);

    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-delayed"),
            state: SessionState::Idle,
        })
        .expect("idle queued");
    let cancelled = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("idle settles the cancelled run")
        .expect("run record");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.result, None);
    assert_eq!(cancelled.error, None);
    assert_eq!(
        service
            .get_session(&workspace, &SessionId::new("s-delayed"))
            .await
            .expect("visible session stays indexed")
            .ownership,
        SessionOwnership::Runtime
    );
    assert_eq!(records.interrupts().len(), interrupt_count);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_interrupt_is_recorded_and_waits_for_idle() {
    let directory = workspace_dir("failed-interrupt");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-int", "Interrupt failure", Some(&directory)))
        .failing_interrupt(HarnessError::Unavailable("interrupt refused".into()));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("interrupt me", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches");
    assert!(!latch.state.is_terminal());
    wait_until(|| !records.interrupts().is_empty()).await;
    // The fake logs the call before it returns; the service notes the failure
    // only after, and nothing outside shows when.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let active = service.get_run(&submitted.id).await.expect("run");
    assert!(
        !active.state.is_terminal(),
        "a failed interrupt must not settle a still-active turn: {:?}",
        active
    );

    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-int"),
            state: SessionState::Idle,
        })
        .expect("idle queued");
    let cancelled = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("idle settles the cancelled run")
        .expect("run record");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.result, None);
    let error = cancelled.error.expect("the interrupt failure is recorded");
    assert!(
        error.starts_with("unavailable:"),
        "the interrupt failure keeps its prefix: {error}"
    );
    assert!(error.contains("interrupt refused"), "{error}");
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn late_events_after_background_retirement_do_not_resurrect_the_session() {
    let directory = workspace_dir("late-retired");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-late", "Late chat", Some(&directory)))
        .scripted(scripted_reply("s-late", &[("p-1", "hidden answer")]));
    let sender = fake.event_sender();
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("background", ModelChoice::default()),
            )
            .with_background(true),
        )
        .await
        .expect("background run accepted");
    let terminal = service.wait_run(&submitted.id).await.expect("run settles");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("hidden answer"));
    assert!(matches!(
        service
            .get_session(&workspace, &SessionId::new("s-late"))
            .await,
        Err(ServiceError::UnknownSession { .. })
    ));

    sender
        .try_send(HarnessEvent::SessionCreated {
            session: SessionId::new("s-late"),
            title: Some("Resurrected".into()),
            parent: None,
            agent: None,
        })
        .expect("late create queued");
    sender
        .try_send(HarnessEvent::SessionChanged {
            session: SessionId::new("s-late"),
            title: Some("Resurrected later".into()),
            parent: None,
            agent: None,
        })
        .expect("late change queued");
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-late"),
            state: SessionState::Idle,
        })
        .expect("late status queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::SessionChanged { title: Some(title), .. },
                ..
            } if title == "Resurrected later"
        )
    })
    .await;
    assert!(
        matches!(
            service
                .get_session(&workspace, &SessionId::new("s-late"))
                .await,
            Err(ServiceError::UnknownSession { .. })
        ),
        "late events must not resurrect a retired background session"
    );
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list")
            .is_empty()
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_background_delete_keeps_the_session_hidden_and_surfaces_the_error() {
    let directory = workspace_dir("failed-delete");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-fail-del", "Failed delete", Some(&directory)))
        .scripted(scripted_reply("s-fail-del", &[("p-1", "kept result")]))
        .failing_delete(HarnessError::Unavailable("delete refused".into()));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt("background", ModelChoice::default()),
            )
            .with_background(true),
        )
        .await
        .expect("background run accepted");
    let terminal = service.wait_run(&submitted.id).await.expect("run settles");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(
        terminal.result.as_deref(),
        Some("kept result"),
        "the completed result survives a failed retirement"
    );
    let error = terminal.error.expect("the failed retirement is surfaced");
    assert!(
        error.starts_with("unavailable:"),
        "the retirement failure keeps its prefix: {error}"
    );
    assert!(error.contains("delete refused"), "{error}");
    assert_eq!(
        records.deleted_sessions(),
        vec![SessionId::new("s-fail-del")]
    );
    assert!(matches!(
        service
            .get_session(&workspace, &SessionId::new("s-fail-del"))
            .await,
        Err(ServiceError::UnknownSession { .. })
    ));
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list")
            .is_empty()
    );

    let refreshed = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("refresh after failed retirement");
    assert!(
        refreshed.is_empty(),
        "refresh must not resurrect a tombstoned background session: {refreshed:?}"
    );
    sender
        .try_send(HarnessEvent::SessionCreated {
            session: SessionId::new("s-fail-del"),
            title: Some("Late create".into()),
            parent: None,
            agent: None,
        })
        .expect("late create queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                event: HarnessEvent::SessionCreated { title: Some(title), .. },
                ..
            } if title == "Late create"
        )
    })
    .await;
    assert!(matches!(
        service
            .get_session(&workspace, &SessionId::new("s-fail-del"))
            .await,
        Err(ServiceError::UnknownSession { .. })
    ));
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list")
            .is_empty()
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_created_session_colliding_with_an_external_id_is_refused() {
    let directory = workspace_dir("external-collision");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-collide", "External chat", Some(&directory)));
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let external = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("External chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("external session created");
    assert_eq!(external.ownership, SessionOwnership::External);

    let submitted = service
        .submit_prompt(
            RunPromptRequest::new(
                workspace.clone(),
                Some(directory.clone()),
                prompt(
                    "must not touch the external session",
                    ModelChoice::default(),
                ),
            )
            .with_background(true),
        )
        .await
        .expect("run accepted");
    let terminal = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("collision run settles")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Failed);
    assert_eq!(terminal.result, None);
    let error = terminal.error.expect("collision error recorded");
    assert!(
        error.starts_with("invalid:"),
        "the collision is refused with the invalid prefix: {error}"
    );
    assert!(error.contains("external"), "{error}");
    assert!(
        records.prompt_calls().is_empty(),
        "an external id collision is never prompted"
    );
    assert!(
        records.deleted_sessions().is_empty(),
        "an external id collision is never deleted"
    );
    let unchanged = service
        .get_session(&workspace, &SessionId::new("s-collide"))
        .await
        .expect("external session stays indexed");
    assert_eq!(unchanged, external);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_run_uses_only_the_last_assistant_message_as_final_text() {
    let directory = workspace_dir("last-assistant-message");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let session = SessionId::new("s-multi");
    let script = vec![
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-user", "s-multi", MessageRole::User),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("user-part", "s-multi", "msg-user", "prompt echo"),
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-narration", "s-multi", MessageRole::Assistant),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("narration-part", "s-multi", "msg-narration", "working..."),
        },
        HarnessEvent::MessageSnapshot {
            message: message("msg-final", "s-multi", MessageRole::Assistant),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("final-1", "s-multi", "msg-final", "final "),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("final-2", "s-multi", "msg-final", "answer"),
        },
        HarnessEvent::SessionStatus {
            session,
            state: SessionState::Idle,
        },
    ];
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-multi", "Multi message", Some(&directory)))
        .scripted(script);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            workspace.clone(),
            Some(directory.clone()),
            prompt("answer", ModelChoice::default()),
        ))
        .await
        .expect("run accepted");
    let terminal = service.wait_run(&submitted.id).await.expect("run settles");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(
        terminal.result.as_deref(),
        Some("final answer"),
        "intermediate assistant messages are not prepended"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_follow_up_error_without_busy_fails_the_run() {
    let directory = workspace_dir("follow-up-async-error");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-async", "Async failure", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-async"),
            prompt("async prompt", ModelChoice::default()),
        ))
        .await
        .expect("follow-up accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    sender
        .try_send(HarnessEvent::Error {
            session: Some(SessionId::new("s-async")),
            message: "async prompt failed".into(),
            retryable: false,
        })
        .expect("async prompt error queued");
    let terminal = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("a session error settles the follow-up without Busy or Idle")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Failed);
    assert_eq!(terminal.result, None);
    assert_eq!(terminal.error.as_deref(), Some("async prompt failed"));
    assert_eq!(
        service
            .get_session(&workspace, &SessionId::new("s-async"))
            .await
            .expect("follow-up session stays indexed")
            .ownership,
        SessionOwnership::Runtime
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn cancel_before_busy_error_settles_cancelled() {
    let directory = workspace_dir("cancel-follow-up-error");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel-error", "Cancel error", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-cancel-error"),
            prompt("cancel async", ModelChoice::default()),
        ))
        .await
        .expect("follow-up accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches before busy");
    assert!(!latch.state.is_terminal());
    wait_until(|| !records.interrupts().is_empty()).await;
    sender
        .try_send(HarnessEvent::Error {
            session: Some(SessionId::new("s-cancel-error")),
            message: "async failed while cancelling".into(),
            retryable: false,
        })
        .expect("cancel error queued");
    let terminal = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("a session error settles a cancelled follow-up without Busy or Idle")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Cancelled);
    assert_eq!(terminal.result, None);
    assert_eq!(
        terminal.error.as_deref(),
        Some("async failed while cancelling")
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn cancel_before_busy_idle_settles_cancelled() {
    let directory = workspace_dir("cancel-follow-up-idle");
    let (registry, workspace) = workspace_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-cancel-idle", "Cancel idle", Some(&directory)));
    let sender = fake.event_sender();
    let records = FakeRecords::new(&fake);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");

    let submitted = service
        .submit_prompt(RunPromptRequest::follow_up(
            workspace.clone(),
            Some(directory.clone()),
            SessionId::new("s-cancel-idle"),
            prompt("cancel async", ModelChoice::default()),
        ))
        .await
        .expect("follow-up accepted");
    wait_until(|| records.prompt_calls().len() == 1).await;
    let latch = service
        .cancel_run(&submitted.id)
        .await
        .expect("cancel latches before busy");
    assert!(!latch.state.is_terminal());
    wait_until(|| !records.interrupts().is_empty()).await;
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: SessionId::new("s-cancel-idle"),
            state: SessionState::Idle,
        })
        .expect("cancel idle queued");
    let terminal = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&submitted.id))
        .await
        .expect("idle settles a cancelled follow-up without Busy")
        .expect("run record");
    assert_eq!(terminal.state, RunState::Cancelled);
    assert_eq!(terminal.result, None);
    assert_eq!(terminal.error, None);
    service.shutdown().await.expect("service shuts down");
}
