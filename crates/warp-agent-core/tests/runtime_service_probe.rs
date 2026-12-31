//! Headless runtime service probe: a registry with fake workspace, shared and
//! attached harnesses is owned by the service without a window, a door or a
//! real child process. It covers lifecycle, catalogs, the session index, the
//! typed event stream, ownership placeholders, shutdown and error prefixes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_channel::{Receiver, TryRecvError};
use serde_json::json;

use warp_agent_core::harness::test_support::{FakeCallThreadLog, FakeHarness, FakeStopGate};
use warp_agent_core::harness::{
    Agent, Command, CommandRun, ConnectionKind, FileDiff, FormAnswer, FormRequest, Harness,
    HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessError, HarnessEvent,
    HarnessHealth, HarnessId, HarnessReattach, HarnessRegistry, HealthState, HistoryMessage,
    InboxDelivery, InboxItem, InstanceScope, McpConfig, McpServer, Model, NewSession,
    PermissionDecision, PermissionRequest, Prompt, Provider, SessionId, SessionState,
    SessionSummary, Skill, TurnObservation, TurnObservationRequest,
};
use warp_agent_core::runtime::{
    HarnessAvailability, LifecycleEvent, RuntimeEvent, RuntimePaths, RuntimeService,
    RuntimeServiceConfig, ServiceError, SessionEvent, SessionIndex, SessionOwnership,
    SessionRecord,
};

const WORKSPACE: &str = "fake-ws";
const SHARED: &str = "fake-shared";
const ATTACHED: &str = "fake-attached";

static SCRATCH_SERVICE: AtomicU64 = AtomicU64::new(0);

fn scratch_paths() -> RuntimePaths {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-runtime-service-scratch-{}-{}",
        std::process::id(),
        SCRATCH_SERVICE.fetch_add(1, Ordering::SeqCst)
    ));
    debug_assert!(root.starts_with(std::env::temp_dir()));
    RuntimePaths::under(root)
}

fn workspace_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(WORKSPACE);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn shared_factory(_config: HarnessConfig) -> Box<dyn Harness> {
    Box::new(FakeHarness::new(SHARED))
}

fn attached_factory(_config: HarnessConfig) -> Box<dyn Harness> {
    Box::new(FakeHarness::new(ATTACHED))
}

fn descriptor(
    id: &str,
    label: &'static str,
    connection: ConnectionKind,
    scope: InstanceScope,
    capabilities: HarnessCapabilities,
    factory: fn(HarnessConfig) -> Box<dyn Harness>,
) -> HarnessDescriptor {
    HarnessDescriptor {
        id: HarnessId::new(id),
        label,
        default_executable: "fake",
        connection,
        scope,
        capabilities,
        launch: None,
        factory: Some(factory),
    }
}

fn registry_of(descriptors: Vec<HarnessDescriptor>) -> HarnessRegistry {
    let mut registry = HarnessRegistry::new();
    for descriptor in descriptors {
        registry
            .register(descriptor)
            .expect("the fake descriptor registers");
    }
    registry
}

fn descriptor_without_factory(
    id: &str,
    label: &'static str,
    connection: ConnectionKind,
    scope: InstanceScope,
    capabilities: HarnessCapabilities,
) -> HarnessDescriptor {
    let mut descriptor = descriptor(id, label, connection, scope, capabilities, shared_factory);
    descriptor.factory = None;
    descriptor
}

fn factory_flags() -> &'static (Arc<AtomicBool>, Arc<AtomicBool>) {
    static FLAGS: OnceLock<(Arc<AtomicBool>, Arc<AtomicBool>)> = OnceLock::new();
    FLAGS.get_or_init(|| {
        (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    })
}

fn factory_fake(config: HarnessConfig) -> Box<dyn Harness> {
    let (started, stopped) = factory_flags();
    let mut fake =
        FakeHarness::with_flags("factory-fake", Arc::clone(started), Arc::clone(stopped))
            .seed_models(vec![model("provider/factory-model", &["fast"])]);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

/// The three-scope fake registry: one workspace-scoped managed harness, one
/// shared app-wide managed harness and one app-wide attached harness.
fn fake_registry() -> (HarnessRegistry, HarnessId, HarnessId, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(descriptor(
            WORKSPACE,
            "Fake workspace",
            ConnectionKind::Managed,
            InstanceScope::Workspace,
            HarnessCapabilities::OPENCODE_V1,
            workspace_factory,
        ))
        .expect("workspace descriptor");
    registry
        .register(descriptor(
            SHARED,
            "Fake shared",
            ConnectionKind::Managed,
            InstanceScope::App,
            HarnessCapabilities::OPENCODE_V1,
            shared_factory,
        ))
        .expect("shared descriptor");
    registry
        .register(descriptor(
            ATTACHED,
            "Fake attached",
            ConnectionKind::Attached,
            InstanceScope::App,
            HarnessCapabilities::OPENCODE_V2,
            attached_factory,
        ))
        .expect("attached descriptor");
    (
        registry,
        HarnessId::new(WORKSPACE),
        HarnessId::new(SHARED),
        HarnessId::new(ATTACHED),
    )
}

fn workspace_dir() -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "warp-agent-runtime-service-probe-{}",
            std::process::id()
        ))
        .join("workspace")
}

fn summary(
    id: &str,
    title: &str,
    parent: Option<&str>,
    directory: Option<&Path>,
    running: bool,
) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: title.into(),
        parent: parent.map(SessionId::new),
        directory: directory.map(Path::to_path_buf),
        updated_ms: 10,
        created_ms: 5,
        running,
        origin: None,
    }
}

