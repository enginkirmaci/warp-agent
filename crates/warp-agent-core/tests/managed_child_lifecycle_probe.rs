//! B2/B6 service probe: a tracked managed child that exits is no longer
//! reported as a connected/running workspace, and the next on-demand call or
//! Start retires the dead adapter and spawns exactly one fresh healthy one.
//!
//! Uses the fake harness seam (no real opencode process): the first and third
//! factory instances carry a managed-child identity that cannot name a live
//! process, while the second and fourth are healthy.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessId,
    HarnessReattach, HarnessRegistry, HealthState, InstanceScope, ManagedChildIdentity,
};
use warp_agent_core::runtime::{RuntimePaths, RuntimeService};

static FACTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
static INSTANCE_IDS: AtomicUsize = AtomicUsize::new(0);

fn dead_identity() -> ManagedChildIdentity {
    ManagedChildIdentity {
        // No live process can have this pid on either supported platform, so
        // the verified-identity check reliably treats the child as exited
        // without spawning a real opencode server.
        pid: u32::MAX - 1,
        start_time: 42,
        argv: vec![
            "opencode".into(),
            "serve".into(),
            "--hostname".into(),
            "127.0.0.1".into(),
            "--port".into(),
            "1".into(),
        ],
        executable: Some("C:\\nonexistent\\opencode.exe".into()),
        cwd: None,
    }
}

fn factory(config: HarnessConfig) -> Box<dyn Harness> {
    let call = FACTORY_CALLS.fetch_add(1, Ordering::SeqCst);
    INSTANCE_IDS.fetch_add(1, Ordering::SeqCst);
    let mut fake = FakeHarness::new("opencode");
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    // Calls 0 and 2 start dead; calls 1 and 3 are healthy replacements.
    if call % 2 == 0 {
        fake = fake.with_managed_child(HarnessReattach {
            base_url: "http://127.0.0.1:1".into(),
            token: None,
            identity: dead_identity(),
        });
    }
    Box::new(fake)
}

fn registry() -> HarnessRegistry {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new("opencode"),
            label: "opencode",
            default_executable: "opencode",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(factory),
        })
        .expect("descriptor registers");
    registry
}

fn scratch_paths() -> RuntimePaths {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-managed-child-lifecycle-{}-{}",
        std::process::id(),
        INSTANCE_IDS.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    RuntimePaths::under(root)
}

#[tokio::test]
async fn exited_managed_child_is_hidden_then_respawned_once_on_demand_and_on_start() {
    let directory = PathBuf::from("managed-child-workspace");
    let harness = HarnessId::new("opencode");
    let service = RuntimeService::with_paths(registry(), scratch_paths());
    FACTORY_CALLS.store(0, Ordering::SeqCst);

    // First start installs an adapter whose managed child is already dead.
    let first = service
        .start_harness(&harness, Some(&directory))
        .await
        .expect("first start");
    assert_eq!(FACTORY_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(
        first.health.state,
        HealthState::Unavailable,
        "a dead managed child is not reported ready"
    );
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running list")
            .is_empty(),
        "status connected must drop when the only managed child exited"
    );
    assert_eq!(
        service
            .health(&harness, Some(&directory))
            .await
            .expect("health")
            .state,
        HealthState::Unavailable
    );
    assert_eq!(
        service
            .harness_metadata(&harness, Some(&directory))
            .await
            .expect("metadata")
            .health
            .state,
        HealthState::Unavailable
    );

    // The next on-demand call (the same ensure_started_key path a chat send
    // takes before commit_send) replaces the dead adapter with one fresh one.
    let models = service
        .models(&harness, Some(&directory))
        .await
        .expect("on-demand models");
    assert!(models.is_empty(), "fake model catalog is empty");
    assert_eq!(
        FACTORY_CALLS.load(Ordering::SeqCst),
        2,
        "exactly one replacement adapter was started"
    );
    let running = service.running_harnesses().await.expect("running");
    assert_eq!(running.len(), 1);
    assert_eq!(
        running[0].directory.as_deref(),
        Some(directory.as_path()),
        "the replacement serves the same workspace"
    );
    assert_eq!(running[0].health.state, HealthState::Ready);
    assert_eq!(
        service
            .health(&harness, Some(&directory))
            .await
            .expect("health")
            .state,
        HealthState::Ready
    );

    // A healthy instance is reused: repeated on-demand work and Start do not
    // spawn duplicates.
    service
        .models(&harness, Some(&directory))
        .await
        .expect("second models");
    service
        .start_harness(&harness, Some(&directory))
        .await
        .expect("start while healthy is a no-op");
    assert_eq!(
        FACTORY_CALLS.load(Ordering::SeqCst),
        2,
        "a live instance is never duplicated"
    );

    // Now exercise the explicit Start recovery path: stop the healthy one,
    // install another dead child (factory call 2), observe it as unavailable,
    // then Start once more to replace it with the single healthy call 3.
    service
        .stop_harness(&harness, Some(&directory))
        .await
        .expect("stop healthy");
    service
        .start_harness(&harness, Some(&directory))
        .await
        .expect("start dead fixture");
    assert_eq!(FACTORY_CALLS.load(Ordering::SeqCst), 3);
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running")
            .is_empty(),
        "the dead fixture is hidden before Start replaces it"
    );
    let restarted = service
        .start_harness(&harness, Some(&directory))
        .await
        .expect("Start recovers the dead child");
    assert_eq!(
        FACTORY_CALLS.load(Ordering::SeqCst),
        4,
        "Start spawned exactly one fresh replacement"
    );
    assert_eq!(restarted.health.state, HealthState::Ready);
    let running = service.running_harnesses().await.expect("running");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, harness);

    service.shutdown().await.expect("shutdown");
    assert!(
        service
            .running_harnesses()
            .await
            .expect("running after shutdown")
            .is_empty()
    );
}

/// Keep the unused-import lint quiet when the test is built on a target where
/// Arc is not otherwise referenced by helper expansion.
#[allow(dead_code)]
fn _arc_marker(_: Arc<()>) {}
