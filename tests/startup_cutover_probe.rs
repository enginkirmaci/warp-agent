//! T22 startup: the shared companion resolver/ensure helper, clear named
//! failures without an embedded fallback, and a real cold start attaching the
//! registered CLI.

mod client_support;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use warp_agent::startup::{self, StartupError, StartupOutcome};

static HOME_LOCK: Mutex<()> = Mutex::new(());

struct HomeGuard {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
    old_reap: Option<OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!(
            "warp-agent-startup-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        let old_reap = std::env::var_os("WARP_AGENT_DISABLE_REAP");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
            std::env::set_var("WARP_AGENT_DISABLE_REAP", "1");
        }
        Self {
            home,
            old_home,
            old_profile,
            old_reap,
        }
    }

    fn agent_dir(&self) -> PathBuf {
        self.home.join(".warp").join("agent")
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.old_profile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
            match &self.old_reap {
                Some(value) => std::env::set_var("WARP_AGENT_DISABLE_REAP", value),
                None => std::env::remove_var("WARP_AGENT_DISABLE_REAP"),
            }
        }
        // Best effort: stop a host a failed cold-start test may have left.
        let agent_dir = self.home.join(".warp").join("agent");
        if let Ok(mut client) =
            warp_agent_core::client::DoorClient::connect_in(&agent_dir, Duration::from_millis(500))
        {
            let _ = client.shutdown(Duration::from_millis(500));
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn lock_home() -> std::sync::MutexGuard<'static, ()> {
    HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn missing_companion_is_a_named_error_with_no_endpoint_or_fallback() {
    let _lock = lock_home();
    let home = HomeGuard::new("missing");
    let agent_dir = home.agent_dir();
    let registry = home.home.join(".warp").join("apps.json");
    // Probe-only/no fallback: the missing registered companion is reported
    // without creating an endpoint, spawning a host or falling back to PATH.
    let error = match startup::prepare_in(&agent_dir, &registry, &[], Duration::from_secs(2)) {
        Err(error) => error,
        Ok(_) => panic!("a missing companion must not attach or open a window"),
    };
    assert_eq!(error, StartupError::MissingCompanion);
    assert_eq!(error.name(), "missing-companion");
    assert!(format!("{error}").contains("warp-agent-cli is missing"));
    assert!(!agent_dir.join("ipc.port").exists());
    assert!(!agent_dir.join("ipc.token").exists());
}

#[test]
fn old_v3_owner_is_refused_without_killing_or_spawning() {
    let _lock = lock_home();
    let home = HomeGuard::new("old-owner");
    let agent_dir = home.agent_dir();
    let door = client_support::FakeDoor::start(&agent_dir);
    door.set_ping(3, "warp-agent");
    let registry = home.home.join(".warp").join("apps.json");
    let error = match startup::prepare_in(&agent_dir, &registry, &[], Duration::from_secs(2)) {
        Err(error) => error,
        Ok(_) => panic!("an old v3 owner must not be replaced"),
    };
    assert_eq!(error, StartupError::OldOwner { version: Some(3) });
    assert_eq!(error.name(), "old-owner");
    assert!(format!("{error}").contains("protocol 3"));
    assert_eq!(door.request_count("gui-attach"), 0, "no attach attempt");
    let deadline = Instant::now() + Duration::from_secs(2);
    while door.connection_count() != 0 {
        assert!(
            Instant::now() < deadline,
            "no live connection is left after the v3 refusal"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // The old owner is not killed: its endpoint is still published.
    assert!(agent_dir.join("ipc.port").is_file());
}

#[test]
fn cold_start_ensures_attaches_and_second_launch_focuses_without_a_window() {
    let _lock = lock_home();
    let home = HomeGuard::new("cold-start");
    let agent_dir = home.agent_dir();
    let registry = home.home.join(".warp").join("apps.json");
    std::fs::create_dir_all(registry.parent().unwrap()).expect("registry folder");
    let gui_bin = env!("CARGO_BIN_EXE_warp-agent");
    let cli_bin = PathBuf::from(gui_bin).with_file_name(if cfg!(windows) {
        "warp-agent-cli.exe"
    } else {
        "warp-agent-cli"
    });
    if !cli_bin.is_file() {
        // The package's bins are built for integration tests; if a stripped
        // environment omitted the companion, do not pretend it ran.
        panic!("expected built companion at {}", cli_bin.display());
    }
    std::fs::write(
        &registry,
        serde_json::json!({
            "schema_version": 1,
            "apps": {"warp-agent": gui_bin}
        })
        .to_string(),
    )
    .expect("write registry");
    let deadline = Duration::from_secs(15);

    let startup::AttachedGui {
        runtime: first_runtime,
        sender: first_sender,
        events: first_events,
    } = match startup::prepare_in(&agent_dir, &registry, &[], deadline) {
        Ok(StartupOutcome::Attached(gui)) => gui,
        Ok(StartupOutcome::SecondInstance { .. }) => panic!("first cold start attached"),
        Err(error) => panic!("cold start failed: {error}"),
    };
    assert!(
        agent_dir.join("ipc.port").is_file(),
        "ensure started the CLI"
    );
    assert!(agent_dir.join("ipc.token").is_file());
    let launch_folder = home.home.join("forwarded-folder");
    std::fs::create_dir_all(&launch_folder).expect("launch folder");
    let launch_folder_text = launch_folder.to_string_lossy().to_string();
    // A simulated attached GUI answers the forwarded open-workspace call.
    let handler_sender = first_sender.clone();
    let handler_folder = launch_folder_text.clone();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let handler = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut focus = false;
        let mut forwarded = 0usize;
        while Instant::now() < deadline && !(focus && forwarded > 0) {
            while let Ok(event) = first_events.try_recv() {
                match event {
                    warp_agent::client::ClientEvent::Focus { .. } => focus = true,
                    warp_agent::client::ClientEvent::GuiCall {
                        correlation,
                        command,
                        params,
                        ..
                    } if command == "open-workspace" => {
                        if params.get("path").and_then(|v| v.as_str())
                            == Some(handler_folder.as_str())
                        {
                            forwarded += 1;
                        }
                        let reply = handler_sender.gui_reply(
                            &correlation,
                            Ok(serde_json::json!({"workspace": handler_folder})),
                        );
                        let _ = reply.recv_blocking();
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = seen_tx.send((focus, forwarded));
    });

    // A second launch must not open a window: it gets gui-already-attached,
    // the first GUI receives focus, and its launch folder is forwarded as an
    // actual open-workspace gui-call that the first GUI answers.
    let second = startup::prepare_in(&agent_dir, &registry, &[launch_folder_text], deadline)
        .expect("second launch returns");
    match second {
        StartupOutcome::SecondInstance { forwarded } => assert_eq!(forwarded, 1),
        StartupOutcome::Attached(_) => panic!("second launch must not attach"),
    }
    let (saw_focus, saw_forwarded) = seen_rx
        .recv_timeout(Duration::from_secs(8))
        .expect("attached GUI handled the forwarded folder");
    let _ = handler.join();
    assert!(
        saw_focus,
        "the live GUI receives the second-launch focus push"
    );
    assert_eq!(
        saw_forwarded, 1,
        "the launch folder reached the GUI as open-workspace"
    );

    // Stop the CLI host explicitly for cleanup; the GUI runtime detaches.
    let mut host = warp_agent_core::client::DoorClient::connect_in(&agent_dir, deadline)
        .expect("host still attached after second launch");
    let _ = host.shutdown(deadline);
    drop(first_sender);
    drop(first_runtime);
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while agent_dir.join("ipc.port").exists() {
        assert!(Instant::now() < stop_deadline, "host stops and unpublishes");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn startup_failure_surface_is_visible_and_named() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let startup = std::fs::read_to_string(manifest.join("src/startup.rs")).expect("startup source");
    let lib = std::fs::read_to_string(manifest.join("src/lib.rs")).expect("lib source");
    for needle in [
        "pub fn show_startup_error",
        "struct StartupErrorView",
        "impl gpui::Render for StartupErrorView",
        "Warp Agent could not start",
        "gpui_kit::open_window",
    ] {
        assert!(
            startup.contains(needle),
            "visible startup error surface: {needle}"
        );
    }
    assert!(
        lib.contains("startup::show_startup_error(&error)"),
        "run() shows the named startup error instead of only logging"
    );
    for needle in ["MissingCompanion", "OldOwner", "AuthRefused", "Timeout"] {
        assert!(startup.contains(needle), "named startup error {needle}");
    }
}

#[gpui::test]
fn visible_startup_error_view_shows_named_error_and_closes(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
        startup::install_error_window_quit(cx);
    });
    let error = StartupError::OldOwner { version: Some(3) };
    let (window, cx) = cx.add_window_view(|_, _| startup::StartupErrorView::new(error.to_string()));
    cx.run_until_parked();
    window.read_with(&*cx, |view, _| {
        assert_eq!(view.message, error.to_string());
        assert!(view.message.contains("protocol 3"));
    });
    // Register the platform close permission, close the window and exercise
    // the registered window-closed handler (which quits the error application).
    cx.update(|window, app| {
        window.on_window_should_close(app, |_, _| true);
    });
    assert!(cx.simulate_close(), "startup error window closes");
    let _ = window;
}

#[test]
fn forward_second_instance_never_forwards_over_an_attached_connection() {
    let _lock = lock_home();
    let home = HomeGuard::new("forward-race");
    let endpoint = home.agent_dir();
    let folder = home.home.join("race-folder");
    std::fs::create_dir_all(&folder).expect("folder");
    let door = client_support::FakeDoor::start(&endpoint);
    // No GUI attached: the forwarding connection's gui-attach succeeds instead
    // of being refused with gui-already-attached. It must report Attached and
    // must not send open-workspace over that now-live GUI connection.
    let outcome = startup::forward_second_instance(
        &endpoint,
        &[folder.to_string_lossy().to_string()],
        Duration::from_secs(5),
    )
    .expect("forward attempt");
    assert!(matches!(outcome, startup::ForwardOutcome::Attached));
    assert!(
        door.requests()
            .iter()
            .all(|frame| frame["cmd"] != "open-workspace"),
        "no folder is forwarded when the connection actually attached"
    );
}