fn model(key: &str, variants: &[&str]) -> Model {
    Model {
        key: key.into(),
        provider: "provider".into(),
        variants: variants.iter().map(|variant| variant.to_string()).collect(),
        context_limit: 4096,
    }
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

#[tokio::test]
async fn headless_service_starts_harnesses_reports_catalogs_and_tracks_sessions() {
    let directory = workspace_dir();
    let (registry, workspace, shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());

    let workspace_started = Arc::new(AtomicBool::new(false));
    let workspace_stopped = Arc::new(AtomicBool::new(false));
    let shared_started = Arc::new(AtomicBool::new(false));
    let shared_stopped = Arc::new(AtomicBool::new(false));

    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::clone(&workspace_started),
                Arc::clone(&workspace_stopped),
            )
            .scoped(directory.clone())
            .seed_session(summary("s-1", "Seed chat", None, Some(&directory), false))
            .seed_models(vec![model("provider/ws-model", &["low", "high"])]),
        ))
        .expect("workspace fake registers");
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                SHARED,
                Arc::clone(&shared_started),
                Arc::clone(&shared_stopped),
            )
            .seed_models(vec![model("provider/shared-model", &["fast"])]),
        ))
        .expect("shared fake registers");

    let events = service.subscribe();

    let workspace_meta = service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace harness starts");
    assert_eq!(workspace_meta.id, workspace);
    assert_eq!(workspace_meta.label, "Fake workspace");
    assert_eq!(workspace_meta.connection, ConnectionKind::Managed);
    assert_eq!(workspace_meta.scope, InstanceScope::Workspace);
    assert_eq!(workspace_meta.availability, HarnessAvailability::Available);
    assert_eq!(workspace_meta.health, HarnessHealth::ready());
    assert_eq!(
        workspace_meta.capabilities,
        HarnessCapabilities::OPENCODE_V1
    );
    assert_eq!(workspace_meta.directory, Some(directory.clone()));
    assert!(workspace_started.load(Ordering::SeqCst));

    let shared_meta = service
        .start_harness(&shared, None)
        .await
        .expect("shared harness starts");
    assert_eq!(shared_meta.id, shared);
    assert_eq!(shared_meta.label, "Fake shared");
    assert_eq!(shared_meta.connection, ConnectionKind::Managed);
    assert_eq!(shared_meta.scope, InstanceScope::App);
    assert_eq!(shared_meta.availability, HarnessAvailability::Available);
    assert_eq!(shared_meta.health, HarnessHealth::ready());
    assert_eq!(shared_meta.capabilities, HarnessCapabilities::OPENCODE_V1);
    assert_eq!(shared_meta.directory, None);
    assert!(shared_started.load(Ordering::SeqCst));

    let listed = service.harnesses().await.expect("registry metadata");
    let workspace_row = listed
        .iter()
        .find(|metadata| metadata.id == workspace)
        .expect("workspace row");
    assert_eq!(workspace_row.health, HarnessHealth::ready());
    assert_eq!(workspace_row.directory, Some(directory.clone()));
    let shared_row = listed
        .iter()
        .find(|metadata| metadata.id == shared)
        .expect("shared row");
    assert_eq!(shared_row.health, HarnessHealth::ready());

    assert_eq!(
        service
            .health(&workspace, Some(&directory))
            .await
            .expect("workspace health"),
        HarnessHealth::ready()
    );
    assert_eq!(
        service.health(&shared, None).await.expect("shared health"),
        HarnessHealth::ready()
    );

    assert_eq!(
        service
            .models(&workspace, Some(&directory))
            .await
            .expect("workspace models"),
        vec![model("provider/ws-model", &["low", "high"])]
    );
    assert_eq!(
        service.models(&shared, None).await.expect("shared models"),
        vec![model("provider/shared-model", &["fast"])]
    );

    let created = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Probe chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("session created");
    let expected = SessionRecord {
        id: SessionId::new("s-1"),
        harness: workspace.clone(),
        directory: Some(directory.clone()),
        title: "Probe chat".into(),
        parent: None,
        running: false,
        ownership: SessionOwnership::External,
        updated_ms: 10,
        created_ms: 5,
        origin: None,
    };
    assert_eq!(created, expected);

    let session_event = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Created(record))
                if record.id.as_str() == "s-1"
        )
    })
    .await;
    let RuntimeEvent::Session(SessionEvent::Created(record)) = session_event else {
        unreachable!("the waited-for event is the session creation");
    };
    assert_eq!(record, expected);

    assert_eq!(
        service.list_sessions().await.expect("session list"),
        vec![expected.clone()]
    );
    assert_eq!(
        service
            .get_session(&workspace, &SessionId::new("s-1"))
            .await
            .expect("session by id"),
        expected
    );
    let missing = service
        .get_session(&shared, &SessionId::new("s-1"))
        .await
        .expect_err("another harness does not know the session");
    assert!(matches!(missing, ServiceError::UnknownSession { .. }));
    assert!(
        missing.to_string().starts_with("unknown:"),
        "unknown session keeps its prefix: {missing}"
    );

    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("workspace stops");
    assert!(workspace_stopped.load(Ordering::SeqCst));
    assert!(!shared_stopped.load(Ordering::SeqCst));
    let stopped_event = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == workspace
        )
    })
    .await;
    assert!(matches!(
        stopped_event,
        RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { .. })
    ));
    let running = service.running_harnesses().await.expect("running metadata");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, shared);
    assert_eq!(
        service
            .health(&workspace, Some(&directory))
            .await
            .expect("workspace health after stop")
            .state,
        HealthState::Unavailable
    );
    assert_eq!(
        service
            .health(&shared, None)
            .await
            .expect("shared health after workspace stop")
            .state,
        HealthState::Ready
    );

    // shutdown stops every still-running instance, including the app-wide one
    service.shutdown().await.expect("service shuts down");
    assert!(service.is_shutdown());
    assert!(shared_stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata after shutdown")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == shared
        )
    })
    .await;
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped)
        )
    })
    .await;
    let after_shutdown = service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect_err("a shut-down service refuses starts");
    assert!(matches!(after_shutdown, ServiceError::Shutdown));
    assert!(
        after_shutdown.to_string().starts_with("unavailable:"),
        "shutdown keeps the unavailable prefix: {after_shutdown}"
    );
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list after shutdown")
            .is_empty()
    );
}

