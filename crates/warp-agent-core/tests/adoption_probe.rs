//! T11 probe: verified managed-child adoption, reaper handoff, adapter-neutral
//! reattach, clean-stop preservation and private child state.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_channel::Sender;
use serde_json::Value;

use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent,
    HarnessId, HarnessReattach, HarnessRegistry, InstanceScope, LaunchSpec, ManagedChildIdentity,
    MessageRole, MessageSnapshot, PartPayload, PartSnapshot, Prompt, SessionId, SessionState,
    SessionSummary, TurnObservation,
};
use warp_agent_core::runtime::{
    RunPromptRequest, RunRecord, RunState, RuntimePaths, RuntimeService,
};

const HARNESS: &str = "opencode";

#[derive(Clone, Default)]
struct Fixture {
    managed_attachment: Option<HarnessReattach>,
    reattach_health: bool,
    observation: Option<TurnObservation>,
    session: String,
    directory: PathBuf,
    started: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    sender: Option<Sender<HarnessEvent>>,
}

static FIXTURE: OnceLock<Mutex<Fixture>> = OnceLock::new();
static TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn fixture_slot() -> &'static Mutex<Fixture> {
    FIXTURE.get_or_init(|| Mutex::new(Fixture::default()))
}

fn test_lock() -> &'static tokio::sync::Mutex<()> {
    TEST_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn reset_fixture(
    directory: &Path,
    session: &str,
    managed_attachment: Option<HarnessReattach>,
    reattach_health: bool,
    observation: Option<TurnObservation>,
) {
    let mut fixture = fixture_slot().lock().expect("fixture");
    *fixture = Fixture {
        managed_attachment,
        reattach_health,
        observation,
        session: session.to_string(),
        directory: directory.to_path_buf(),
        started: Arc::new(AtomicBool::new(false)),
        stopped: Arc::new(AtomicBool::new(false)),
        prompt_calls: Arc::new(Mutex::new(Vec::new())),
        sender: None,
    };
}

fn fixture_started() -> bool {
    fixture_slot()
        .lock()
        .expect("fixture")
        .started
        .load(Ordering::SeqCst)
}

fn fixture_stopped() -> bool {
    fixture_slot()
        .lock()
        .expect("fixture")
        .stopped
        .load(Ordering::SeqCst)
}

fn fixture_prompts() -> Vec<(SessionId, Prompt)> {
    fixture_slot()
        .lock()
        .expect("fixture")
        .prompt_calls
        .lock()
        .expect("prompts")
        .clone()
}

fn fixture_sender() -> Option<Sender<HarnessEvent>> {
    fixture_slot().lock().expect("fixture").sender.clone()
}

fn factory(config: HarnessConfig) -> Box<dyn Harness> {
    let (managed_attachment, reattach_health, observation, session, directory, started, stopped) = {
        let fixture = fixture_slot().lock().expect("fixture");
        (
            fixture.managed_attachment.clone(),
            fixture.reattach_health,
            fixture.observation.clone(),
            fixture.session.clone(),
            fixture.directory.clone(),
            Arc::clone(&fixture.started),
            Arc::clone(&fixture.stopped),
        )
    };
    let scoped = config.directory.clone().unwrap_or(directory);
    let mut fake = FakeHarness::with_flags(HARNESS, started, stopped)
        .scoped(scoped.clone())
        .seed_session(summary(&session, &scoped));
    if let Some(reattach) = config.reattach.clone() {
        fake = fake
            .with_managed_child(reattach)
            .with_reattach_health(reattach_health);
    } else if let Some(attachment) = managed_attachment {
        fake = fake.with_managed_child(attachment);
    }
    if let Some(observation) = observation {
        fake = fake.with_turn_observation(observation);
    }
    let calls = Arc::clone(&fake.prompt_calls);
    let sender = fake.event_sender();
    {
        let mut fixture = fixture_slot().lock().expect("fixture");
        fixture.prompt_calls = calls;
        fixture.sender = Some(sender);
    }
    Box::new(fake)
}

