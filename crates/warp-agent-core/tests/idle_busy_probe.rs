//! Idle-stop busy guards (fake harness only): a workspace server with a
//! pending ask, a running session, or a nonterminal runtime-owned run is never
//! stopped; after the work ends the full configured idle window is required
//! again (activity resets the clock).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent,
    HarnessHealth, HarnessId, HarnessRegistry, InstanceScope, PermissionDecision,
    PermissionRequest, Prompt, SessionId, SessionState, SessionSummary,
};
use warp_agent_core::runtime::{
    RunPromptRequest, RunState, RuntimeEvent, RuntimePaths, RuntimeService,
};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCRATCH: AtomicU64 = AtomicU64::new(0);
static SENDER: OnceLock<Mutex<Option<Sender<HarnessEvent>>>> = OnceLock::new();
static PROMPTS: OnceLock<Mutex<Option<Arc<Mutex<Vec<(SessionId, Prompt)>>>>>> = OnceLock::new();

fn sender_slot() -> &'static Mutex<Option<Sender<HarnessEvent>>> {
    SENDER.get_or_init(|| Mutex::new(None))
}

fn prompt_slot() -> &'static Mutex<Option<Arc<Mutex<Vec<(SessionId, Prompt)>>>>> {
    PROMPTS.get_or_init(|| Mutex::new(None))
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Busy guard chat".into(),
        parent: None,
        directory: Some(directory.to_path_buf()),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
    }
}

fn factory(config: HarnessConfig) -> Box<dyn Harness> {
    let directory = config.directory.clone().expect("workspace fake scope");
    let fake = FakeHarness::new("opencode")
        .scoped(directory.clone())
        .seed_session(summary("ses-busy", &directory));
    *sender_slot().lock().expect("sender slot") = Some(fake.event_sender());
    *prompt_slot().lock().expect("prompt slot") = Some(Arc::clone(&fake.prompt_calls));
    Box::new(fake)
}

fn registry() -> HarnessRegistry {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new("opencode"),
            label: "Idle busy probe fake",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(factory),
        })
        .expect("workspace descriptor registers");
    registry
}

fn scratch_paths() -> RuntimePaths {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-idle-busy-probe-{}-{}",
        std::process::id(),
        SCRATCH.fetch_add(1, Ordering::SeqCst)
    ));
    RuntimePaths::under(root)
}

async fn start_service(tag: &str) -> (RuntimeService, HarnessId, PathBuf, Sender<HarnessEvent>) {
    *sender_slot().lock().expect("sender slot") = None;
    *prompt_slot().lock().expect("prompt slot") = None;
    let directory = std::env::temp_dir().join(format!(
        "warp-agent-idle-busy-workspace-{}-{tag}",
        std::process::id()
    ));
    let harness = HarnessId::new("opencode");
    let service = RuntimeService::with_paths(registry(), scratch_paths());
    service
        .start_harness(&harness, Some(&directory))
        .await
        .expect("workspace fake starts");
    let sender = sender_slot()
        .lock()
        .expect("sender slot")
        .clone()
        .expect("factory installed its event sender");
    (service, harness, directory, sender)
}

async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if check().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn opencode_running(service: &RuntimeService, directory: &Path) -> bool {
    service
        .running_harnesses()
        .await
        .expect("running metadata")
        .iter()
        .any(|metadata| {
            metadata.id == HarnessId::new("opencode")
                && metadata.directory.as_deref() == Some(directory)
        })
}

async fn wait_harness_event(events: &Receiver<RuntimeEvent>, expected: &HarnessEvent) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(RuntimeEvent::Harness { event, .. }) if &event == expected => return,
                Ok(_) => continue,
                Err(_) => panic!("runtime event stream closed before {expected:?}"),
            }
        }
    })
    .await
    .expect("adapter event published within timeout");
}