#[tokio::test]
async fn harness_events_update_the_session_index_and_reach_subscribers() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());

    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .scoped(directory.clone())
            .seed_session(summary(
                "s-1",
                "Seed chat",
                Some("root-session"),
                Some(&directory),
                false,
            ))
            .scripted(vec![
                HarnessEvent::SessionCreated {
                    session: SessionId::new("s-child"),
                    title: Some("Child chat".into()),
                    parent: Some(SessionId::new("s-1")),
                    agent: None,
                },
                HarnessEvent::SessionChanged {
                    session: SessionId::new("s-1"),
                    title: Some("Renamed chat".into()),
                    parent: None,
                    agent: None,
                },
                HarnessEvent::SessionStatus {
                    session: SessionId::new("s-1"),
                    state: SessionState::Busy,
                },
                HarnessEvent::SessionStatus {
                    session: SessionId::new("s-1"),
                    state: SessionState::Idle,
                },
                HarnessEvent::SessionDeleted {
                    session: SessionId::new("s-child"),
                },
            ]),
        ))
        .expect("workspace fake registers");

    let events = service.subscribe();
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    let created = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Seed chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("seed session created");
    assert_eq!(created.ownership, SessionOwnership::External);
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Created(record))
                if record.id.as_str() == "s-1"
        )
    })
    .await;

    service
        .call(
            &workspace,
            Some(&directory),
            "send_prompt",
            &json!({"session": "s-1", "text": "go"}),
        )
        .await
        .expect("scripted prompt emitted its events");

    let harness_event = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Harness {
                harness,
                directory: event_directory,
                event: HarnessEvent::SessionCreated { session, .. },
            } if *harness == workspace
                && event_directory.as_deref() == Some(directory.as_path())
                && session.as_str() == "s-child"
        )
    })
    .await;
    assert!(matches!(
        harness_event,
        RuntimeEvent::Harness {
            event: HarnessEvent::SessionCreated { .. },
            ..
        }
    ));

    let child_created = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Created(record))
                if record.id.as_str() == "s-child"
        )
    })
    .await;
    let RuntimeEvent::Session(SessionEvent::Created(child)) = child_created else {
        unreachable!("the waited-for event is the child creation");
    };
    assert_eq!(child.harness, workspace);
    assert_eq!(child.directory, Some(directory.clone()));
    assert_eq!(child.title, "Child chat");
    assert_eq!(child.parent, Some(SessionId::new("s-1")));
    assert!(!child.running);
    assert_eq!(child.ownership, SessionOwnership::Unmanaged);

    let renamed = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Updated(record))
                if record.id.as_str() == "s-1" && record.title == "Renamed chat"
        )
    })
    .await;
    let RuntimeEvent::Session(SessionEvent::Updated(record)) = renamed else {
        unreachable!("the waited-for event is the session update");
    };
    assert_eq!(record.parent, Some(SessionId::new("root-session")));
    assert_eq!(record.ownership, SessionOwnership::External);

    let busy = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Updated(record))
                if record.id.as_str() == "s-1" && record.running
        )
    })
    .await;
    assert!(matches!(
        busy,
        RuntimeEvent::Session(SessionEvent::Updated(record)) if record.running
    ));

    let idle = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Updated(record))
                if record.id.as_str() == "s-1" && !record.running
        )
    })
    .await;
    assert!(matches!(
        idle,
        RuntimeEvent::Session(SessionEvent::Updated(record)) if !record.running
    ));

    let removed = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Removed(record))
                if record.id.as_str() == "s-child"
        )
    })
    .await;
    assert!(matches!(
        removed,
        RuntimeEvent::Session(SessionEvent::Removed(record))
            if record.ownership == SessionOwnership::Unmanaged
    ));
    let gone = service
        .get_session(&workspace, &SessionId::new("s-child"))
        .await
        .expect_err("a deleted session leaves the index");
    assert!(matches!(gone, ServiceError::UnknownSession { .. }));

    let record = service
        .get_session(&workspace, &SessionId::new("s-1"))
        .await
        .expect("seed session stays indexed");
    assert_eq!(record.title, "Renamed chat");
    assert_eq!(record.parent, Some(SessionId::new("root-session")));
    assert_eq!(record.ownership, SessionOwnership::External);
    assert!(!record.running);

    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn refresh_sessions_starts_on_demand_and_preserves_ownership() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());

    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
                .scoped(directory.clone())
                .seed_session(summary("s-2", "Discovered", None, None, true)),
        ))
        .expect("workspace fake registers");

    let events = service.subscribe();
    let refreshed = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("refresh starts the harness on demand");
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id, SessionId::new("s-2"));
    assert_eq!(refreshed[0].directory, Some(directory.clone()));
    assert_eq!(refreshed[0].title, "Discovered");
    assert!(refreshed[0].running);
    assert_eq!(refreshed[0].ownership, SessionOwnership::Unmanaged);
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Created(record))
                if record.id.as_str() == "s-2"
                    && record.ownership == SessionOwnership::Unmanaged
        )
    })
    .await;

    let created = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Created".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("explicit create records external ownership");
    assert_eq!(created.id, SessionId::new("s-2"));
    assert_eq!(created.ownership, SessionOwnership::External);

    let again = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("refresh keeps the recorded ownership");
    assert_eq!(again[0].ownership, SessionOwnership::External);

    // the placeholder enum already models runtime-owned sessions for T06
    let mut index = SessionIndex::new();
    let recorded = index
        .record_created(
            &workspace,
            summary("s-runtime", "Runtime chat", None, Some(&directory), false),
            None,
            SessionOwnership::Runtime,
        )
        .expect("a runtime-owned session is a change");
    let SessionEvent::Created(record) = recorded else {
        unreachable!("inserting a new session is a creation");
    };
    assert_eq!(record.ownership, SessionOwnership::Runtime);

    service.shutdown().await.expect("service shuts down");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
}

