//! Runtime-owned idle stop probe (fake harness only; no real opencode child,
//! no GUI and no `~/.warp` file).
//!
//! Pins the semantics of `server_idle_stop_minutes`:
//! - zero disables idle stopping;
//! - only workspace-scoped managed instances are candidates (the shared app-wide
//!   managed singleton and a workspace-scoped attached service are exempt);
//! - an instance is stopped only after the configured window without activity,
//!   through the ordinary adapter stop path, so status stops listing it and a
//!   later prompt starts exactly one fresh healthy server.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent,
    HarnessId, HarnessRegistry, HealthState, InstanceScope, Prompt, SessionId, SessionState,
    SessionSummary,
};
use warp_agent_core::runtime::{
    LifecycleEvent, RunPromptRequest, RunState, RuntimeEvent, RuntimePaths, RuntimeService,
};
use warp_agent_core::settings::AppSettings;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
static SCRATCH: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static STOPPED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn flags() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    (
        Arc::clone(STARTED.get_or_init(|| Arc::new(AtomicBool::new(false)))),
        Arc::clone(STOPPED.get_or_init(|| Arc::new(AtomicBool::new(false)))),
    )
}

fn summary(id: &str, directory: Option<&Path>) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Idle-stop chat".into(),
        parent: None,
        directory: directory.map(Path::to_path_buf),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
    }
}

fn opencode_factory(config: HarnessConfig) -> Box<dyn Harness> {
    FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
    let (started, stopped) = flags();
    let directory = config.directory.clone();
    let mut fake = FakeHarness::with_flags("opencode", started, stopped)
        .seed_session(summary("ses-idle", directory.as_deref()))
        .scripted(vec![
            HarnessEvent::SessionStatus {
                session: SessionId::new("ses-idle"),
                state: SessionState::Busy,
            },
            HarnessEvent::SessionStatus {
                session: SessionId::new("ses-idle"),
                state: SessionState::Idle,
            },
        ]);
    if let Some(directory) = directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn app_managed_factory(_config: HarnessConfig) -> Box<dyn Harness> {
    Box::new(FakeHarness::new("app-managed"))
}

fn attached_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new("attached-ws");
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn descriptor(
    id: &str,
    connection: ConnectionKind,
    scope: InstanceScope,
    factory: fn(HarnessConfig) -> Box<dyn Harness>,
) -> HarnessDescriptor {
    HarnessDescriptor {
        id: HarnessId::new(id),
        label: "Idle probe fake",
        default_executable: "fake",
        connection,
        scope,
        capabilities: HarnessCapabilities::OPENCODE_V1,
        launch: None,
        factory: Some(factory),
    }
}

fn registry() -> HarnessRegistry {
    let mut registry = HarnessRegistry::new();
    registry
        .register(descriptor(
            "opencode",
            ConnectionKind::Managed,
            InstanceScope::Workspace,
            opencode_factory,
        ))
        .expect("workspace descriptor registers");
    registry
        .register(descriptor(
            "app-managed",
            ConnectionKind::Managed,
            InstanceScope::App,
            app_managed_factory,
        ))
        .expect("shared descriptor registers");
    registry
        .register(descriptor(
            "attached-ws",
            ConnectionKind::Attached,
            InstanceScope::Workspace,
            attached_factory,
        ))
        .expect("attached descriptor registers");
    registry
}

fn scratch_paths() -> RuntimePaths {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-idle-stop-probe-{}-{}",
        std::process::id(),
        SCRATCH.fetch_add(1, Ordering::SeqCst)
    ));
    RuntimePaths::under(root)
}