#[tokio::test]
async fn repeated_health_and_other_passive_events_do_not_reset_the_idle_window() {
    let _serial = SERIAL.lock().await;
    let (service, harness, directory, sender) = start_service("passive-health").await;
    let events = service.subscribe();
    // Age the idle clock past the full 10-minute window without waiting. The
    // real opencode v1 adapter emits Health every ~10s; if any passive event
    // below counted as activity, it would refresh this aged clock to "now"
    // and the sweep would wrongly keep the server alive.
    let aged = Instant::now() - Duration::from_secs(11 * 60);
    assert!(service.debug_set_instance_activity_at(&harness, Some(&directory), aged));
    for passive in [
        HarnessEvent::Connected,
        HarnessEvent::Reconnecting { attempt: 1 },
        HarnessEvent::Health(HarnessHealth::ready()),
        HarnessEvent::Health(HarnessHealth::ready()),
        HarnessEvent::Reconnecting { attempt: 2 },
        HarnessEvent::Health(HarnessHealth::ready()),
        HarnessEvent::ModelsLoaded { models: Vec::new() },
        HarnessEvent::AgentsLoaded { agents: Vec::new() },
        HarnessEvent::CommandsLoaded {
            directory: Some(directory.clone()),
            commands: Vec::new(),
        },
        HarnessEvent::SkillsLoaded {
            directory: Some(directory.clone()),
            skills: Vec::new(),
        },
    ] {
        sender
            .send(passive.clone())
            .await
            .expect("passive adapter event delivered");
        wait_harness_event(&events, &passive).await;
    }
    // The runtime's activity hook runs just after publishing the event.
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        service
            .sweep_idle_instances(Instant::now())
            .await
            .expect("expired sweep"),
        1,
        "repeated Health/connection/catalog events must not keep an idle server alive"
    );
    assert!(!opencode_running(&service, &directory).await);
    service.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn final_idle_status_still_resets_the_idle_window() {
    let _serial = SERIAL.lock().await;
    let (service, harness, directory, sender) = start_service("idle-status-reset").await;
    let events = service.subscribe();
    let aged = Instant::now() - Duration::from_secs(11 * 60);
    assert!(service.debug_set_instance_activity_at(&harness, Some(&directory), aged));

    let idle = HarnessEvent::SessionStatus {
        session: SessionId::new("ses-busy"),
        state: SessionState::Idle,
    };
    sender
        .send(idle.clone())
        .await
        .expect("final Idle status delivered");
    wait_harness_event(&events, &idle).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let reset_at = Instant::now();
    assert_eq!(
        service
            .sweep_idle_instances(reset_at + Duration::from_secs(9 * 60))
            .await
            .expect("early sweep"),
        0,
        "the final Idle status resets the idle clock to now; 9 minutes is not enough"
    );
    assert!(opencode_running(&service, &directory).await);
    assert_eq!(
        service
            .sweep_idle_instances(reset_at + Duration::from_secs(11 * 60))
            .await
            .expect("expired sweep"),
        1
    );
    assert!(!opencode_running(&service, &directory).await);
    service.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn pending_ask_keeps_the_server_alive_and_resolution_starts_a_full_window() {
    let _serial = SERIAL.lock().await;
    let (service, _harness, directory, sender) = start_service("pending-ask").await;

    sender
        .send(HarnessEvent::PermissionAsked {
            request: PermissionRequest {
                id: "perm-idle-1".into(),
                session: SessionId::new("ses-ask"),
                action: "bash".into(),
                resources: vec!["echo hi".into()],
                message: None,
                diff: None,
            },
        })
        .await
        .expect("ask event delivered");
    wait_until("pending ask indexed", || async {
        service
            .pending_asks()
            .await
            .map(|asks| asks.len() == 1)
            .unwrap_or(false)
    })
    .await;

    assert_eq!(
        service
            .sweep_idle_instances(Instant::now() + Duration::from_secs(60 * 60))
            .await
            .expect("busy sweep"),
        0,
        "an instance with a pending ask is never idle-stopped"
    );
    assert!(opencode_running(&service, &directory).await);

    sender
        .send(HarnessEvent::PermissionReplied {
            session: Some(SessionId::new("ses-ask")),
            request: "perm-idle-1".into(),
            decision: PermissionDecision::Once,
        })
        .await
        .expect("resolution delivered");
    wait_until("pending ask resolved", || async {
        service
            .pending_asks()
            .await
            .map(|asks| asks.is_empty())
            .unwrap_or(false)
    })
    .await;
    let resolved_at = Instant::now();
    assert_eq!(
        service
            .sweep_idle_instances(resolved_at + Duration::from_secs(9 * 60))
            .await
            .expect("early sweep"),
        0,
        "the resolution reset the idle window; 9 minutes is not enough"
    );
    assert!(opencode_running(&service, &directory).await);
    assert_eq!(
        service
            .sweep_idle_instances(resolved_at + Duration::from_secs(11 * 60))
            .await
            .expect("expired sweep"),
        1,
        "the full window after the last activity stops the server"
    );
    assert!(!opencode_running(&service, &directory).await);
    service.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn a_running_session_row_without_a_run_keeps_the_server_alive_until_idle() {
    let _serial = SERIAL.lock().await;
    let (service, harness, directory, sender) = start_service("busy-session").await;
    let session = SessionId::new("ses-busy");

    sender
        .send(HarnessEvent::SessionCreated {
            session: session.clone(),
            title: Some("Busy chat".into()),
            parent: None,
            agent: None,
        })
        .await
        .expect("session event delivered");
    wait_until("session indexed", || async {
        service.get_session(&harness, &session).await.is_ok()
    })
    .await;
    sender
        .send(HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        })
        .await
        .expect("busy status delivered");
    wait_until("session marked running", || async {
        service
            .get_session(&harness, &session)
            .await
            .map(|record| record.running)
            .unwrap_or(false)
    })
    .await;

    assert_eq!(
        service
            .sweep_idle_instances(Instant::now() + Duration::from_secs(60 * 60))
            .await
            .expect("busy sweep"),
        0,
        "a harness session reported Busy keeps its server alive indefinitely"
    );
    assert!(opencode_running(&service, &directory).await);

    sender
        .send(HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Idle,
        })
        .await
        .expect("idle status delivered");
    wait_until("session no longer running", || async {
        service
            .get_session(&harness, &session)
            .await
            .map(|record| !record.running)
            .unwrap_or(false)
    })
    .await;
    let idle_at = Instant::now();
    assert_eq!(
        service
            .sweep_idle_instances(idle_at + Duration::from_secs(9 * 60))
            .await
            .expect("early sweep"),
        0,
        "the Idle status reset the idle window; 9 minutes is not enough"
    );
    assert!(opencode_running(&service, &directory).await);
    assert_eq!(
        service
            .sweep_idle_instances(idle_at + Duration::from_secs(11 * 60))
            .await
            .expect("expired sweep"),
        1
    );
    assert!(!opencode_running(&service, &directory).await);
    service.shutdown().await.expect("clean shutdown");
}