#[tokio::test]
async fn service_errors_keep_the_harness_prefix_vocabulary() {
    let directory = workspace_dir();
    let (registry, workspace, shared, _attached) = fake_registry();
    let mut config = RuntimeServiceConfig::default();
    config.disabled_harnesses.insert(shared.clone());
    config.paths = scratch_paths();
    let service = RuntimeService::with_config(registry, config);
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .scoped(directory.clone()),
        ))
        .expect("workspace fake registers");

    let unknown = service
        .models(&HarnessId::new("no-such-harness"), None)
        .await
        .expect_err("unknown harness");
    assert_eq!(
        unknown,
        ServiceError::Harness(HarnessError::UnknownHarness("no-such-harness".into()))
    );
    assert!(
        unknown.to_string().starts_with("unknown:"),
        "unknown harness keeps its prefix: {unknown}"
    );

    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    let unsupported = service
        .call(&workspace, Some(&directory), "agents", &json!({}))
        .await
        .expect_err("the fake does not implement the agent catalog");
    assert!(
        unsupported.to_string().starts_with("unsupported:"),
        "unsupported adapter operation keeps its prefix: {unsupported}"
    );
    let bad_method = service
        .call(&workspace, Some(&directory), "no-such-method", &json!({}))
        .await
        .expect_err("unknown method");
    assert!(
        bad_method.to_string().starts_with("unsupported:"),
        "unknown method keeps its prefix: {bad_method}"
    );

    let metadata = service
        .harness_metadata(&shared, None)
        .await
        .expect("disabled harness metadata");
    assert_eq!(metadata.availability, HarnessAvailability::Disabled);
    let disabled = service
        .start_harness(&shared, None)
        .await
        .expect_err("disabled harness refuses to start");
    assert!(matches!(
        disabled,
        ServiceError::Harness(HarnessError::Disabled(_))
    ));
    assert!(
        disabled.to_string().starts_with("disabled:"),
        "disabled harness keeps its prefix: {disabled}"
    );
    let disabled_models = service
        .models(&shared, None)
        .await
        .expect_err("disabled harness refuses catalog access");
    assert!(
        disabled_models.to_string().starts_with("disabled:"),
        "{disabled_models}"
    );

    let no_directory = service
        .start_harness(&workspace, None)
        .await
        .expect_err("a workspace harness needs its directory");
    assert!(
        no_directory.to_string().starts_with("unavailable:"),
        "a missing scope keeps the unavailable prefix: {no_directory}"
    );
    assert!(
        ServiceError::from(HarnessError::Unavailable("not attached".into()))
            .to_string()
            .starts_with("unavailable:")
    );

    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn attached_harness_state_is_owned_by_the_service() {
    let (registry, _workspace, _shared, attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());

    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    service
        .register_instance(Box::new(FakeHarness::with_flags(
            ATTACHED,
            Arc::clone(&started),
            Arc::clone(&stopped),
        )))
        .expect("attached fake registers");

    let events = service.subscribe();
    let metadata = service
        .start_harness(&attached, None)
        .await
        .expect("attached harness starts");
    assert_eq!(metadata.connection, ConnectionKind::Attached);
    assert_eq!(metadata.scope, InstanceScope::App);
    assert_eq!(metadata.health, HarnessHealth::ready());
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(
        service
            .health(&attached, None)
            .await
            .expect("attached health")
            .state,
        HealthState::Ready
    );
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        1
    );

    service
        .stop_harness(&attached, None)
        .await
        .expect("attached harness stops");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == attached
        )
    })
    .await;

    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn refresh_after_event_keeps_omitted_parent_and_title() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .scoped(directory.clone())
            .seed_session(summary("s-1", "", None, None, false))
            .scripted(vec![HarnessEvent::SessionCreated {
                session: SessionId::new("s-1"),
                title: Some("Event title".into()),
                parent: Some(SessionId::new("root-session")),
                agent: None,
            }]),
        ))
        .expect("workspace fake registers");

    let events = service.subscribe();
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    service
        .call(
            &workspace,
            Some(&directory),
            "send_prompt",
            &json!({"session": "s-1", "text": "go"}),
        )
        .await
        .expect("the scripted event is emitted");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Created(record))
                if record.id.as_str() == "s-1"
                    && record.title == "Event title"
                    && record
                        .parent
                        .as_ref()
                        .is_some_and(|parent| parent.as_str() == "root-session")
        )
    })
    .await;

    let refreshed = service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("the list row refreshes the index");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(
        refreshed[0].title, "Event title",
        "an empty list title does not erase the event title"
    );
    assert_eq!(
        refreshed[0].parent.as_ref().map(SessionId::as_str),
        Some("root-session"),
        "an omitted list parent does not erase the additive lineage"
    );
    assert_eq!(refreshed[0].ownership, SessionOwnership::Unmanaged);
    assert_eq!(refreshed[0].directory, Some(directory.clone()));

    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_stop_keeps_the_instance_and_a_later_stop_retries() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
        .scoped(directory.clone())
        .seed_session(summary("s-1", "Seed chat", None, Some(&directory), false))
        .failing_stop(vec![HarnessError::Unavailable("stop refused".into())]);
    let sender = fake.event_sender();
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    let session = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Seed chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("session created");
    let events = service.subscribe();

    let error = service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect_err("the first stop fails");
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the stop error keeps its prefix: {error}"
    );
    assert!(!stopped.load(Ordering::SeqCst));
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        1,
        "a failed stop keeps the instance tracked"
    );
    assert_eq!(
        service
            .get_session(&workspace, &session.id)
            .await
            .expect("session kept")
            .id,
        session.id
    );
    assert!(
        matches!(events.try_recv(), Err(TryRecvError::Empty)),
        "a failed stop announces nothing"
    );

    sender
        .try_send(HarnessEvent::SessionChanged {
            session: session.id.clone(),
            title: Some("Renamed after failed stop".into()),
            parent: None,
            agent: None,
        })
        .expect("late event is queued");
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Updated(record))
                if record.id == session.id && record.title == "Renamed after failed stop"
        )
    })
    .await;

    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("the retry stops the instance");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == workspace
        )
    })
    .await;
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_preregistered_never_started_adapter_stops_and_failure_is_retryable() {
    let directory = workspace_dir();
    let registry = registry_of(vec![descriptor_without_factory(
        WORKSPACE,
        "Fake workspace",
        ConnectionKind::Managed,
        InstanceScope::Workspace,
        HarnessCapabilities::OPENCODE_V1,
    )]);
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let workspace = HarnessId::new(WORKSPACE);
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
        .scoped(directory.clone())
        .failing_stop(vec![HarnessError::Unavailable("stop refused".into())]);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let error = service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect_err("the pre-registered stop fails");
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the pre-registered stop error keeps its prefix: {error}"
    );
    assert!(!stopped.load(Ordering::SeqCst));
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

    // the failed stop kept the host instance: start still finds it even
    // though the descriptor has no factory
    let metadata = service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("the preserved pre-registered instance starts");
    assert_eq!(metadata.health, HarnessHealth::ready());
    assert_eq!(metadata.availability, HarnessAvailability::Available);
    assert!(started.load(Ordering::SeqCst));

    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("the retry stops the pre-registered instance");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == workspace
        )
    })
    .await;
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_preregistered_never_started_adapter_stops_without_starting() {
    let directory = workspace_dir();
    let registry = registry_of(vec![descriptor_without_factory(
        WORKSPACE,
        "Fake workspace",
        ConnectionKind::Managed,
        InstanceScope::Workspace,
        HarnessCapabilities::OPENCODE_V1,
    )]);
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let workspace = HarnessId::new(WORKSPACE);
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
        .scoped(directory.clone());
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    let metadata = service
        .harness_metadata(&workspace, Some(&directory))
        .await
        .expect("pre-registered metadata");
    assert_eq!(
        metadata.availability,
        HarnessAvailability::Available,
        "a registered pre-built adapter is available without a factory"
    );
    assert_eq!(metadata.health, HarnessHealth::unavailable("not running"));

    service
        .stop_harness(&workspace, Some(&directory))
        .await
        .expect("a never-started pre-registered adapter stops");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(!started.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    let retry = service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect_err("the stopped host entry is removed");
    assert!(
        retry.to_string().starts_with("unavailable:"),
        "the removed entry keeps the unavailable prefix: {retry}"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_shutdown_keeps_failed_instances_and_retry_closes_cleanly() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let fake = FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
        .scoped(directory.clone())
        .seed_session(summary("s-1", "Seed chat", None, Some(&directory), false))
        .failing_stop(vec![HarnessError::Unavailable(
            "shutdown stop refused".into(),
        )]);
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    let session = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Seed chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("session created");
    let events = service.subscribe();

    let error = service
        .shutdown()
        .await
        .expect_err("the first shutdown fails");
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the shutdown error keeps its prefix: {error}"
    );
    assert!(!stopped.load(Ordering::SeqCst));
    assert!(service.is_shutdown());
    let running = service
        .running_harnesses()
        .await
        .expect("failed instance stays tracked");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, workspace);
    assert_eq!(
        service.list_sessions().await.expect("sessions kept"),
        vec![session]
    );
    assert!(
        matches!(events.try_recv(), Err(TryRecvError::Empty)),
        "a failed shutdown announces nothing"
    );

    service
        .shutdown()
        .await
        .expect("the retry shutdown stops the failed instance");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == workspace
        )
    })
    .await;
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped)
        )
    })
    .await;
    assert!(
        service
            .list_sessions()
            .await
            .expect("session list after shutdown")
            .is_empty()
    );
    let closed = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("the closed receiver answers promptly");
    assert!(
        closed.is_err(),
        "the event receiver closes after a successful shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_stopped_subscribers_observe_the_cleared_ephemeral_projection() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let fake = FakeHarness::new(WORKSPACE)
        .scoped(directory.clone())
        .seed_session(summary(
            "s-projection",
            "Projection chat",
            None,
            Some(&directory),
            false,
        ));
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .refresh_sessions(&workspace, Some(&directory))
        .await
        .expect("session indexed");
    assert_eq!(service.list_sessions().await.expect("sessions").len(), 1);
    let events = service.subscribe();
    let shutdown = {
        let service = service.clone();
        tokio::spawn(async move { service.shutdown().await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("event");
            if matches!(
                event,
                RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped)
            ) {
                break;
            }
        }
    })
    .await
    .expect("ServiceStopped received");
    // A subscriber woken by ServiceStopped must see the cleared projection,
    // not stale sessions/pending rows that shutdown clears afterwards.
    assert!(
        service
            .list_sessions()
            .await
            .expect("sessions after ServiceStopped")
            .is_empty()
    );
    assert!(
        service
            .pending_asks()
            .await
            .expect("pending asks after ServiceStopped")
            .is_empty()
    );
    shutdown
        .await
        .expect("shutdown task joins")
        .expect("shutdown succeeds");
}

