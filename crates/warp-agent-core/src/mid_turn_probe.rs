//! Windows mid-turn managed-child recovery probe (B6).
//!
//! Lives outside `runtime/` because the runtime sources deliberately never
//! name the child-process module; this integration test uses it only to
//! observe a real fake `opencode serve` process while driving the public
//! RuntimeService API.

#[cfg(windows)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use crate::harness::test_support::FakeHarness;
    use crate::harness::{
        ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor,
        HarnessEvent, HarnessId, HarnessReattach, HarnessRegistry, InstanceScope,
        ManagedChildIdentity, Prompt, SessionId, SessionState, SessionSummary,
    };
    use crate::runtime::{RunPromptRequest, RunState, RuntimePaths, RuntimeService};

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static FIXTURE_REATTACH: OnceLock<Mutex<Option<HarnessReattach>>> = OnceLock::new();
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn fixture_reattach() -> &'static Mutex<Option<HarnessReattach>> {
        FIXTURE_REATTACH.get_or_init(|| Mutex::new(None))
    }

    fn mid_turn_factory(config: HarnessConfig) -> Box<dyn Harness> {
        let call = CALLS.fetch_add(1, Ordering::SeqCst);
        let session = SessionId::new("ses-mid-turn");
        let directory = config.directory.clone();
        let mut fake = FakeHarness::new("opencode").seed_session(SessionSummary {
            id: session.clone(),
            title: "Mid-turn chat".into(),
            parent: None,
            directory: directory.clone(),
            updated_ms: 1,
            created_ms: 1,
            running: false,
            origin: None,
        });
        if let Some(directory) = directory {
            fake = fake.scoped(directory);
        }
        if call == 0 {
            let reattach = fixture_reattach()
                .lock()
                .expect("fixture identity lock")
                .clone()
                .expect("fixture identity installed before start");
            fake = fake
                .with_managed_child(reattach)
                .scripted(vec![HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                }]);
        } else {
            fake = fake.scripted(vec![
                HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                },
                HarnessEvent::SessionStatus {
                    session,
                    state: SessionState::Idle,
                },
            ]);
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
                factory: Some(mid_turn_factory),
            })
            .expect("descriptor registers");
        registry
    }

    fn node_runtime() -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("node.exe"))
                    .collect()
            })
            .unwrap_or_default();
        candidates.push(PathBuf::from(r"C:\Program Files\nodejs\node.exe"));
        candidates.into_iter().find(|candidate| candidate.is_file())
    }

    struct FixtureGuard {
        child: Option<std::process::Child>,
        root: PathBuf,
    }

    impl Drop for FixtureGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn mid_turn_dead_managed_child_settles_run_clears_session_and_followup_recovers() {
        let _serial = SERIAL.lock().await;
        let Some(node) = node_runtime() else {
            eprintln!("node runtime unavailable; skipping mid-turn Windows recovery probe");
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "warp-agent-service-midturn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch root");
        let script = root.join("opencode-service-midturn.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("fixture script");
        let port = crate::oc::find_free_port().expect("port");
        let child = std::process::Command::new(&node)
            .arg(&script)
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("fake managed child starts");
        let pid = child.id();
        let mut fixture = FixtureGuard {
            child: Some(child),
            root: root.clone(),
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        let identity = loop {
            if let Some(identity) = crate::oc::capture_managed_child_identity(pid) {
                break identity;
            }
            assert!(Instant::now() < deadline, "fixture child identity captured");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        *fixture_reattach().lock().expect("fixture identity lock") = Some(HarnessReattach {
            base_url: format!("http://127.0.0.1:{port}"),
            token: None,
            identity: identity.clone(),
        });
        CALLS.store(0, Ordering::SeqCst);

        let service =
            RuntimeService::with_paths(registry(), RuntimePaths::under(root.join("state")));
        let harness = HarnessId::new("opencode");
        let session = SessionId::new("ses-mid-turn");
        service
            .start_harness(&harness, Some(&root))
            .await
            .expect("first instance starts with the live fixture");
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        let listed = service
            .refresh_sessions(&harness, Some(&root))
            .await
            .expect("sessions indexed");
        assert!(listed.iter().any(|record| record.id == session));
        assert_eq!(
            service.running_harnesses().await.expect("running").len(),
            1,
            "live fixture child is connected"
        );

        let first = service
            .submit_prompt(RunPromptRequest::follow_up(
                harness.clone(),
                Some(root.clone()),
                session.clone(),
                Prompt {
                    text: "first turn".into(),
                    ..Prompt::default()
                },
            ))
            .await
            .expect("first prompt submitted");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let run = service.get_run(&first.id).await.expect("run record");
            let row = service
                .get_session(&harness, &session)
                .await
                .expect("session row");
            if run.state == RunState::Running && row.running {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "run reached Running and session marked running: run={:?} row.running={}",
                run.state,
                row.running
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Kill only the managed child mid-turn; the runtime is untouched.
        let _ = fixture.child.as_mut().expect("fixture child").kill();
        let _ = fixture.child.as_mut().expect("fixture child").wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::oc::managed_child_identity_is_current(&identity) {
            assert!(Instant::now() < deadline, "fixture child dead");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Any on-demand entry point (here models; a chat send takes the
        // same ensure_started_key path) must retire the dead adapter,
        // settle the active run, clear running rows, and respawn once.
        let _ = service
            .models(&harness, Some(&root))
            .await
            .expect("on-demand call after child death");
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "exactly one fresh instance was created"
        );
        let settled = service.get_run(&first.id).await.expect("settled run");
        assert_eq!(
            settled.state,
            RunState::Failed,
            "mid-turn child death settles the active run as failed"
        );
        assert!(
            settled
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("unavailable: harness opencode exited")),
            "the run error names the exited harness: {:?}",
            settled.error
        );
        let row = service
            .get_session(&harness, &session)
            .await
            .expect("session row after death");
        assert!(!row.running, "the persisted running flag is cleared");
        let running = service.running_harnesses().await.expect("running");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].health.state, crate::harness::HealthState::Ready);

        // The follow-up is accepted (not SessionBusy) and runs on the one
        // fresh instance to completion.
        let second = service
            .submit_prompt(RunPromptRequest::follow_up(
                harness.clone(),
                Some(root.clone()),
                session.clone(),
                Prompt {
                    text: "follow-up".into(),
                    ..Prompt::default()
                },
            ))
            .await
            .expect("follow-up is accepted after the dead child settled");
        let finished = service
            .wait_run(&second.id)
            .await
            .expect("follow-up settles");
        assert_eq!(finished.state, RunState::Completed);
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "the follow-up reused the single replacement server"
        );
        let _ = service.shutdown().await;
        *fixture_reattach().lock().expect("fixture identity lock") = None;
    }

    fn spawn_fixture(
        node: &std::path::Path,
        tag: &str,
    ) -> (FixtureGuard, ManagedChildIdentity, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-service-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch root");
        let script = root.join(format!("opencode-service-{tag}.js"));
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("fixture script");
        let port = crate::oc::find_free_port().expect("port");
        let child = std::process::Command::new(node)
            .arg(&script)
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("fake managed child starts");
        let pid = child.id();
        let fixture = FixtureGuard {
            child: Some(child),
            root: root.clone(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let identity = loop {
            if let Some(identity) = crate::oc::capture_managed_child_identity(pid) {
                break identity;
            }
            assert!(Instant::now() < deadline, "fixture child identity captured");
            std::thread::sleep(Duration::from_millis(20));
        };
        (fixture, identity, root)
    }

    /// Real GUI reopen regression: an IDLE child dies, status turns
    /// disconnected, and a brand-new follow-up submitted afterwards must not
    /// be settled by the old child's synthetic exit; it starts exactly one
    /// fresh instance, is sent once, and completes promptly.
    #[cfg(windows)]
    #[tokio::test]
    async fn idle_dead_child_new_followup_spawns_once_and_completes() {
        let _serial = SERIAL.lock().await;
        let Some(node) = node_runtime() else {
            eprintln!("node runtime unavailable; skipping idle Windows recovery probe");
            return;
        };
        let (mut fixture, identity, root) = spawn_fixture(&node, "idle-followup");
        let port = {
            let args: Vec<&str> = identity.argv.iter().map(String::as_str).collect();
            args.iter()
                .position(|arg| *arg == "--port")
                .and_then(|index| args.get(index + 1))
                .and_then(|port| port.parse::<u16>().ok())
                .expect("fixture argv carries its port")
        };
        *fixture_reattach().lock().expect("fixture identity lock") = Some(HarnessReattach {
            base_url: format!("http://127.0.0.1:{port}"),
            token: None,
            identity: identity.clone(),
        });
        CALLS.store(0, Ordering::SeqCst);
        let service =
            RuntimeService::with_paths(registry(), RuntimePaths::under(root.join("state")));
        let harness = HarnessId::new("opencode");
        let session = SessionId::new("ses-mid-turn");
        service
            .start_harness(&harness, Some(&root))
            .await
            .expect("first instance starts with live idle fixture");
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        let listed = service
            .refresh_sessions(&harness, Some(&root))
            .await
            .expect("sessions indexed");
        assert!(listed.iter().any(|record| record.id == session));
        assert_eq!(
            service.running_harnesses().await.expect("running").len(),
            1,
            "live idle fixture child is connected"
        );

        // Kill only the idle child; the runtime and session stay alive.
        let _ = fixture.child.as_mut().expect("fixture child").kill();
        let _ = fixture.child.as_mut().expect("fixture child").wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::oc::managed_child_identity_is_current(&identity) {
            assert!(Instant::now() < deadline, "fixture child dead");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            service
                .running_harnesses()
                .await
                .expect("running")
                .is_empty(),
            "status is disconnected before the follow-up"
        );
        assert_eq!(
            service
                .health(&harness, Some(&root))
                .await
                .expect("health")
                .state,
            crate::harness::HealthState::Unavailable
        );

        let started = Instant::now();
        let submitted = service
            .submit_prompt(RunPromptRequest::follow_up(
                harness.clone(),
                Some(root.clone()),
                session.clone(),
                Prompt {
                    text: "brand-new follow-up after idle death".into(),
                    ..Prompt::default()
                },
            ))
            .await
            .expect("brand-new follow-up accepted");
        let finished =
            tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
                .await
                .expect("fresh spawn and send complete promptly")
                .expect("run settles");
        let elapsed = started.elapsed();
        assert_eq!(finished.state, RunState::Completed);
        assert!(
            finished.error.is_none(),
            "brand-new follow-up must not be settled by the old child's exit: {:?}",
            finished.error
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "respawn was prompt: {elapsed:?}"
        );
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "exactly one fresh instance was spawned for the follow-up"
        );
        let running = service.running_harnesses().await.expect("running");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].health.state, crate::harness::HealthState::Ready);
        let row = service
            .get_session(&harness, &session)
            .await
            .expect("session row");
        assert!(
            !row.running,
            "session is idle after the follow-up completed"
        );
        let runs = service.list_runs().await.expect("runs");
        assert!(
            runs.iter().all(|run| run.state != RunState::Failed),
            "no run was falsely settled as exited: {runs:?}"
        );
        let _ = service.shutdown().await;
        *fixture_reattach().lock().expect("fixture identity lock") = None;
    }
}