fn fake_args(_port: u16) -> Vec<String> {
    Vec::new()
}

fn fake_env() -> Vec<(&'static str, &'static str)> {
    Vec::new()
}

fn registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(HARNESS),
            label: "Fake adopted harness",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: Some(LaunchSpec {
                args: fake_args,
                env: fake_env,
                timeout: Duration::from_millis(50),
                auth_timeout: Duration::ZERO,
                timeout_message: "fake managed child did not start",
            }),
            factory: Some(factory),
        })
        .expect("descriptor registers");
    (registry, HarnessId::new(HARNESS))
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-adoption-{}-{tag}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Adoption chat".into(),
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

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition within timeout");
}

async fn wait_prompt_count(count: usize) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if fixture_prompts().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("prompt recorded");
}

async fn wait_accepted(service: &RuntimeService, run: &warp_agent_core::runtime::RunId) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if service.get_run(run).await.expect("run").accepted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("run accepted");
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("document reads")).expect("json")
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("json serializes"),
    )
    .expect("document writes");
}

fn runtime_children(paths: &RuntimePaths) -> Vec<Value> {
    read_json(&paths.runtime_state_file)
        .get("children")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

async fn wait_child_record(paths: &RuntimePaths) {
    wait_until(|| runtime_children(paths).len() == 1).await;
}

fn edit_child_record(paths: &RuntimePaths, edit: impl FnOnce(&mut Value)) {
    let mut value = read_json(&paths.runtime_state_file);
    let child = &mut value["children"][0];
    edit(child);
    write_json(&paths.runtime_state_file, &value);
}

// ---- fake managed child process (Linux process identity/reaper tests) ----

#[cfg(target_os = "linux")]
struct FakeChild {
    pid: u32,
    directory: PathBuf,
    identity: ManagedChildIdentity,
    port: u16,
    process: Option<std::process::Child>,
}

#[cfg(target_os = "linux")]
impl Drop for FakeChild {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
        // SAFETY: test cleanup for a pid this test spawned; ignore ESRCH.
        unsafe {
            libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(target_os = "linux")]
fn fake_child_identity(pid: u32) -> Option<ManagedChildIdentity> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = &stat[stat.rfind(')')? + 1..];
    let start_time = after_comm.split_whitespace().nth(19)?.parse().ok()?;
    let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()?
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    Some(ManagedChildIdentity {
        pid,
        start_time,
        argv,
        executable,
        cwd,
    })
}

#[cfg(target_os = "linux")]
fn spawn_fake_child(root: &Path) -> FakeChild {
    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        node_available,
        "the adoption process probe requires the node runtime to build its fake managed child"
    );
    let directory = root.join("workspace");
    std::fs::create_dir_all(&directory).expect("workspace directory");
    let script = directory.join("opencode-fake.js");
    std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("fake script");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("free port");
    let port = listener.local_addr().expect("local address").port();
    drop(listener);
    let port_text = port.to_string();
    let process = std::process::Command::new("node")
        .args([
            script.to_string_lossy().as_ref(),
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            &port_text,
        ])
        .current_dir(&directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("fake managed child starts");
    let pid = process.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(identity) = fake_child_identity(pid)
            && identity
                .argv
                .first()
                .is_some_and(|arg| arg == "node" || arg.ends_with("/node"))
            && identity
                .argv
                .get(1)
                .is_some_and(|arg| arg == &script.to_string_lossy())
            && identity.argv.get(2).is_some_and(|arg| arg == "serve")
            && identity.cwd.as_deref() == Some(directory.to_string_lossy().as_ref())
        {
            return FakeChild {
                pid,
                directory,
                identity,
                port,
                process: Some(process),
            };
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fake managed child identity captured"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn child_alive(child: &FakeChild) -> bool {
    std::fs::read(format!("/proc/{}/cmdline", child.pid))
        .ok()
        .is_some_and(|cmdline| String::from_utf8_lossy(&cmdline).contains("opencode-fake.js"))
}

#[cfg(target_os = "linux")]
struct Setup {
    paths: RuntimePaths,
    directory: PathBuf,
    workspace: HarnessId,
    session: SessionId,
    run: RunRecord,
    child: FakeChild,
}

#[cfg(target_os = "linux")]
async fn setup_active_run(tag: &str) -> Setup {
    let (setup, service) = setup_active_service(tag).await;
    drop(service);
    setup
}

#[cfg(target_os = "linux")]
async fn setup_active_service(tag: &str) -> (Setup, RuntimeService) {
    let root = scratch(tag);
    let child = spawn_fake_child(&root);
    let directory = child.directory.clone();
    let paths = RuntimePaths::under(&root);
    let session = SessionId::new("s-run");
    let attachment = HarnessReattach {
        base_url: format!("http://127.0.0.1:{}", child.port),
        identity: child.identity.clone(),
    };
    reset_fixture(&directory, "s-run", Some(attachment), true, None);
    let (registry, workspace) = registry();
    let service = RuntimeService::with_paths(registry, paths.clone());
    service
        .start_harness(&workspace, Some(&directory))
        .await
        .expect("normal managed harness starts");
    wait_child_record(&paths).await;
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
                prompt("original prompt"),
            )
            .with_idempotency_key(format!("key-{tag}")),
        )
        .await
        .expect("run accepted");
    wait_prompt_count(1).await;
    fixture_sender()
        .expect("event sender")
        .try_send(HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Busy,
        })
        .expect("busy sends");
    wait_accepted(&service, &submitted.id).await;
    let run = service.get_run(&submitted.id).await.expect("run");
    (
        Setup {
            paths,
            directory,
            workspace,
            session,
            run,
            child,
        },
        service,
    )
}