#[tokio::test]
async fn a_gated_stop_blocks_late_events_and_publishes_nothing_after_stop() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = async_channel::bounded(1);
    let (release_tx, release_rx) = async_channel::bounded(1);
    let fake = FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
        .scoped(directory.clone())
        .seed_session(summary("s-1", "Seed chat", None, Some(&directory), false))
        .with_stop_gate(FakeStopGate {
            entered: entered_tx,
            release: release_rx,
        });
    let sender = fake.event_sender();
    service
        .register_instance(Box::new(fake))
        .expect("workspace fake registers");
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    let session = service
        .create_session(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("Seed chat".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("session created");
    let events = service.subscribe();

    struct ReleaseOnDrop(Option<async_channel::Sender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(release) = self.0.take() {
                let _ = release.try_send(());
            }
        }
    }
    let mut release_guard = ReleaseOnDrop(Some(release_tx));
    let stop_service = service.clone();
    let stop_workspace = workspace.clone();
    let stop_directory = directory.clone();
    let stop_task = tokio::spawn(async move {
        stop_service
            .stop_harness(&stop_workspace, Some(&stop_directory))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("the stop enters the adapter gate")
        .expect("the gate signals");

    let _ = sender.try_send(HarnessEvent::SessionChanged {
        session: session.id.clone(),
        title: Some("Late title".into()),
        parent: None,
        agent: None,
    });
    let early = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
    assert!(
        early.is_err(),
        "a pump event during stop must not publish: {early:?}"
    );
    assert_eq!(
        service
            .get_session(&workspace, &session.id)
            .await
            .expect("session")
            .title,
        "Seed chat"
    );

    let _ = release_guard
        .0
        .take()
        .expect("release channel")
        .try_send(());
    stop_task
        .await
        .expect("the stop task joins")
        .expect("the stop succeeds");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStopped { harness, .. })
                if *harness == workspace
        )
    })
    .await;

    let _ = sender.try_send(HarnessEvent::SessionChanged {
        session: session.id.clone(),
        title: Some("After stop".into()),
        parent: None,
        agent: None,
    });
    let late = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
    assert!(
        late.is_err(),
        "a stopped instance publishes nothing: {late:?}"
    );
    assert_eq!(
        service
            .get_session(&workspace, &session.id)
            .await
            .expect("session")
            .title,
        "Seed chat"
    );
    drop(release_guard);
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn adapter_health_and_events_run_off_the_caller_thread() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let log: FakeCallThreadLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .scoped(directory.clone())
            .record_call_threads(Arc::clone(&log)),
        ))
        .expect("workspace fake registers");
    let caller = std::thread::current().id();

    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("workspace starts");
    service
        .health(&workspace, Some(&directory))
        .await
        .expect("health check");
    service
        .harness_metadata(&workspace, Some(&directory))
        .await
        .expect("metadata health");
    service.harnesses().await.expect("registry metadata");

    let recorded = log.lock().expect("thread log").clone();
    let events_calls: Vec<_> = recorded
        .iter()
        .filter(|(call, _)| *call == "events")
        .collect();
    let health_calls: Vec<_> = recorded
        .iter()
        .filter(|(call, _)| *call == "health")
        .collect();
    assert!(!events_calls.is_empty(), "events() was exercised");
    assert!(!health_calls.is_empty(), "health() was exercised");
    for (call, thread) in recorded
        .iter()
        .filter(|(call, _)| *call == "events" || *call == "health")
    {
        assert_ne!(
            *thread, caller,
            "{call} ran on the caller thread instead of a blocking worker"
        );
    }
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_harness_starts_through_its_factory_with_ordered_lifecycle() {
    let directory = workspace_dir();
    let (started, stopped) = factory_flags();
    started.store(false, Ordering::SeqCst);
    stopped.store(false, Ordering::SeqCst);
    let registry = registry_of(vec![descriptor(
        "factory-fake",
        "Factory fake",
        ConnectionKind::Managed,
        InstanceScope::Workspace,
        HarnessCapabilities::NONE,
        factory_fake,
    )]);
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let id = HarnessId::new("factory-fake");
    let events = service.subscribe();

    let metadata = service
        .start_harness(&id, Some(&directory))
        .await
        .expect("the factory-created harness starts");
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(metadata.id, id);
    assert_eq!(metadata.label, "Factory fake");
    assert_eq!(metadata.health, HarnessHealth::ready());
    assert_eq!(metadata.availability, HarnessAvailability::Available);
    assert_eq!(metadata.directory, Some(directory.clone()));

    let starting = next_event(&events).await;
    assert!(
        matches!(
            &starting,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStarting {
                harness,
                directory: event_directory,
            }) if *harness == id && event_directory.as_deref() == Some(directory.as_path())
        ),
        "the first lifecycle fact is starting: {starting:?}"
    );
    let started_fact = next_event(&events).await;
    assert!(
        matches!(
            &started_fact,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStarted {
                harness,
                directory: event_directory,
            }) if *harness == id && event_directory.as_deref() == Some(directory.as_path())
        ),
        "starting precedes started: {started_fact:?}"
    );

    assert_eq!(
        service
            .models(&id, Some(&directory))
            .await
            .expect("factory catalog"),
        vec![model("provider/factory-model", &["fast"])]
    );
    service
        .stop_harness(&id, Some(&directory))
        .await
        .expect("the factory harness stops");
    assert!(stopped.load(Ordering::SeqCst));
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn a_failed_start_cleans_the_instance_and_reports_lifecycle() {
    let id = HarnessId::new("failing-fake");
    let registry = registry_of(vec![descriptor_without_factory(
        "failing-fake",
        "Failing fake",
        ConnectionKind::Managed,
        InstanceScope::App,
        HarnessCapabilities::NONE,
    )]);
    let service = RuntimeService::with_paths(registry, scratch_paths());
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                "failing-fake",
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .failing_start(HarnessError::Unavailable("start exploded".into())),
        ))
        .expect("failing fake registers");
    let events = service.subscribe();

    let error = service
        .start_harness(&id, None)
        .await
        .expect_err("the start fails");
    assert!(matches!(
        error,
        ServiceError::Harness(HarnessError::Unavailable(_))
    ));
    assert!(
        error.to_string().starts_with("unavailable:"),
        "the start error keeps its prefix: {error}"
    );
    let starting = next_event(&events).await;
    assert!(matches!(
        starting,
        RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStarting { harness, .. }) if harness == id
    ));
    let failed = next_event(&events).await;
    assert!(
        matches!(
            &failed,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStartFailed {
                harness,
                error: message,
                ..
            }) if *harness == id && message.starts_with("unavailable:")
        ),
        "a failed start reports the prefixed failure: {failed:?}"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    let metadata = service
        .harness_metadata(&id, None)
        .await
        .expect("failed harness metadata");
    assert!(matches!(
        metadata.availability,
        HarnessAvailability::Unavailable(_)
    ));
    let retry = service
        .start_harness(&id, None)
        .await
        .expect_err("the failed boot left no host instance");
    assert!(
        retry.to_string().starts_with("unavailable:"),
        "the retry reports the missing adapter: {retry}"
    );
    service.shutdown().await.expect("service shuts down");
}

