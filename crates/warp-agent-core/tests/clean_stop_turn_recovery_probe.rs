//! Clean host-stop probe for an active runtime-owned turn (fake harness only,
//! no GUI, no real opencode process, no `~/.warp` file).
//!
//! A clean stop during an active turn must not settle the run as
//! `interrupted`/`failed`: the durable run stays `running` for the next host's
//! recovery. On restart, the recovering runtime observes that the same
//! session's turn is still active, reattaches without re-sending the prompt,
//! and follows its events to completion.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::Sender;
use serde_json::Value;
use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent,
    HarnessId, HarnessRegistry, InstanceScope, MessageRole, MessageSnapshot, PartPayload,
    PartSnapshot, Prompt, SessionId, SessionState, SessionSummary, TurnObservation,
};
use warp_agent_core::runtime::{
    RunPromptRequest, RunState, RuntimeEvent, RuntimePaths, RuntimeService, SessionEvent,
};

const WORKSPACE: &str = "opencode";
static NEXT: AtomicU64 = AtomicU64::new(0);

fn workspace_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(WORKSPACE);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(WORKSPACE),
            label: "Fake clean-stop workspace",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("workspace descriptor registers");
    (registry, HarnessId::new(WORKSPACE))
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-clean-stop-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Clean stop chat".into(),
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
        ..Prompt::default()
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

async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn run_file(paths: &RuntimePaths, run: &warp_agent_core::runtime::RunId) -> PathBuf {
    paths.runs_dir.join(format!("{}.json", run.as_str()))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("document reads"))
        .expect("valid JSON")
}

fn prompt_calls(fake: &FakeHarness) -> Arc<Mutex<Vec<(SessionId, Prompt)>>> {
    Arc::clone(&fake.prompt_calls)
}