#[cfg(target_os = "linux")]
async fn fresh_service(paths: &RuntimePaths) -> (RuntimeService, HarnessId) {
    let (registry, workspace) = registry();
    (
        RuntimeService::with_paths(registry, paths.clone()),
        workspace,
    )
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn matched_child_is_adopted_kept_by_reaper_and_followed_without_prompt() {
    let _guard = test_lock().lock().await;
    let setup = setup_active_run("matched").await;
    // The persisted child record lives in private 0600 runtime.json.
    let text = std::fs::read_to_string(&setup.paths.runtime_state_file).expect("runtime state");
    assert!(text.contains("\"reattach\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&setup.paths.runtime_state_file)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "child identity file is private");
    }
    reset_fixture(
        &setup.directory,
        "s-run",
        None,
        true,
        Some(TurnObservation::active()),
    );
    let (fresh, _) = fresh_service(&setup.paths).await;
    let report = fresh
        .adopt_and_reap_managed_children()
        .await
        .expect("combined adopt-and-reap handoff");
    assert_eq!(report.adopted.len(), 1, "{report:?}");
    assert!(report.rejected.is_empty(), "{report:?}");
    assert_eq!(report.adopted[0].identity, setup.child.identity);
    assert!(child_alive(&setup.child), "the verified child is alive");
    assert!(
        child_alive(&setup.child),
        "the live-parent guard keeps the verified child out of the stale sweep"
    );
    assert_eq!(fresh.running_harnesses().await.expect("running").len(), 1);
    // Recovery uses the adopted instance: Active observation reattaches with
    // no prompt, then the adopted event stream drives the turn to completion.
    fresh.recover().await.expect("recover");
    let attached = fresh.get_run(&setup.run.id).await.expect("run");
    assert_eq!(attached.state, RunState::Running);
    assert!(
        fixture_prompts().is_empty(),
        "reattach never sends a prompt"
    );
    let sender = fixture_sender().expect("sender");
    for event in [
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        },
        HarnessEvent::MessageSnapshot {
            message: message("m-adopt", "s-run", MessageRole::Assistant),
        },
        HarnessEvent::PartSnapshot {
            part: text_part("p-adopt", "s-run", "m-adopt", "adopted reply"),
        },
        HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Idle,
        },
    ] {
        sender.try_send(event).expect("event sends");
    }
    let terminal = tokio::time::timeout(Duration::from_secs(5), fresh.wait_run(&setup.run.id))
        .await
        .expect("adopted turn completes")
        .expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("adopted reply"));
    assert!(fixture_prompts().is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn wrong_health_child_is_not_adopted_and_its_record_is_pruned_for_the_sweep() {
    let _guard = test_lock().lock().await;
    let setup = setup_active_run("wrong-health").await;
    reset_fixture(
        &setup.directory,
        "s-run",
        None,
        false,
        Some(TurnObservation::active()),
    );
    let (fresh, _) = fresh_service(&setup.paths).await;
    let report = fresh.adopt_managed_children().await.expect("adopt");
    assert!(report.adopted.is_empty(), "{report:?}");
    assert_eq!(report.rejected.len(), 1, "{report:?}");
    assert!(
        report.rejected[0].reason.contains("health"),
        "{:?}",
        report.rejected
    );
    assert!(
        fresh.running_harnesses().await.expect("running").is_empty(),
        "an unhealthy child is not attached"
    );
    report.reap_remainder();
    assert!(
        child_alive(&setup.child),
        "the exact-shape sweep respects the child's live parent"
    );
    assert!(runtime_children(&setup.paths).is_empty());
}

/// A desktop session reparents orphans to its own subreaper, never to init, so
/// the argv sweep alone left them running. The record names the exact process.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_recorded_child_that_is_not_adopted_is_stopped_whatever_its_parent() {
    let _guard = test_lock().lock().await;
    for (variant, stopped) in [("unhealthy", true), ("another-process", false)] {
        let setup = setup_active_run(&format!("recorded-{variant}")).await;
        if !stopped {
            edit_child_record(&setup.paths, |child| {
                let start = child["reattach"]["identity"]["start_time"]
                    .as_u64()
                    .expect("start time");
                child["reattach"]["identity"]["start_time"] = (start + 1).into();
            });
        }
        reset_fixture(
            &setup.directory,
            "s-run",
            None,
            false,
            Some(TurnObservation::active()),
        );
        let (fresh, _) = fresh_service(&setup.paths).await;
        let report = fresh
            .adopt_and_reap_managed_children()
            .await
            .expect("adopt and reap");
        assert!(report.adopted.is_empty(), "{variant}: {report:?}");
        assert_eq!(!child_alive(&setup.child), stopped, "{variant}");
        assert!(runtime_children(&setup.paths).is_empty());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn wrong_identity_endpoint_or_workspace_association_is_not_adopted() {
    let _guard = test_lock().lock().await;
    for variant in ["start-time", "workspace", "argv", "exe", "pid", "endpoint"] {
        let setup = setup_active_run(&format!("wrong-{variant}")).await;
        edit_child_record(&setup.paths, |child| match variant {
            "start-time" => {
                let start = child["reattach"]["identity"]["start_time"]
                    .as_u64()
                    .expect("start time");
                child["reattach"]["identity"]["start_time"] = (start + 1).into();
            }
            "workspace" => {
                child["reattach"]["identity"]["cwd"] = "/tmp/not-the-workspace".into();
            }
            "argv" => {
                child["reattach"]["identity"]["argv"][1] = "/tmp/other-opencode.js".into();
            }
            "exe" => {
                child["reattach"]["identity"]["executable"] = "/nonexistent/opencode".into();
            }
            "pid" => {
                child["reattach"]["identity"]["pid"] = (u32::MAX - 1).into();
            }
            "endpoint" => {
                child["reattach"]["base_url"] = "http://127.0.0.1:1".into();
            }
            _ => unreachable!(),
        });
        reset_fixture(
            &setup.directory,
            "s-run",
            None,
            true,
            Some(TurnObservation::active()),
        );
        let (fresh, _) = fresh_service(&setup.paths).await;
        let report = fresh.adopt_managed_children().await.expect("adopt");
        assert!(report.adopted.is_empty(), "{variant}: {report:?}");
        assert_eq!(report.rejected.len(), 1, "{variant}: {report:?}");
        assert!(
            !report.rejected[0].reason.is_empty(),
            "{variant}: a named rejection reason"
        );
        report.reap_remainder();
        assert!(
            child_alive(&setup.child),
            "{variant}: the live-parent guard leaves the child for its owner"
        );
        assert!(runtime_children(&setup.paths).is_empty());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn client_runs_and_external_sessions_are_untouched_by_adoption_and_recovery() {
    let _guard = test_lock().lock().await;
    let setup = setup_active_run("untouched").await;
    // Turn the active run into a client-owned run on an external session.
    let run_file = setup
        .paths
        .runs_dir
        .join(format!("{}.json", setup.run.id.as_str()));
    let mut run_doc = read_json(&run_file);
    run_doc["owner"] = "client".into();
    write_json(&run_file, &run_doc);
    let mut state_doc = read_json(&setup.paths.runtime_state_file);
    if let Some(session) = state_doc["sessions"]
        .as_array_mut()
        .and_then(|sessions| sessions.first_mut())
    {
        session["ownership"] = "external".into();
    }
    write_json(&setup.paths.runtime_state_file, &state_doc);

    reset_fixture(
        &setup.directory,
        "s-run",
        None,
        true,
        Some(TurnObservation::active()),
    );
    let (fresh, _) = fresh_service(&setup.paths).await;
    let run_before = fresh.get_run(&setup.run.id).await.expect("run");
    assert_eq!(
        run_before.owner,
        warp_agent_core::runtime::RunOwnership::Client
    );
    let session_before = fresh
        .get_session(&setup.workspace, &setup.session)
        .await
        .expect("session");
    assert_eq!(
        session_before.ownership,
        warp_agent_core::runtime::SessionOwnership::External
    );
    let report = fresh.adopt_managed_children().await.expect("adopt");
    assert!(report.adopted.is_empty(), "{report:?}");
    assert!(report.rejected.is_empty(), "{report:?}");
    assert!(
        fresh.running_harnesses().await.expect("running").is_empty(),
        "no managed child is adopted for a client run"
    );
    report.reap_remainder();
    assert!(
        child_alive(&setup.child),
        "the live-parent guard leaves non-adopted children for their owner"
    );
    assert!(runtime_children(&setup.paths).is_empty());

    fresh.recover().await.expect("recover");
    let run_after = fresh.get_run(&setup.run.id).await.expect("run");
    assert_eq!(
        run_after, run_before,
        "adoption/recovery never rewrite a client-owned run"
    );
    let session_after = fresh
        .get_session(&setup.workspace, &setup.session)
        .await
        .expect("session");
    assert_eq!(
        session_after, session_before,
        "adoption/recovery never claim or alter an external session"
    );
    assert!(fixture_prompts().is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn completed_observation_after_adoption_settles_without_a_prompt() {
    let _guard = test_lock().lock().await;
    let setup = setup_active_run("adopted-completed").await;
    reset_fixture(
        &setup.directory,
        "s-run",
        None,
        true,
        Some(TurnObservation::completed("adopted answer")),
    );
    let (fresh, _) = fresh_service(&setup.paths).await;
    let report = fresh
        .adopt_and_reap_managed_children()
        .await
        .expect("adopt and reap");
    assert_eq!(report.adopted.len(), 1, "{report:?}");
    assert!(child_alive(&setup.child));
    fresh
        .recover()
        .await
        .expect("recover adopted completed turn");
    let terminal = fresh.get_run(&setup.run.id).await.expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("adopted answer"));
    assert!(
        fixture_prompts().is_empty(),
        "completed observation after adoption never sends a prompt"
    );
    let durable = read_json(
        &setup
            .paths
            .runs_dir
            .join(format!("{}.json", setup.run.id.as_str())),
    );
    assert_eq!(durable["state"], "completed");
    assert_eq!(durable["result"], "adopted answer");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn harness_exit_clears_the_persisted_child_record() {
    let _guard = test_lock().lock().await;
    let (setup, service) = setup_active_service("exit-clear").await;
    assert_eq!(runtime_children(&setup.paths).len(), 1);
    fixture_sender()
        .expect("sender")
        .try_send(HarnessEvent::Exited)
        .expect("exit event");
    wait_until(|| runtime_children(&setup.paths).is_empty()).await;
    let failed = tokio::time::timeout(Duration::from_secs(5), service.wait_run(&setup.run.id))
        .await
        .expect("harness exit settles the run")
        .expect("run");
    assert_eq!(failed.state, RunState::Failed);
    service.shutdown().await.expect("service shuts down");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn clean_shutdown_stops_children_and_preserves_recoverable_runs() {
    let _guard = test_lock().lock().await;
    let (setup, service) = setup_active_service("clean-stop").await;
    assert!(fixture_started());
    let state_before = read_json(
        &setup
            .paths
            .runs_dir
            .join(format!("{}.json", setup.run.id.as_str())),
    );
    service.shutdown().await.expect("clean shutdown");
    assert!(service.is_shutdown());
    assert!(fixture_stopped(), "clean stop stops the managed instance");
    assert!(runtime_children(&setup.paths).is_empty());
    assert_eq!(state_before["state"], "running");
    assert_eq!(
        read_json(
            &setup
                .paths
                .runs_dir
                .join(format!("{}.json", setup.run.id.as_str()))
        )["state"],
        "running",
        "a clean shutdown preserves the recoverable run state"
    );
    assert_eq!(
        read_json(
            &setup
                .paths
                .runs_dir
                .join(format!("{}.json", setup.run.id.as_str()))
        )["sent"],
        true,
        "progress/send facts survive a clean stop"
    );

    // Fresh runtime after clean stop loads the preserved active run and can
    // reattach it with no prompt.
    reset_fixture(
        &setup.directory,
        "s-run",
        None,
        true,
        Some(TurnObservation::active()),
    );
    let (fresh, _) = fresh_service(&setup.paths).await;
    let before = fresh.get_run(&setup.run.id).await.expect("run");
    assert_eq!(before.state, RunState::Running);
    let recovery = fresh.recover().await.expect("recover after clean stop");
    let _ = recovery;
    assert_eq!(
        fresh.get_run(&setup.run.id).await.expect("run").state,
        RunState::Running
    );
    assert!(
        fixture_prompts().is_empty(),
        "reattach never sends a prompt"
    );
    let sender = fixture_sender().expect("sender");
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Busy,
        })
        .expect("busy");
    sender
        .try_send(HarnessEvent::MessageSnapshot {
            message: message("m-after-stop", "s-run", MessageRole::Assistant),
        })
        .expect("message");
    sender
        .try_send(HarnessEvent::PartSnapshot {
            part: text_part(
                "p-after-stop",
                "s-run",
                "m-after-stop",
                "recovered after stop",
            ),
        })
        .expect("part");
    sender
        .try_send(HarnessEvent::SessionStatus {
            session: setup.session.clone(),
            state: SessionState::Idle,
        })
        .expect("idle");
    let terminal = tokio::time::timeout(Duration::from_secs(5), fresh.wait_run(&setup.run.id))
        .await
        .expect("clean-stop recovery completes")
        .expect("run");
    assert_eq!(terminal.state, RunState::Completed);
    assert_eq!(terminal.result.as_deref(), Some("recovered after stop"));
    assert!(fixture_prompts().is_empty());
}