#[tokio::test]
async fn workspace_instances_are_isolated_and_indexed_by_directory() {
    let base = workspace_dir();
    let directory_a = base.join("a");
    let directory_b = base.join("b");
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let started_a = Arc::new(AtomicBool::new(false));
    let stopped_a = Arc::new(AtomicBool::new(false));
    let started_b = Arc::new(AtomicBool::new(false));
    let stopped_b = Arc::new(AtomicBool::new(false));
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(WORKSPACE, Arc::clone(&started_a), Arc::clone(&stopped_a))
                .scoped(directory_a.clone())
                .seed_session(summary(
                    "s-a",
                    "Workspace A",
                    None,
                    Some(&directory_a),
                    false,
                ))
                .seed_models(vec![model("provider/a-model", &[])]),
        ))
        .expect("workspace A registers");
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(WORKSPACE, Arc::clone(&started_b), Arc::clone(&stopped_b))
                .scoped(directory_b.clone())
                .seed_session(summary(
                    "s-b",
                    "Workspace B",
                    None,
                    Some(&directory_b),
                    false,
                ))
                .seed_models(vec![model("provider/b-model", &[])]),
        ))
        .expect("workspace B registers");

    let metadata_a = service
        .start_harness(&workspace, Some(&directory_a))
        .await
        .expect("workspace A starts");
    let metadata_b = service
        .start_harness(&workspace, Some(&directory_b))
        .await
        .expect("workspace B starts");
    assert_eq!(metadata_a.directory, Some(directory_a.clone()));
    assert_eq!(metadata_b.directory, Some(directory_b.clone()));
    assert!(started_a.load(Ordering::SeqCst));
    assert!(started_b.load(Ordering::SeqCst));
    assert_eq!(
        service
            .models(&workspace, Some(&directory_a))
            .await
            .expect("workspace A models"),
        vec![model("provider/a-model", &[])]
    );
    assert_eq!(
        service
            .models(&workspace, Some(&directory_b))
            .await
            .expect("workspace B models"),
        vec![model("provider/b-model", &[])]
    );

    let session_a = service
        .create_session(
            &workspace,
            Some(&directory_a),
            NewSession {
                title: Some("Workspace A".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("workspace A session");
    let session_b = service
        .create_session(
            &workspace,
            Some(&directory_b),
            NewSession {
                title: Some("Workspace B".into()),
                ..NewSession::default()
            },
        )
        .await
        .expect("workspace B session");
    assert_eq!(session_a.directory, Some(directory_a.clone()));
    assert_eq!(session_b.directory, Some(directory_b.clone()));
    let listed = service.list_sessions().await.expect("session list");
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|record| {
        record.id.as_str() == "s-a" && record.directory.as_ref() == Some(&directory_a)
    }));
    assert!(listed.iter().any(|record| {
        record.id.as_str() == "s-b" && record.directory.as_ref() == Some(&directory_b)
    }));

    service
        .stop_harness(&workspace, Some(&directory_a))
        .await
        .expect("workspace A stops");
    assert!(stopped_a.load(Ordering::SeqCst));
    assert!(!stopped_b.load(Ordering::SeqCst));
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        1
    );
    service.shutdown().await.expect("service shuts down");
    assert!(stopped_b.load(Ordering::SeqCst));
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
}