#[tokio::test]
async fn nonterminal_run_keeps_the_server_alive_and_completion_starts_a_full_window() {
    let _serial = SERIAL.lock().await;
    let (service, harness, directory, sender) = start_service("active-run").await;

    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            harness.clone(),
            Some(directory.clone()),
            Prompt {
                text: "stay running".into(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("run accepted");
    wait_until("prompt sent to adapter", || async {
        prompt_slot()
            .lock()
            .expect("prompt slot")
            .as_ref()
            .map(|calls| calls.lock().expect("prompt calls").len() == 1)
            .unwrap_or(false)
    })
    .await;
    let active = service.get_run(&submitted.id).await.expect("active run");
    assert_eq!(active.state, RunState::Running);
    assert!(!active.is_terminal());

    assert_eq!(
        service
            .sweep_idle_instances(Instant::now() + Duration::from_secs(60 * 60))
            .await
            .expect("busy sweep"),
        0,
        "a nonterminal runtime-owned run keeps its server alive"
    );
    assert!(opencode_running(&service, &directory).await);

    for state in [SessionState::Busy, SessionState::Idle] {
        sender
            .send(HarnessEvent::SessionStatus {
                session: SessionId::new("ses-busy"),
                state,
            })
            .await
            .expect("turn status delivered");
    }
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("run settles after Idle")
        .expect("run waiter joins");
    assert_eq!(terminal.state, RunState::Completed);
    let completed_at = Instant::now();
    assert_eq!(
        service
            .sweep_idle_instances(completed_at + Duration::from_secs(9 * 60))
            .await
            .expect("early sweep"),
        0,
        "settlement reset the idle window; 9 minutes is not enough"
    );
    assert!(opencode_running(&service, &directory).await);
    assert_eq!(
        service
            .sweep_idle_instances(completed_at + Duration::from_secs(11 * 60))
            .await
            .expect("expired sweep"),
        1
    );
    assert!(!opencode_running(&service, &directory).await);
    service.shutdown().await.expect("clean shutdown");
}