#[tokio::test]
async fn expired_idle_workspace_server_stops_cleanly_and_a_prompt_respawns_once() {
    let _serial = SERIAL.lock().await;
    FACTORY_CALLS.store(0, Ordering::SeqCst);
    let (started, stopped) = flags();
    started.store(false, Ordering::SeqCst);
    stopped.store(false, Ordering::SeqCst);

    let root = std::env::temp_dir().join(format!(
        "warp-agent-idle-stop-workspace-{}",
        std::process::id()
    ));
    let workspace = root.join("workspace");
    let attached_root = root.join("attached");
    let opencode = HarnessId::new("opencode");
    let shared = HarnessId::new("app-managed");
    let attached = HarnessId::new("attached-ws");
    let service = RuntimeService::with_paths(registry(), scratch_paths());

    service
        .start_harness(&opencode, Some(&workspace))
        .await
        .expect("workspace server starts");
    service
        .start_harness(&shared, None)
        .await
        .expect("shared server starts");
    service
        .start_harness(&attached, Some(&attached_root))
        .await
        .expect("attached workspace service starts");
    assert_eq!(FACTORY_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        3
    );

    // 0 keeps servers up indefinitely.
    service
        .set_settings(AppSettings {
            server_idle_stop_minutes: 0,
            ..AppSettings::default()
        })
        .await
        .expect("zero idle stop saves");
    let far_future = Instant::now() + Duration::from_secs(24 * 60 * 60);
    assert_eq!(
        service
            .sweep_idle_instances(far_future)
            .await
            .expect("disabled sweep"),
        0
    );
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        3,
        "zero disables idle stopping"
    );
    assert!(!stopped.load(Ordering::SeqCst));

    // Default 10 minutes: not yet expired at 9, expired shortly after 10.
    service
        .set_settings(AppSettings::default())
        .await
        .expect("default idle stop saves");
    let events = service.subscribe();
    assert_eq!(
        service
            .sweep_idle_instances(Instant::now() + Duration::from_secs(9 * 60))
            .await
            .expect("early sweep"),
        0
    );
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        3,
        "nothing stops before the configured idle window"
    );
    assert!(!stopped.load(Ordering::SeqCst));

    let expired = Instant::now() + Duration::from_secs(10 * 60 + 2);
    assert_eq!(
        service
            .sweep_idle_instances(expired)
            .await
            .expect("expired sweep"),
        1,
        "only the expired workspace-scoped managed instance stops"
    );
    assert!(stopped.load(Ordering::SeqCst), "adapter stop path ran");
    assert_eq!(FACTORY_CALLS.load(Ordering::SeqCst), 1);

    let running = service.running_harnesses().await.expect("running metadata");
    assert!(
        !running.iter().any(|metadata| metadata.id == opencode
            && metadata.directory.as_deref() == Some(workspace.as_path())),
        "stopped workspace server is no longer a connected/running harness"
    );
    assert!(
        running.iter().any(|metadata| metadata.id == shared),
        "the shared app-wide server is exempt from idle stop"
    );
    assert!(
        running.iter().any(|metadata| metadata.id == attached),
        "an attached workspace-scoped service is not a managed instance to idle-stop"
    );
    assert_eq!(
        service
            .health(&opencode, Some(&workspace))
            .await
            .expect("health read")
            .state,
        HealthState::Unavailable,
        "health reports the stopped workspace server as not running"
    );

    let mut stopped_lifecycle = false;
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, directory }) =
            event
            && harness == opencode
            && directory.as_deref() == Some(workspace.as_path())
        {
            stopped_lifecycle = true;
        }
    }
    assert!(
        stopped_lifecycle,
        "idle stop announces HarnessStopped for the retired instance"
    );

    // A later prompt starts exactly one fresh healthy adapter via the ordinary
    // ensure/start path and completes normally.
    started.store(false, Ordering::SeqCst);
    stopped.store(false, Ordering::SeqCst);
    let submitted = service
        .submit_prompt(RunPromptRequest::new(
            opencode.clone(),
            Some(workspace.clone()),
            Prompt {
                text: "wake the idle workspace".into(),
                ..Prompt::default()
            },
        ))
        .await
        .expect("prompt accepted after idle stop");
    let terminal = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
        .await
        .expect("respawned turn completes")
        .expect("run waiter joins");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(
        FACTORY_CALLS.load(Ordering::SeqCst),
        2,
        "the prompt started exactly one replacement adapter"
    );
    assert!(
        started.load(Ordering::SeqCst),
        "replacement adapter started"
    );
    assert!(
        !stopped.load(Ordering::SeqCst),
        "the replacement was not immediately stopped"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .iter()
            .any(|metadata| metadata.id == opencode
                && metadata.directory.as_deref() == Some(workspace.as_path())),
        "the workspace is connected again on its fresh server"
    );

    service.shutdown().await.expect("clean shutdown");
}