#[tokio::test]
async fn concurrent_start_stop_and_shutdown_converge() {
    let directory = workspace_dir();
    let (registry, workspace, _shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(WORKSPACE, Arc::clone(&started), Arc::clone(&stopped))
                .scoped(directory.clone()),
        ))
        .expect("workspace fake registers");
    let events = service.subscribe();

    let (first, second) = tokio::join!(
        service.start_harness(&workspace, Some(&directory)),
        service.start_harness(&workspace, Some(&directory)),
    );
    first.expect("the first concurrent start");
    second.expect("the second concurrent start");
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .len(),
        1
    );
    let mut started_facts = 0;
    while let Ok(event) = events.try_recv() {
        if matches!(
            event,
            RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStarted { .. })
        ) {
            started_facts += 1;
        }
    }
    assert_eq!(
        started_facts, 1,
        "a duplicate concurrent start does not start a second instance"
    );

    let (stop, shutdown) = tokio::join!(
        service.stop_harness(&workspace, Some(&directory)),
        service.shutdown(),
    );
    stop.expect("the concurrent stop");
    shutdown.expect("the concurrent shutdown");
    assert!(stopped.load(Ordering::SeqCst));
    assert!(service.is_shutdown());
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running metadata")
            .is_empty()
    );
    service
        .shutdown()
        .await
        .expect("a completed shutdown is idempotent");
}

#[tokio::test]
async fn service_ownership_operations_promote_unmanaged_and_preserve_recorded_owners() {
    let directory = workspace_dir();
    let (registry, workspace, shared, _attached) = fake_registry();
    let service = RuntimeService::with_paths(registry, scratch_paths());
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                WORKSPACE,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .scoped(directory.clone())
            .seed_session(summary(
                "s-ext",
                "External chat",
                None,
                Some(&directory),
                false,
            )),
        ))
        .expect("workspace fake registers");
    service
        .register_instance(Box::new(
            FakeHarness::with_flags(
                SHARED,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .seed_session(summary("s-unmanaged", "Discovered", None, None, false)),
        ))
        .expect("shared fake registers");
    let events = service.subscribe();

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
    let unchanged = service
        .set_session_ownership(&workspace, &external.id, SessionOwnership::Runtime)
        .await
        .expect("external ownership lookup");
    assert_eq!(
        unchanged.ownership,
        SessionOwnership::External,
        "the runtime never claims an external session"
    );
    let still_external = service
        .create_session_with_ownership(
            &workspace,
            Some(&directory),
            NewSession {
                title: Some("External chat".into()),
                ..NewSession::default()
            },
            SessionOwnership::Runtime,
        )
        .await
        .expect("explicit create on the external session");
    assert_eq!(
        still_external.ownership,
        SessionOwnership::External,
        "an explicit runtime create preserves the external owner"
    );

    let refreshed = service
        .refresh_sessions(&shared, None)
        .await
        .expect("shared sessions refresh");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].ownership, SessionOwnership::Unmanaged);
    let promoted = service
        .set_session_ownership(&shared, &refreshed[0].id, SessionOwnership::Runtime)
        .await
        .expect("an unmanaged session can be claimed");
    assert_eq!(promoted.ownership, SessionOwnership::Runtime);
    let still_runtime = service
        .create_session_with_ownership(
            &shared,
            None,
            NewSession {
                title: Some("Discovered".into()),
                ..NewSession::default()
            },
            SessionOwnership::External,
        )
        .await
        .expect("explicit create on the runtime session");
    assert_eq!(
        still_runtime.ownership,
        SessionOwnership::Runtime,
        "a later create cannot downgrade a runtime-owned session"
    );
    let still_runtime = service
        .set_session_ownership(&shared, &refreshed[0].id, SessionOwnership::External)
        .await
        .expect("explicit external set on the runtime session");
    assert_eq!(
        still_runtime.ownership,
        SessionOwnership::Runtime,
        "setting external cannot downgrade a runtime-owned session"
    );
    let missing = service
        .set_session_ownership(
            &shared,
            &SessionId::new("s-missing"),
            SessionOwnership::Runtime,
        )
        .await
        .expect_err("an unknown session is refused");
    assert!(matches!(missing, ServiceError::UnknownSession { .. }));
    assert!(missing.to_string().starts_with("unknown:"));

    let promoted_event = wait_for(&events, |event| {
        matches!(
            event,
            RuntimeEvent::Session(SessionEvent::Updated(record))
                if record.id.as_str() == "s-unmanaged"
                    && record.ownership == SessionOwnership::Runtime
        )
    })
    .await;
    assert!(matches!(
        promoted_event,
        RuntimeEvent::Session(SessionEvent::Updated(_))
    ));
    service.shutdown().await.expect("service shuts down");
}

#[test]
fn runtime_sources_reference_no_gui_door_net_thread_or_cli_types() {
    fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).expect("read runtime sources") {
            let path = entry.expect("runtime source entry").path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let runtime = root.join("runtime");
    let mut files = Vec::new();
    rust_files(&runtime, &mut files);
    files.sort();
    assert!(!files.is_empty(), "the runtime module owns source files");
    assert!(
        files
            .iter()
            .any(|file| file.file_name().is_some_and(|name| name == "service.rs")),
        "the runtime service module exists"
    );

    let library = std::fs::read_to_string(root.join("lib.rs")).expect("read core lib.rs");
    assert!(
        library.contains("pub mod runtime;"),
        "the runtime module is exported from the core crate"
    );

    for file in files {
        let text = std::fs::read_to_string(&file).expect("read runtime source");
        for needle in [
            "gpui",
            "GPUI",
            "UiEvent",
            "NetCommand",
            "NetSender",
            "spawn_net_thread",
            "ipc",
            "IpcCommand",
            "crate::oc",
            "warp_flow",
            "warp-flow",
            "FlowEvent",
        ] {
            assert!(
                !text.contains(needle),
                "{} references forbidden GUI/door/legacy token {needle:?}",
                file.display()
            );
        }
    }
}

/// No legacy GUI-owned door or net thread survives anywhere in the core: not
/// the IPC module, not the old request/event channel types, not the old entry
/// points. The headless runtime + `door` module are the only transport.
#[test]
fn core_sources_have_no_legacy_gui_door_or_net_thread() {
    fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).expect("read core sources") {
            let path = entry.expect("core source entry").path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.join("src");
    assert!(
        !root.join("ipc.rs").exists(),
        "the legacy in-process GUI door module is deleted"
    );
    let library = std::fs::read_to_string(root.join("lib.rs")).expect("read core lib.rs");
    assert!(
        !library.contains("mod ipc"),
        "no ipc module is declared from lib.rs"
    );
    assert!(
        library.contains("pub mod door;") && library.contains("pub mod runtime;"),
        "the headless door + runtime are the exported transport"
    );

    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "the core owns source files");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read core source");
        for needle in [
            "NetCommand",
            "NetSender",
            "spawn_net_thread",
            "spawn_for_probe",
            "IpcCommand",
            "FIRST_RUN_ID",
            "net_loop",
            "net_main",
            "ApiRequest",
        ] {
            assert!(
                !text.contains(needle),
                "{} still references legacy GUI door/net token {needle:?}",
                file.display()
            );
        }
    }
}