#[tokio::test]
async fn clean_stop_preserves_active_turn_and_restart_recovery_reattaches_without_reprompt() {
    let root = scratch("active-turn");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (first_registry, workspace) = registry();
    let session = SessionId::new("s-run");

    // First host: an active runtime-owned turn that has been sent and accepted.
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory));
    let sender = fake.event_sender();
    let first_prompts = prompt_calls(&fake);
    let service = RuntimeService::with_paths(first_registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("first fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let events = service.subscribe();
    let submitted = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                session.clone(),
                prompt("original prompt before clean stop"),
            )
            .with_idempotency_key("clean-stop-active-turn"),
        )
        .await
        .expect("run accepted");
    wait_until("first prompt sent", || async {
        first_prompts.lock().expect("prompt calls").len() == 1
    })
    .await;
    wait_until("sent fact journaled", || async {
        std::fs::read_to_string(run_file(&paths, &submitted.id))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("sent").and_then(Value::as_bool))
            .unwrap_or(false)
    })
    .await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        },
    );
    wait_until("run accepted by the active turn", || async {
        service
            .get_run(&submitted.id)
            .await
            .map(|record| record.accepted)
            .unwrap_or(false)
    })
    .await;
    let active = service.get_run(&submitted.id).await.expect("active run");
    assert_eq!(active.state, RunState::Running);
    assert!(!active.is_terminal());
    let durable_before = read_json(&run_file(&paths, &submitted.id));
    assert_eq!(durable_before["state"], "running");
    assert_eq!(durable_before["accepted"], true);
    assert_eq!(durable_before["sent"], true);
    assert_eq!(durable_before["session"], "s-run");
    let durable_index = read_json(&paths.runtime_state_file);
    assert!(
        durable_index["runs"].as_array().is_some_and(|runs| runs
            .iter()
            .any(|run| run["run"] == submitted.id.as_str() && run["state"] == "running")),
        "runtime.json indexes the active run as running: {durable_index}"
    );
    assert!(
        durable_index["sessions"]
            .as_array()
            .is_some_and(|sessions| sessions
                .iter()
                .any(|session| session["id"] == "s-run" && session["running"] == true)),
        "runtime.json records the active session row as running"
    );

    // Clean host stop while the turn is active.
    tokio::time::timeout(Duration::from_secs(3), service.shutdown())
        .await
        .expect("clean stop completes while the turn is active")
        .expect("clean stop succeeds");
    let preserved = service.get_run(&submitted.id).await.expect("run survives");
    assert_eq!(
        preserved.state,
        RunState::Running,
        "clean stop must not settle an active runtime-owned turn as interrupted/failed"
    );
    assert!(!preserved.is_terminal());
    assert_eq!(preserved.result, None);
    assert_eq!(preserved.error, None);
    let durable_after_stop = read_json(&run_file(&paths, &submitted.id));
    assert_eq!(
        durable_after_stop["state"], "running",
        "durable run stays nonterminal for the next host's recovery"
    );
    assert_eq!(durable_after_stop["result"], Value::Null);
    assert_eq!(durable_after_stop["error"], Value::Null);
    assert_eq!(
        first_prompts.lock().expect("prompt calls").len(),
        1,
        "clean stop sends no extra prompt"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty(),
        "clean stop stops the adapter"
    );
    let mut terminal_events = 0;
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Run(warp_agent_core::runtime::RunEvent::Updated(record)) = event
            && record.id == submitted.id
            && record.is_terminal()
        {
            terminal_events += 1;
        }
    }
    assert_eq!(
        terminal_events, 0,
        "clean stop publishes no terminal settlement for the preserved run"
    );
    drop(sender);
    drop(service);

    // Next host process over the same durable paths: the active turn is
    // observed, reattached without a re-prompt, and followed to completion.
    let (fresh_registry, _) = registry();
    let fresh = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory))
        .with_turn_observation(TurnObservation::active());
    let fresh_sender = fresh.event_sender();
    let fresh_prompts = prompt_calls(&fresh);
    let restarted = RuntimeService::with_paths(fresh_registry, paths.clone());
    restarted
        .register_instance(Box::new(fresh))
        .expect("fresh fake registers");
    restarted
        .recover()
        .await
        .expect("recovery after clean stop succeeds");

    let attached = restarted
        .get_run(&submitted.id)
        .await
        .expect("run reloaded");
    assert_eq!(attached.state, RunState::Running);
    assert!(
        fresh_prompts.lock().expect("prompt calls").is_empty(),
        "an active recovered turn is never re-prompted"
    );
    assert_eq!(
        restarted
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        1,
        "recovery attached to one live adapter"
    );

    send(
        &fresh_sender,
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        },
    );
    send(
        &fresh_sender,
        HarnessEvent::MessageSnapshot {
            message: message("msg-recovered", "s-run", MessageRole::Assistant),
        },
    );
    send(
        &fresh_sender,
        HarnessEvent::PartSnapshot {
            part: text_part(
                "part-recovered",
                "s-run",
                "msg-recovered",
                "answer after clean stop",
            ),
        },
    );
    send(
        &fresh_sender,
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Idle,
        },
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), restarted.wait_run(&submitted.id))
        .await
        .expect("reattached active turn completes")
        .expect("run waiter joins");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("answer after clean stop"));
    assert!(
        fresh_prompts.lock().expect("prompt calls").is_empty(),
        "completion and recovery send no duplicate prompt"
    );
    let durable_completed = read_json(&run_file(&paths, &submitted.id));
    assert_eq!(durable_completed["state"], "completed");
    assert_eq!(durable_completed["result"], "answer after clean stop");
    restarted
        .shutdown()
        .await
        .expect("fresh host stops cleanly");
    drop(fresh_sender);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn indeterminate_recovery_clears_the_running_session_row_and_allows_a_follow_up() {
    let root = scratch("indeterminate-row");
    let paths = RuntimePaths::under(&root);
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).expect("project dir");
    let (first_registry, workspace) = registry();
    let session = SessionId::new("s-run");

    // First host: an active runtime-owned follow-up whose session row is
    // durably indexed as running=true (the adapter reported Busy).
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory));
    let sender = fake.event_sender();
    let first_prompts = prompt_calls(&fake);
    let service = RuntimeService::with_paths(first_registry, paths.clone());
    service
        .register_instance(Box::new(fake))
        .expect("first fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    let submitted = service
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                session.clone(),
                prompt("original prompt before clean stop"),
            )
            .with_idempotency_key("clean-stop-indeterminate"),
        )
        .await
        .expect("run accepted");
    wait_until("first prompt sent", || async {
        first_prompts.lock().expect("prompt calls").len() == 1
    })
    .await;
    wait_until("sent fact journaled", || async {
        std::fs::read_to_string(run_file(&paths, &submitted.id))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("sent").and_then(Value::as_bool))
            .unwrap_or(false)
    })
    .await;
    send(
        &sender,
        HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        },
    );
    wait_until("run accepted by the active turn", || async {
        service
            .get_run(&submitted.id)
            .await
            .map(|record| record.accepted)
            .unwrap_or(false)
    })
    .await;
    let running_session = service
        .get_session(&workspace, &session)
        .await
        .expect("session indexed while active");
    assert!(
        running_session.running,
        "adapter Busy marked the row running"
    );
    let durable_active = read_json(&paths.runtime_state_file);
    assert!(
        durable_active["sessions"]
            .as_array()
            .is_some_and(|sessions| sessions
                .iter()
                .any(|session| session["id"] == "s-run" && session["running"] == true)),
        "runtime.json durably records the session row as running: {durable_active}"
    );

    tokio::time::timeout(Duration::from_secs(3), service.shutdown())
        .await
        .expect("clean stop completes while the turn is active")
        .expect("clean stop succeeds");
    assert_eq!(
        read_json(&run_file(&paths, &submitted.id))["state"],
        "running",
        "clean stop preserves the active run"
    );
    let durable_after_stop = read_json(&paths.runtime_state_file);
    assert!(
        durable_after_stop["sessions"]
            .as_array()
            .is_some_and(|sessions| sessions
                .iter()
                .any(|session| session["id"] == "s-run" && session["running"] == true)),
        "clean stop also preserves the running session row for recovery: {durable_after_stop}"
    );
    drop(sender);
    drop(service);

    // Next host: the fresh adapter cannot establish the pending-ask state, so
    // recovery conservatively interrupts the run. The indexed/persisted
    // session row must stop claiming Running in the same settlement.
    let (fresh_registry, _) = registry();
    let fresh = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary("s-run", &directory))
        .with_turn_observation(TurnObservation::Indeterminate {
            reason: "pending ask state cannot be established".into(),
        });
    let fresh_sender = fresh.event_sender();
    let fresh_prompts = prompt_calls(&fresh);
    let restarted = RuntimeService::with_paths(fresh_registry, paths.clone());
    restarted
        .register_instance(Box::new(fresh))
        .expect("fresh fake registers");
    let fresh_events = restarted.subscribe();
    restarted
        .recover()
        .await
        .expect("recovery with indeterminate observation succeeds");

    let terminal = restarted
        .get_run(&submitted.id)
        .await
        .expect("run survives recovery");
    assert_eq!(terminal.state, RunState::Interrupted);
    assert_eq!(
        terminal.error.as_deref(),
        Some("pending ask state cannot be established")
    );
    assert!(
        fresh_prompts.lock().expect("prompt calls").is_empty(),
        "an interrupted recovery sends no prompt"
    );
    let recovered_session = restarted
        .get_session(&workspace, &session)
        .await
        .expect("session row still indexed");
    assert!(
        !recovered_session.running,
        "interrupted recovery must clear the indexed session row's running flag"
    );
    let mut saw_idle_update = false;
    while let Ok(event) = fresh_events.try_recv() {
        if let RuntimeEvent::Session(SessionEvent::Updated(record)) = event
            && record.id == session
            && record.harness == workspace
            && !record.running
        {
            saw_idle_update = true;
        }
    }
    assert!(
        saw_idle_update,
        "interrupted recovery publishes SessionEvent::Updated(running=false)"
    );
    let durable_after_recovery = read_json(&paths.runtime_state_file);
    assert!(
        durable_after_recovery["sessions"]
            .as_array()
            .is_some_and(|sessions| sessions
                .iter()
                .any(|session| session["id"] == "s-run" && session["running"] == false)),
        "runtime.json reflects running=false after interrupted recovery: {durable_after_recovery}"
    );
    assert!(
        durable_after_recovery["runs"]
            .as_array()
            .is_some_and(|runs| runs
                .iter()
                .any(|run| run["run"] == submitted.id.as_str() && run["state"] == "interrupted")),
        "runtime.json indexes the run as interrupted"
    );
    assert_eq!(
        read_json(&run_file(&paths, &submitted.id))["state"],
        "interrupted"
    );

    // The cleared row no longer blocks the next runtime-owned follow-up.
    let follow_up = restarted
        .submit_prompt(
            RunPromptRequest::follow_up(
                workspace.clone(),
                Some(directory.clone()),
                session.clone(),
                prompt("follow up after interrupted recovery"),
            )
            .with_idempotency_key("follow-up-after-indeterminate"),
        )
        .await
        .expect("follow-up accepted after interrupted recovery cleared the stale row");
    assert!(!follow_up.is_terminal());
    wait_until("follow-up prompt sent", || async {
        fresh_prompts.lock().expect("prompt calls").len() == 1
    })
    .await;
    restarted
        .shutdown()
        .await
        .expect("fresh host stops cleanly");
    drop(fresh_sender);
    let _ = std::fs::remove_dir_all(&root);
}