/// A stub harness that owns a private tokio runtime, like the built-in
/// adapters. Dropping it from an async worker is forbidden by tokio, so the
/// service must release the stopped instance on a blocking worker.
struct PrivateRuntimeHarness {
    inner: FakeHarness,
    _runtime: tokio::runtime::Runtime,
}

impl PrivateRuntimeHarness {
    fn new(id: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("private runtime");
        Self {
            inner: FakeHarness::new(id),
            _runtime: runtime,
        }
    }
}

impl Harness for PrivateRuntimeHarness {
    fn id(&self) -> HarnessId {
        self.inner.id()
    }
    fn scope(&self) -> Option<PathBuf> {
        self.inner.scope()
    }
    fn health(&self) -> HarnessHealth {
        self.inner.health()
    }
    fn start(&mut self) -> Result<(), HarnessError> {
        self.inner.start()
    }
    fn stop(&mut self) -> Result<(), HarnessError> {
        self.inner.stop()
    }
    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError> {
        self.inner.providers()
    }
    fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
        self.inner.models()
    }
    fn agents(&mut self) -> Result<Vec<Agent>, HarnessError> {
        self.inner.agents()
    }
    fn commands(
        &mut self,
        session: Option<&SessionId>,
        _directory: Option<&std::path::Path>,
    ) -> Result<Vec<Command>, HarnessError> {
        self.inner.commands(session, _directory)
    }
    fn skills(
        &mut self,
        session: Option<&SessionId>,
        _directory: Option<&std::path::Path>,
    ) -> Result<Vec<Skill>, HarnessError> {
        self.inner.skills(session, _directory)
    }
    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
        self.inner.sessions()
    }
    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError> {
        self.inner.session(session)
    }
    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError> {
        self.inner.transcript(session)
    }
    fn observe_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        self.inner.observe_turn(session, request)
    }
    fn managed_child(&self) -> Option<HarnessReattach> {
        self.inner.managed_child()
    }
    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError> {
        self.inner.create_session(spec)
    }
    fn fork_session(
        &mut self,
        session: &SessionId,
        before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError> {
        self.inner.fork_session(session, before)
    }
    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError> {
        self.inner.rename_session(session, title)
    }
    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.delete_session(session)
    }
    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError> {
        self.inner.send_prompt(session, prompt)
    }
    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.interrupt(session)
    }
    fn compact(&mut self, session: &SessionId, model: Option<&str>) -> Result<(), HarnessError> {
        self.inner.compact(session, model)
    }
    fn run_command(
        &mut self,
        session: &SessionId,
        command: CommandRun,
    ) -> Result<(), HarnessError> {
        self.inner.run_command(session, command)
    }
    fn activate_skill(&mut self, session: &SessionId, skill: &str) -> Result<(), HarnessError> {
        self.inner.activate_skill(session, skill)
    }
    fn permissions(&mut self, session: &SessionId) -> Result<Vec<PermissionRequest>, HarnessError> {
        self.inner.permissions(session)
    }
    fn reply_permission(
        &mut self,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError> {
        self.inner.reply_permission(session, request, decision)
    }
    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError> {
        self.inner.forms(session)
    }
    fn reply_form(
        &mut self,
        session: &SessionId,
        form: &str,
        answer: FormAnswer,
    ) -> Result<(), HarnessError> {
        self.inner.reply_form(session, form, answer)
    }
    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError> {
        self.inner.diff(session)
    }
    fn find_files(&mut self, query: &str) -> Result<Vec<String>, HarnessError> {
        self.inner.find_files(query)
    }
    fn forget_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.forget_session(session)
    }
    fn inbox(&mut self, session: &SessionId) -> Result<Vec<InboxItem>, HarnessError> {
        self.inner.inbox(session)
    }
    fn update_inbox(
        &mut self,
        session: &SessionId,
        item: &str,
        delivery: InboxDelivery,
    ) -> Result<(), HarnessError> {
        self.inner.update_inbox(session, item, delivery)
    }
    fn cancel_inbox(&mut self, session: &SessionId, item: &str) -> Result<(), HarnessError> {
        self.inner.cancel_inbox(session, item)
    }
    fn stage_revert(&mut self, session: &SessionId, before: &str) -> Result<(), HarnessError> {
        self.inner.stage_revert(session, before)
    }
    fn commit_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.commit_revert(session)
    }
    fn clear_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.clear_revert(session)
    }
    fn run_shell(&mut self, session: &SessionId, command: &str) -> Result<(), HarnessError> {
        self.inner.run_shell(session, command)
    }
    fn background_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.inner.background_session(session)
    }
    fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError> {
        self.inner.mcp_servers()
    }
    fn add_mcp(&mut self, config: McpConfig) -> Result<(), HarnessError> {
        self.inner.add_mcp(config)
    }
    fn connect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.inner.connect_mcp(name)
    }
    fn disconnect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.inner.disconnect_mcp(name)
    }
    fn remove_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.inner.remove_mcp(name)
    }
    fn events(&self) -> Receiver<HarnessEvent> {
        self.inner.events()
    }
}

fn private_runtime_factory(_config: HarnessConfig) -> Box<dyn Harness> {
    Box::new(PrivateRuntimeHarness::new("private-runtime"))
}

#[test]
fn stop_harness_releases_a_private_runtime_adapter_off_an_async_worker() {
    let mut registry = HarnessRegistry::new();
    registry
        .register(descriptor(
            "private-runtime",
            "Private runtime",
            ConnectionKind::Managed,
            InstanceScope::App,
            HarnessCapabilities::OPENCODE_V1,
            private_runtime_factory,
        ))
        .expect("private runtime descriptor");
    let service = RuntimeService::with_paths(registry, scratch_paths());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    let harness = HarnessId::new("private-runtime");
    runtime
        .block_on(service.start_harness(&harness, None))
        .expect("private runtime harness starts");
    let stopped = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), service.stop_harness(&harness, None)).await
    });
    match stopped {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("stop_harness failed: {error}"),
        Err(_) => panic!("stop_harness hung or aborted while dropping the private runtime"),
    }
    let health = runtime
        .block_on(service.health(&harness, None))
        .expect("health after stop");
    assert_eq!(health.state, HealthState::Unavailable);
    runtime.block_on(service.shutdown()).expect("shutdown");
}
