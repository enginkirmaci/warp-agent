//! T22: the production Store path over the protocol-4 client adapter and a
//! fake CLI door. No legacy net thread, harness child, door listener or
//! settings/cache writer is involved.

mod client_support;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use gpui::TestAppContext;
use serde_json::{Value, json};
use warp_agent::client::{ClientEvent, ClientRuntime, ClientState, Timing};
use warp_agent::flow::FlowSender;
use warp_agent::harness::HarnessId;
use warp_agent::store::{ChatItem, Store};

use client_support::FakeDoor;

static HOME_LOCK: Mutex<()> = Mutex::new(());

struct HomeGuard {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!(
            "warp-agent-runtime-cutover-{name}-{}-{}",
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
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
        }
        Self {
            home,
            old_home,
            old_profile,
        }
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
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn timing() -> Timing {
    Timing {
        connect: Duration::from_millis(400),
        call: Duration::from_millis(1_200),
        retry: Duration::from_millis(20),
    }
}

fn wait_attached(events: &Receiver<ClientEvent>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        while let Ok(event) = events.try_recv() {
            if matches!(event, ClientEvent::State(ClientState::Attached)) {
                return;
            }
        }
        assert!(Instant::now() < deadline, "client attaches");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pump(
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    events: &Receiver<ClientEvent>,
    mut done: impl FnMut(&Store) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        while let Ok(event) = events.try_recv() {
            store.update(cx, |store, cx| store.on_runtime_event(event, cx));
        }
        store.update(cx, |store, cx| store.drain_runtime(cx));
        cx.run_until_parked();
        if store.read_with(cx, |store, _| done(store)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "runtime store reached expected state"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn flow_sender() -> FlowSender {
    let (tx, _rx) = async_channel::unbounded();
    FlowSender(tx)
}

fn harness_method_count(door: &FakeDoor, method: &str) -> usize {
    door.requests()
        .iter()
        .filter(|frame| frame["cmd"] == "harness" && frame["method"] == method)
        .count()
}

#[gpui::test]
fn runtime_store_prompts_streams_asks_settings_and_reopens(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("prompts");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let endpoint = home.home.join(".warp").join("agent");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work folder");
    std::fs::write(endpoint.join("settings.json"), "{corrupt-settings").expect("corrupt settings");
    std::fs::write(endpoint.join("models.json"), "{corrupt-cache").expect("corrupt cache");

    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == "/tmp/client-work")
            && store.models.iter().any(|model| model == "model-a")
    });
    assert!(
        store.read_with(cx, |store, _| {
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.state.sessions.contains(&"s-1".to_string()))
        }),
        "runtime status snapshot supplies the workspace/session list"
    );
    assert_eq!(
        door.request_count("subscribe"),
        1,
        "runtime Store subscribes at start"
    );

    // Open a real scratch workspace and a draft tile.
    store.update(cx, |store, cx| {
        let _ = store.open_workspace_at(work.to_str().unwrap(), cx);
    });
    let tile_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&tile_key).unwrap().input = "hello runtime".into();
        store.send_from_tile(&tile_key, cx);
    });

    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") == 1
    });
    let first = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt on the wire");
    assert_eq!(first["prompt"], "hello runtime");
    assert_eq!(first["workspace"], work.to_str().unwrap());
    assert_eq!(first["harness"], "opencode");
    assert!(
        first.get("idempotency").and_then(Value::as_str).is_some(),
        "the GUI supplies a durable idempotency key"
    );
    assert_eq!(harness_method_count(&door, "send_prompt"), 0);
    assert_eq!(harness_method_count(&door, "create"), 0);
    let requests = door.requests();
    let subscribe_at = requests
        .iter()
        .position(|frame| frame["cmd"] == "subscribe")
        .expect("subscribe request");
    let run_at = requests
        .iter()
        .position(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt request");
    assert!(subscribe_at < run_at, "subscribe happens before run-prompt");
    let before_models = door.request_count("models");
    store.update(cx, |store, cx| {
        store.refresh_catalog(HarnessId::new("opencode"), cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("models") > before_models
    });
    let refresh = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| frame["cmd"] == "models")
        .expect("models refresh request");
    assert_eq!(refresh["refresh"], true);
    assert_eq!(refresh["harness"], "opencode");
    assert_eq!(harness_method_count(&door, "start"), 0);

    // The run's observed session maps to the tile instead of creating another.
    door.push_attached(json!({
        "event": "run-state", "run": "run-1", "state": "running",
        "owner": "runtime", "harness": "opencode", "session": "s-run",
        "workspace": work.to_str().unwrap(), "background": false,
        "accepted": true, "sent": true
    }));
    pump(cx, &store, &events_rx, |store| {
        store
            .tile_by_key(&tile_key)
            .is_some_and(|tile| tile.session_id.as_deref() == Some("s-run"))
    });
    assert_eq!(
        store.read_with(cx, |store, _| store
            .open_tiles
            .iter()
            .filter(|tile| tile.session_id.as_deref() == Some("s-run"))
            .count()),
        1,
        "no duplicate tile/session when the runtime session appears"
    );
    assert!(
        store.read_with(cx, |store, _| {
            store.workspaces.iter().any(|workspace| {
                workspace.folder_path() == work.to_str().unwrap()
                    && workspace.state.sessions.contains(&"s-run".to_string())
                    && workspace.chats.iter().any(|chat| chat.id == "s-run")
            })
        }),
        "a runtime session created by a send is registered in the sidebar"
    );

    // A typed harness event flows through the existing stream state machine;
    // a permission ask shows as a card with the runtime's countdown and the UI
    // never answers/arms it itself.
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-run",
        "type": "session-created", "data": {"title": "Runtime chat"}
    }));
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-run",
        "type": "permission-asked",
        "data": {"id": "perm-1", "action": "bash", "resources": ["ls"]}
    }));
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-1", "kind": "permission", "harness": "opencode",
            "session": "s-run", "auto_countdown": 7,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(permission)
                    if permission.id == "perm-1" && permission.auto_countdown == Some(7))
            })
        })
    });
    assert_eq!(
        harness_method_count(&door, "reply_permission"),
        0,
        "runtime ask pushes never auto-answer"
    );
    std::thread::sleep(Duration::from_millis(150));
    pump(cx, &store, &events_rx, |_| true);
    assert_eq!(
        harness_method_count(&door, "reply_permission"),
        0,
        "the UI does not arm/count down or auto-answer a runtime ask"
    );
    assert_eq!(
        store.read_with(cx, |store, _| {
            store
                .tile_by_key(&tile_key)
                .map(|tile| {
                    tile.items
                        .iter()
                        .filter(|item| {
                            matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-1")
                        })
                        .count()
                })
                .unwrap_or(0)
        }),
        1,
        "harness-event + ask asked for one id never duplicate the card"
    );
    door.push_attached(json!({
        "event": "ask", "action": "updated",
        "ask": {
            "id": "perm-1", "kind": "permission", "harness": "opencode",
            "session": "s-run", "auto_countdown": 3,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(
                    item.as_ref(),
                    ChatItem::Permission(p) if p.id == "perm-1" && p.auto_countdown == Some(3)
                )
            })
        })
    });

    // A failed manual reply keeps the card pending and retryable.
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-2", "kind": "permission", "harness": "opencode",
            "session": "s-run", "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-2"))
        })
    });
    door.fail_harness("reply_permission", "denied: test refusal");
    store.update(cx, |store, cx| {
        store.respond_permission("perm-2", "once", false, cx);
    });
    pump(cx, &store, &events_rx, |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("test refusal"))
    });
    assert!(
        store.read_with(cx, |store, _| {
            store.tile_by_key(&tile_key).is_some_and(|tile| {
                tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::Permission(p)
                            if p.id == "perm-2" && p.is_pending() && p.answer.is_none())
                })
            })
        }),
        "a failed reply leaves the permission card pending/retryable"
    );
    door.clear_harness_failure("reply_permission");
    door.push_attached(json!({
        "event": "ask", "action": "resolved",
        "resolution": {
            "id": "perm-2", "kind": "permission", "harness": "opencode",
            "session": "s-run", "auto_answered": false,
            "outcome": {"kind": "withdrawn"}, "resolved_by": "runtime"
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p)
                    if p.id == "perm-2" && p.answer.as_deref() == Some("withdrawn"))
            })
        })
    });

    // An explicit click replies through the harness namespace.
    store.update(cx, |store, cx| {
        store.respond_permission("perm-1", "once", false, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-1"
        })
    });
    let reply = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-1"
        })
        .expect("reply_permission wire frame");
    assert_eq!(reply["params"]["session"], "s-run");
    assert_eq!(reply["params"]["request"], "perm-1");
    assert_eq!(reply["params"]["decision"], "once");
    // The accepted reply settles the card on the decision, not on "sending".
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p)
                    if p.id == "perm-1" && p.answer.as_deref() == Some("allowed once"))
            })
        })
    });

    // Finish the first turn first: a follow-up into a still-running session
    // is queued by the store (B5), so the normal follow-up path needs an idle
    // session just as the real runtime requires.
    door.push_attached(json!({
        "event": "run-state", "run": "run-1", "state": "completed",
        "owner": "runtime", "harness": "opencode", "session": "s-run",
        "workspace": work.to_str().unwrap(), "background": false,
        "accepted": true, "sent": true, "result": "done"
    }));
    pump(cx, &store, &events_rx, |store| !store.is_busy("s-run"));

    // Follow-up uses run-prompt with the existing runtime session.
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&tile_key).unwrap().input = "follow up".into();
        store.send_from_tile(&tile_key, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") == 2
    });
    let follow_up = door
        .requests()
        .into_iter()
        .filter(|frame| frame["cmd"] == "run-prompt")
        .nth(1)
        .expect("follow-up run-prompt");
    assert_eq!(follow_up["prompt"], "follow up");
    assert_eq!(follow_up["session"], "s-run");
    assert_eq!(harness_method_count(&door, "send_prompt"), 0);

    // Cancel by durable run id (run-2), not by legacy harness abort.
    door.push_attached(json!({
        "event": "run-state", "run": "run-2", "state": "running",
        "owner": "runtime", "harness": "opencode", "session": "s-run",
        "workspace": work.to_str().unwrap(), "background": false
    }));
    pump(cx, &store, &events_rx, |_| true);
    pump(cx, &store, &events_rx, |store| store.is_busy("s-run"));
    store.update(cx, |store, cx| store.stop_running("s-run", cx));
    pump(cx, &store, &events_rx, |_| {
        door.request_count("cancel") == 1
    });
    let cancel = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "cancel")
        .expect("cancel wire frame");
    assert_eq!(cancel["run"], "run-2");

    // Settings save goes through settings-set and applies the returned snapshot.
    store.update(cx, |store, cx| {
        store.settings.default_model = Some("model-a".into());
        store.save_settings(cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("settings-set") == 1
    });
    let saved = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "settings-set")
        .expect("settings-set wire frame");
    assert_eq!(saved["settings"]["default_model"], "model-a");
    pump(cx, &store, &events_rx, |store| {
        store.settings.default_model.as_deref() == Some("model-a")
    });

    // A failed save surfaces instead of pretending to persist.
    door.fail_command("settings-set", "invalid: test refusal");
    store.update(cx, |store, cx| {
        store.settings.default_model = Some("model-b".into());
        store.save_settings(cx);
    });
    pump(cx, &store, &events_rx, |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("test refusal"))
    });

    assert_eq!(
        std::fs::read_to_string(endpoint.join("settings.json")).unwrap(),
        "{corrupt-settings",
        "runtime mode does not rewrite/repair local settings"
    );
    assert_eq!(
        std::fs::read_to_string(endpoint.join("models.json")).unwrap(),
        "{corrupt-cache",
        "runtime mode does not rewrite the local model cache"
    );

    // A forwarded GUI-only command opens the workspace and replies with its
    // correlation; focus from a second launch reaches the window request flag.
    door.push_gui_call(
        "gui-call-1",
        "open-workspace",
        json!({"path": work.to_str().unwrap()}),
    );
    pump(cx, &store, &events_rx, |_| {
        door.request_count("gui-reply") == 1
    });
    let reply = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "gui-reply")
        .expect("gui-reply wire frame");
    assert_eq!(reply["correlation"], "gui-call-1");
    assert_eq!(reply["result"]["workspace"], work.to_str().unwrap());
    door.push_focus("gui-already-attached");
    pump(cx, &store, &events_rx, |_| true);
    assert!(
        store.update(cx, |store, _| store.take_focus_request()),
        "a focus push brings the window forward"
    );

    // Close detaches only: no host shutdown command; runtime work stays alive.
    store.update(cx, |store, _| store.shutdown());
    let deadline = Instant::now() + Duration::from_secs(3);
    while door.attached_connection_count() != 0 {
        assert!(Instant::now() < deadline, "closing detaches the GUI socket");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        door.requests()
            .iter()
            .filter(|frame| frame["cmd"] == "shutdown")
            .count(),
        0,
        "closing the GUI never sends host shutdown"
    );

    // Reopen: a new store attaches and sees the runtime-owned workspace/chat.
    let (reopen_tx, reopen_rx) = async_channel::unbounded::<ClientEvent>();
    let reopened_runtime = ClientRuntime::spawn_with(endpoint.clone(), reopen_tx, timing());
    wait_attached(&reopen_rx);
    let reopened_sender = reopened_runtime.sender();
    let reopened =
        cx.update(|cx| Store::new_runtime(cx, reopened_sender, reopened_runtime, flow_sender()));
    pump(cx, &reopened, &reopen_rx, |store| {
        store.workspaces.iter().any(|workspace| {
            workspace.folder_path() == "/tmp/client-work"
                && workspace.state.sessions.contains(&"s-1".to_string())
        })
    });
    assert_eq!(
        std::fs::read_to_string(endpoint.join("settings.json")).unwrap(),
        "{corrupt-settings",
        "the reopened runtime client still writes no settings file"
    );
    reopened.update(cx, |store, _| store.shutdown());
}

/// The source with comments and string/char literals removed, so a guard can
/// search for real tokens without being fooled by comments or the guard's own
/// needle strings.
fn code_only(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push('\n');
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            continue;
        }
        // raw strings r"..." / r#"..."# / br#"..."#
        let raw_at = if bytes[i] == b'r' {
            Some(i)
        } else if bytes[i] == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(r) = raw_at {
            let mut k = r + 1;
            let mut hashes = 0;
            while k < bytes.len() && bytes[k] == b'#' {
                hashes += 1;
                k += 1;
            }
            if k < bytes.len() && bytes[k] == b'"' {
                k += 1;
                loop {
                    if k >= bytes.len() {
                        break;
                    }
                    if bytes[k] == b'"' {
                        let mut h = 0;
                        let mut m = k + 1;
                        while m < bytes.len() && h < hashes && bytes[m] == b'#' {
                            h += 1;
                            m += 1;
                        }
                        if h == hashes {
                            k = m;
                            break;
                        }
                    }
                    if bytes[k] == b'\n' {
                        out.push('\n');
                    }
                    k += 1;
                }
                i = k;
                continue;
            }
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i] == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut k = i + 2;
                while k < bytes.len() && bytes[k] != b'\'' {
                    k += 1;
                }
                if k < bytes.len() {
                    i = k + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn rust_files_under(dir: &std::path::Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source tree") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_files_under(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn source_guards_no_legacy_embedded_runtime_door_or_net_path() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut app_src = Vec::new();
    rust_files_under(&manifest.join("src"), &mut app_src);
    let mut app_tests = Vec::new();
    rust_files_under(&manifest.join("tests"), &mut app_tests);

    assert!(
        !manifest.join("src/store/ipc.rs").exists(),
        "the legacy store/door IPC module is deleted"
    );
    assert!(
        !manifest.join("src/store/harness_events.rs").exists(),
        "the legacy typed harness-event ingestion module is deleted"
    );
    assert!(
        !manifest.join("src/store/mod.rs").exists()
            || !std::fs::read_to_string(manifest.join("src/store/mod.rs"))
                .unwrap()
                .contains("mod harness_events"),
        "the store declares no harness_events module"
    );
    assert!(
        !manifest.join("tests/door_support").exists(),
        "the old GUI door fixture is retired"
    );
    assert!(
        !manifest.join("crates/warp-agent-core/src/ipc.rs").exists(),
        "the legacy in-process GUI door is deleted from the core"
    );

    let app_forbidden = [
        "NetCommand",
        "NetSender",
        "spawn_net_thread",
        "spawn_for_probe",
        "Store::for_probe",
        "for_probe_with_net",
        "on_net_event",
        "handle_ipc",
        "IpcCommand",
        "crate::ipc",
        "warp_agent::ipc",
        "FIRST_RUN_ID",
        "ApiRequest",
        ".net.send",
        "runtime_mode",
        "probe_enable_worktree_prepare",
        "probe_worktree_prepare",
        "probe_mark_server_running",
        "probe_set_stream_status",
        "probe_ipc_runs",
        "probe_session_for_run",
        "probe_workspace_for_session",
        "load_models_cache",
        "save_models_cache",
        "AttachOutcome",
        "attached_status",
        "ensure_attached",
    ];
    for file in &app_src {
        let text = std::fs::read_to_string(file).expect("read app source");
        let code = code_only(&text);
        for needle in app_forbidden {
            assert!(
                !code.contains(needle),
                "{} still references legacy production token {needle:?}",
                file.display()
            );
        }
    }

    let test_forbidden = [
        "Store::for_probe",
        "for_probe_with_net",
        "spawn_for_probe",
        "NetCommand",
        "NetSender",
        "spawn_net_thread",
        "warp_agent::ipc",
        "crate::ipc",
        "handle_ipc",
        "on_net_event",
        "probe_enable_worktree_prepare",
        "probe_worktree_prepare",
        "probe_mark_server_running",
        "probe_set_stream_status",
    ];
    for file in &app_tests {
        let text = std::fs::read_to_string(file).expect("read probe source");
        let code = code_only(&text);
        for needle in test_forbidden {
            assert!(
                !code.contains(needle),
                "{} still drives legacy test seam {needle:?}",
                file.display()
            );
        }
    }

    let mut core_src = Vec::new();
    rust_files_under(&manifest.join("crates/warp-agent-core/src"), &mut core_src);
    let core_forbidden = [
        "NetCommand",
        "NetSender",
        "spawn_net_thread",
        "spawn_for_probe",
        "pub mod ipc",
        "crate::ipc",
        "IpcCommand",
        "FIRST_RUN_ID",
        "net_loop",
        "net_main",
        "ApiRequest",
        "DoorModel",
        "handle_conn",
    ];
    for file in &core_src {
        let text = std::fs::read_to_string(file).expect("read core source");
        let code = code_only(&text);
        for needle in core_forbidden {
            assert!(
                !code.contains(needle),
                "{} still references legacy core token {needle:?}",
                file.display()
            );
        }
    }

    // Positive guards: the one runtime seam, the GUI-owned worktree worker,
    // the runtime harness state, and the Flow independence probes.
    let runtime = std::fs::read_to_string(manifest.join("src/store/runtime.rs")).unwrap();
    let store = std::fs::read_to_string(manifest.join("src/store/mod.rs")).unwrap();
    assert!(
        runtime.contains("let entity = Self::build(cx, flow_sender);"),
        "new_runtime builds the one runtime store"
    );
    assert!(
        runtime.contains(".subscribe(\"gui\""),
        "runtime Store subscribes before stream pushes"
    );
    assert!(
        store.contains("let settings = AppSettings::default();"),
        "the store reads no settings.json"
    );
    assert!(
        runtime.contains("crate::harness::workspace_scoped"),
        "workspace-scoped harness calls keep their scope"
    );
    assert!(
        runtime.contains("RuntimeCall::Commands")
            && runtime.contains("RuntimeCall::McpNames")
            && runtime.contains("RuntimeCall::HarnessStart"),
        "catalog/control gaps route through protocol 4"
    );
    let worker = std::fs::read_to_string(manifest.join("src/store/worktree_worker.rs")).unwrap();
    assert!(
        worker.contains("warpui_kit_worktree::create")
            && worker.contains("warpui_kit_worktree::attach"),
        "worktree create/attach run on the GUI-owned worker"
    );
    let worktree_probe = std::fs::read_to_string(manifest.join("tests/worktree_probe.rs")).unwrap();
    assert!(
        worktree_probe.contains("warpui_kit_worktree::create")
            && worktree_probe.contains("make_repo")
            && worktree_probe.contains("wait_repository"),
        "the worktree probe exercises the real worker against real repositories"
    );
    let flow_probe = std::fs::read_to_string(manifest.join("tests/flow_runtime_probe.rs")).unwrap();
    assert!(
        flow_probe.contains("spawning_the_agent_client_runtime_does_not_start_a_flow_client")
            && flow_probe.contains("dropping_the_flow_runtime_stops_its_client"),
        "the Flow probe proves its independent runtime"
    );
    let flow_sheet = std::fs::read_to_string(manifest.join("tests/flow_sheet_probe.rs")).unwrap();
    assert!(
        flow_sheet.contains("FlowSender") && flow_sheet.contains("flow_support::"),
        "the Flow sheet probe drives the GUI's own Flow client against warp-flow's door"
    );
}

fn init_runtime_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

fn runtime_settings(mutate: impl FnOnce(&mut Value)) -> Value {
    let mut value = serde_json::to_value(warp_agent_core::settings::AppSettings::default())
        .expect("default settings");
    mutate(&mut value);
    value
}

#[gpui::test]
fn cold_start_saved_ui_intentions_runtime_v2_and_theme_snapshot(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("cold-v2");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let project = home.home.join("v2-project");
    std::fs::create_dir_all(&project).expect("project");
    let project_text = project.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    // Saved UI intentions name an opencode-v2 chat/open tile. Runtime settings
    // enable v2 and change motion/tooltips; the default settings would disable
    // v2, so this proves the pre-settings prune is skipped.
    std::fs::write(
        endpoint.join("ui.json"),
        json!({
            "schema_version": 1,
            "workspaces": [{
                "path": project_text,
                "sessions": ["s-v2"],
                "open_sessions": ["s-v2"]
            }],
            "active_workspace": project_text,
            "harness_by_session": {"s-v2": "opencode-v2"}
        })
        .to_string(),
    )
    .expect("ui.json");
    door.set_settings(runtime_settings(|settings| {
        settings["harnesses"]["opencode-v2"]["enabled"] = json!(true);
        settings["reduce_motion"] = json!(true);
        settings["show_tooltips"] = json!(false);
        settings["auto_allow_always"] = json!(false);
        settings["default_harness"] = json!("opencode-v2");
    }));
    door.set_workspaces(json!([{
        "path": project_text, "name": "v2-project", "general": false,
        "connected": true, "running": false,
        "sessions": [{
            "id": "s-v2", "harness": "opencode-v2", "title": "V2 chat",
            "ownership": "runtime", "running": false
        }]
    }]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store.selected_workspace.as_deref() == Some(project_text.as_str())
            && store.settings.reduce_motion
    });
    assert!(
        store.read_with(cx, |store, _| {
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == project_text)
                && store.ui.harness_by_session.get("s-v2") == Some(&HarnessId::new("opencode-v2"))
                && !store.tool_tips_visible
                && !store.auto_allow
        }),
        "saved ui intentions survive under runtime settings; snapshot applies flags"
    );
    assert!(
        warpui_kit_core::motion::reduced(),
        "runtime reduce_motion applied"
    );
    // New chat works on normal cold launch, and selecting/enabling/refreshing
    // v2 never attaches/spawns a legacy adapter or harness child.
    store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.select_workspace(&project_text, cx);
        store.refresh_catalog(HarnessId::new("opencode-v2"), cx);
    });
    assert!(store.read_with(cx, |store, _| !store.open_tiles.is_empty()));
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "models"
                && frame["harness"] == "opencode-v2"
                && frame["refresh"] == true
        })
    });
    assert_eq!(harness_method_count(&door, "start"), 0);
    assert_eq!(harness_method_count(&door, "create"), 0);
    assert_eq!(harness_method_count(&door, "send_prompt"), 0);
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn status_prunes_absent_workspaces_tiles_and_delete_routes_runtime(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("status-authority");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let mixed = home.home.join("mixed");
    std::fs::create_dir_all(&mixed).expect("mixed");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_settings(runtime_settings(|settings| {
        settings["harnesses"]["opencode-v2"]["enabled"] = json!(true);
    }));
    door.set_workspaces(json!([
        {
            "path": mixed.to_string_lossy(), "name": "mixed", "general": false,
            "connected": true, "running": false,
            "sessions": [
                {"id": "s-a", "harness": "opencode", "title": "A", "ownership": "runtime", "running": false},
                {"id": "s-b", "harness": "opencode-v2", "title": "B", "ownership": "runtime", "running": false},
                {"id": "s-ext", "harness": "opencode", "title": "Flow", "ownership": "external", "running": false}
            ]
        }
    ]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == mixed.to_string_lossy())
    });
    assert!(
        store.read_with(cx, |store, _| {
            store.ui.harness_by_session.get("s-a") == Some(&HarnessId::new("opencode"))
                && store.ui.harness_by_session.get("s-b") == Some(&HarnessId::new("opencode-v2"))
                && !store.ui.harness_by_session.contains_key("s-ext")
                && store
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.folder_path() == mixed.to_string_lossy())
                    .is_some_and(|workspace| {
                        workspace.state.sessions == vec!["s-a".to_string(), "s-b".to_string()]
                    })
        }),
        "mixed harness tags, external hidden"
    );
    // Open s-a as a tile, delete s-a via runtime; fake delete succeeds.
    store.update(cx, |store, cx| {
        let _ = store.open_workspace_at(&mixed.to_string_lossy(), cx);
    });
    store.update(cx, |store, cx| store.select_session("s-a", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-a"))
    });
    store.update(cx, |store, cx| store.delete_session("s-a", cx));
    pump(cx, &store, &events_rx, |store| {
        store.workspace_for_session("s-a").is_none()
    });
    assert_eq!(door.request_count("delete"), 0, "delete is a harness call");
    assert!(door.requests().iter().any(|frame| frame["cmd"] == "harness"
        && frame["method"] == "delete"
        && frame["params"]["session"] == "s-a"));
    assert!(store.read_with(cx, |store, _| {
        !store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-a"))
    }));
    // Failed delete keeps the chat and surfaces an error (no false success).
    door.fail_harness("delete", "denied: delete refused");
    store.update(cx, |store, cx| store.delete_session("s-b", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("delete refused"))
    });
    assert!(store.read_with(cx, |store, _| {
        store.workspace_for_session("s-b").is_some()
    }));
    // Live status push removes the absent workspace/mixed chat; an open s-b tile
    // is detached and external sessions stay hidden.
    door.push_attached(json!({"event": "status", "data": {"workspaces": [{
        "path": "/tmp/only", "name": "only", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-new", "harness": "opencode", "title": "New",
                      "ownership": "runtime", "running": false}]
    }]}}));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == "/tmp/only")
    });
    assert!(
        store.read_with(cx, |store, _| {
            !store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == mixed.to_string_lossy())
                && store.workspace_for_session("s-b").is_none()
                && store.workspace_for_session("s-ext").is_none()
                && store.workspace_for_session("s-new").as_deref() == Some("/tmp/only")
                && !store
                    .open_tiles
                    .iter()
                    .any(|tile| tile.session_id.as_deref() == Some("s-b"))
        }),
        "status snapshot prunes absent workspaces and stale tiles"
    );
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn reopen_restores_metadata_and_subagent_ask_replies_with_real_session(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("reopen-ask");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([{
        "path": work.to_string_lossy(), "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-root", "harness": "opencode", "title": "Root",
                      "ownership": "runtime", "running": false}]
    }]));
    door.set_transcript(vec![json!({
        "message": {"id": "m-r", "session": "s-root", "role": "assistant",
                    "created_ms": 5, "provider": "openai", "model": "model-x",
                    "tokens": {"input": 10, "output": 4, "reasoning": 1,
                               "cache_read": 2, "cache_write": 3},
                    "cost_micros": 2500000},
        "parts": [{"id": "p-r", "payload": {"kind": "text", "text": "restored answer"}}]
    })]);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work.to_string_lossy())
    });
    store.update(cx, |store, cx| store.select_session("s-root", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-root"))
    });
    let tile_key = store.update(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .find(|tile| tile.session_id.as_deref() == Some("s-root"))
            .expect("tile")
            .key
            .clone()
    });
    assert!(
        store.read_with(cx, |store, _| {
            store.tile_by_key(&tile_key).is_some_and(|tile| {
                tile.selected_model.as_deref() == Some("openai/model-x")
                    && tile
                        .items
                        .iter()
                        .filter(|item| matches!(item.as_ref(), ChatItem::AssistantText { .. }))
                        .count()
                        <= 1
                    && tile.items.iter().any(|item| {
                        matches!(item.as_ref(), ChatItem::AssistantText { text, .. }
                            if text.contains("restored answer"))
                    })
            })
        }),
        "reopened transcript restores provider/model metadata without duplicate rows"
    );
    let run_before = door.request_count("run-prompt");
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&tile_key).unwrap().input = "follow up after reopen".into();
        store.send_from_tile(&tile_key, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") > run_before
    });
    assert_eq!(
        door.requests()
            .into_iter()
            .rev()
            .find(|frame| frame["cmd"] == "run-prompt")
            .expect("follow up")["session"],
        "s-root"
    );

    // A subagent ask arrives before any status/selection; the card belongs to
    // the root chat but the reply goes to the asking (subagent) session.
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-sub", "kind": "permission", "harness": "opencode",
            "directory": work.to_string_lossy(), "session": "s-sub",
            "owner_session": "s-root", "auto_countdown": 5,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-sub"))
        })
    });
    store.update(cx, |store, cx| {
        store.respond_permission("perm-sub", "once", false, cx)
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-sub"
        })
    });
    let reply = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-sub"
        })
        .expect("subagent reply");
    assert_eq!(
        reply["params"]["session"], "s-sub",
        "reply uses the asking session"
    );
    // Auto-allow ReplyFailed clears the stale countdown and keeps the card parked.
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-auto", "kind": "permission", "harness": "opencode",
            "directory": work.to_string_lossy(), "session": "s-root",
            "owner_session": "s-root", "auto_countdown": 4,
            "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p)
                    if p.id == "perm-auto" && p.auto_countdown == Some(4))
            })
        })
    });
    door.push_attached(json!({
        "event": "ask", "action": "reply-failed",
        "failure": {
            "ask": {
                "id": "perm-auto", "kind": "permission", "harness": "opencode",
                "session": "s-root", "owner_session": "s-root", "auto_countdown": 4,
                "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]}
            },
            "auto_attempt": true, "error": "auto reply failed"
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p)
                    if p.id == "perm-auto" && p.is_pending() && p.auto_countdown.is_none())
            })
        })
    });
    // Manual question reply: the runtime ask card takes a custom answer and
    // sends it through harness reply_form (never auto-answered).
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "form-1", "kind": "question", "harness": "opencode",
            "directory": work.to_string_lossy(), "session": "s-root",
            "owner_session": "s-root", "auto_countdown": null,
            "request": {"kind": "question", "title": "Proceed?",
                "fields": [{"id": "target", "title": "Target", "kind": "text",
                            "required": true, "options": []}]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::Question(q) if q.id == "form-1"))
        })
    });
    store.update(cx, |store, _| {
        store.set_question_custom(&tile_key, "form-1", 0, "yes".to_string());
    });
    store.update(cx, |store, cx| store.submit_question("form-1", cx));
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_form"
                && frame["params"]["form"] == "form-1"
        })
    });
    let question_reply = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_form"
                && frame["params"]["form"] == "form-1"
        })
        .expect("reply_form wire frame");
    assert_eq!(question_reply["params"]["session"], "s-root");
    assert_eq!(question_reply["params"]["values"]["target"], "yes");
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn ask_before_status_maps_owner_and_directory_and_replies_to_asking_session(
    cx: &mut TestAppContext,
) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("ask-before-status");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work-early");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |_| true);
    // The ask arrives before any status/register has named its owner chat or
    // directory; owner_session + directory are the only mapping facts.
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-early", "kind": "permission", "harness": "opencode",
            "directory": work_text, "session": "s-sub-early",
            "owner_session": "s-root-early", "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }
    }));
    // Now the runtime snapshot names the root chat in that directory.
    door.set_workspaces(json!([{
        "path": work_text, "name": "work-early", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-root-early", "harness": "opencode",
                      "title": "Early root", "ownership": "runtime", "running": false}]
    }]));
    door.push_attached(json!({"event": "status", "data": {"workspaces": [{
        "path": work_text, "name": "work-early", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-root-early", "harness": "opencode",
                      "title": "Early root", "ownership": "runtime", "running": false}]
    }]}}));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work_text)
    });
    store.update(cx, |store, cx| store.select_session("s-root-early", cx));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-root-early")
                && tile.items.iter().any(
                    |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-early"),
                )
        })
    });
    store.update(cx, |store, cx| {
        store.respond_permission("perm-early", "once", false, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-early"
        })
    });
    let reply = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-early"
        })
        .expect("early ask reply");
    assert_eq!(reply["params"]["session"], "s-sub-early");
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn runtime_origin_provenance_keeps_presentation_and_inflight_work(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("provenance");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let folder = home.home.join("presentation-folder");
    std::fs::create_dir_all(&folder).expect("folder");
    let folder_text = folder.to_string_lossy().to_string();
    let general = warp_agent_core::paths::AppPaths::general_workspace_path()
        .to_string_lossy()
        .to_string();
    std::fs::create_dir_all(&endpoint).unwrap();
    std::fs::write(
        endpoint.join("ui.json"),
        json!({
            "schema_version": 1,
            "workspaces": [{"path": general, "sessions": [], "open_sessions": []}],
            "active_workspace": general
        })
        .to_string(),
    )
    .unwrap();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store.selected_workspace.as_deref() == Some(general.as_str())
            && store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == general)
    });
    // (a) empty runtime workspaces still keeps General selected and new_chat works.
    assert_eq!(
        store.read_with(cx, |store, _| store.selected_workspace.clone()),
        Some(general.clone())
    );
    store.update(cx, |store, cx| store.new_chat(cx));
    assert!(store.read_with(cx, |store, _| !store.open_tiles.is_empty()));
    // (b) an opened/forwarded presentation folder survives a status push that
    // does not name it.
    store.update(cx, |store, cx| {
        let _ = store.open_workspace_at(&folder_text, cx);
    });
    door.push_attached(json!({"event": "status", "data": {"workspaces": []}}));
    pump(cx, &store, &events_rx, |_| true);
    assert!(store.read_with(cx, |store, _| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == folder_text)
    }));
    // (c) a runtime-origin workspace that disappears from the snapshot is
    // pruned with its stale session rows/tiles.
    let runtime_work = home.home.join("runtime-origin");
    std::fs::create_dir_all(&runtime_work).unwrap();
    let runtime_work_text = runtime_work.to_string_lossy().to_string();
    let status = json!({"event": "status", "data": {"workspaces": [{
        "path": runtime_work_text, "name": "runtime-origin", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-old", "harness": "opencode", "title": "Old",
                      "ownership": "runtime", "running": false}]
    }]}});
    door.push_attached(status);
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == runtime_work_text)
    });
    store.update(cx, |store, cx| store.select_session("s-old", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-old"))
    });
    door.push_attached(json!({"event": "status", "data": {"workspaces": []}}));
    pump(cx, &store, &events_rx, |store| {
        !store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == runtime_work_text)
    });
    assert!(store.read_with(cx, |store, _| {
        store.workspace_for_session("s-old").is_none()
            && !store
                .open_tiles
                .iter()
                .any(|tile| tile.session_id.as_deref() == Some("s-old"))
            && store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == folder_text)
    }));
    // (d) an in-flight session/tile is not detached by a racing status snapshot
    // that omits it while the run is still active.
    store.update(cx, |store, cx| {
        let _ = store.open_workspace_at(&folder_text, cx);
        store.new_chat(cx);
        let key = store.focused_tile_key().expect("tile");
        store.tile_by_key_mut(&key).unwrap().input = "race".into();
        store.send_from_tile(&key, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") >= 1
    });
    door.push_attached(json!({
        "event": "run-state", "run": "run-1", "state": "running",
        "owner": "runtime", "harness": "opencode", "session": "s-live",
        "workspace": folder_text, "background": false
    }));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-live"))
    });
    door.push_attached(json!({"event": "status", "data": {"workspaces": []}}));
    pump(cx, &store, &events_rx, |_| true);
    assert!(
        store.read_with(cx, |store, _| {
            store
                .open_tiles
                .iter()
                .any(|tile| tile.session_id.as_deref() == Some("s-live"))
                && store
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.folder_path() == folder_text)
        }),
        "in-flight session/tile survives a racing status snapshot"
    );
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn reconnect_resubscribes_reconciles_recovers_asks_and_keeps_flow_hidden(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("reconnect");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [
            {"id": "s-open", "harness": "opencode", "title": "Open", "ownership": "runtime", "running": false},
            {"id": "s-wait", "harness": "opencode", "title": "Wait", "ownership": "runtime", "running": false},
            {"id": "s-closed", "harness": "opencode", "title": "Closed", "ownership": "runtime", "running": false},
            {"id": "s-flow", "harness": "opencode", "title": "Flow", "ownership": "external", "running": false}
        ]
    }]));
    let ask = json!({
        "id": "perm-recover", "kind": "permission", "harness": "opencode",
        "directory": work_text, "session": "s-open", "owner_session": "s-open",
        "auto_countdown": null,
        "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
    });
    door.set_asks(json!({
        "asks": [ask.clone()],
        "auto_allow": {"enabled": false, "instant": false,
            "default_min_seconds": 12, "default_max_seconds": 20,
            "away_min_seconds": 30, "away_max_seconds": 60,
            "workday_start_hour": 8, "lunch_start_hour": 12,
            "lunch_end_hour": 13, "off_hours_start_hour": 18}
    }));
    door.set_runs(vec![
        json!({"run": "run-live", "state": "running", "session": "s-open",
               "workspace": work_text, "harness": "opencode", "background": false,
               "error": null}),
        json!({"run": "run-old", "state": "running", "session": "s-open",
               "workspace": work_text, "harness": "opencode", "background": false,
               "error": null}),
        json!({"run": "run-done", "state": "completed", "session": "s-open",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": "recovered done", "error": null}),
        json!({"run": "run-int", "state": "interrupted", "session": "s-wait",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": null, "error": "host went away"}),
        json!({"run": "run-closed", "state": "completed", "session": "s-closed",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": "closed recovered", "error": null}),
        json!({"run": "run-bg", "state": "completed", "session": "s-hidden",
               "workspace": work_text, "harness": "opencode", "background": true,
               "result": "background secret", "error": null}),
        json!({"run": "run-flow", "state": "completed", "session": "s-flow",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": "flow result", "error": null}),
    ]);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    let ensured = std::sync::Arc::new(AtomicUsize::new(0));
    let ensured_for_store = std::sync::Arc::clone(&ensured);
    store.update(cx, |store, _| {
        store.set_runtime_ensure(std::sync::Arc::new(move || {
            ensured_for_store.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
    });
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work_text)
    });
    store.update(cx, |store, cx| {
        store.select_session("s-open", cx);
        store.select_session("s-wait", cx);
    });
    pump(cx, &store, &events_rx, |store| {
        ["s-open", "s-wait"].iter().all(|session| {
            store
                .open_tiles
                .iter()
                .any(|tile| tile.session_id.as_deref() == Some(*session))
        })
    });
    // Pending ask is on screen before the unexpected loss.
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.items.iter().any(
                |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-recover"),
            )
        })
    });
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.items.iter().any(
                |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-recover"),
            )
        })
    });
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-stale", "kind": "permission", "harness": "opencode",
            "directory": work_text, "session": "s-open", "owner_session": "s-open",
            "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.items.iter().any(
                |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-stale"),
            )
        })
    });
    door.push_attached(json!({
        "event": "run-state", "run": "run-seen", "state": "completed",
        "session": "s-open", "workspace": work_text, "harness": "opencode",
        "background": false
    }));
    door.push_attached(json!({
        "event": "run-state", "run": "run-active-done", "state": "running",
        "session": "s-wait", "workspace": work_text, "harness": "opencode",
        "background": false
    }));
    door.push_gui_call(
        "gui-seen-barrier",
        "open-workspace",
        json!({"path": work_text}),
    );
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-seen-barrier")
    });
    door.add_run(
        json!({"run": "run-seen", "state": "completed", "session": "s-open",
                        "workspace": work_text, "harness": "opencode", "background": false,
                        "result": "seen already", "error": null}),
    );
    door.add_run(
        json!({"run": "run-active-done", "state": "completed", "session": "s-wait",
                        "workspace": work_text, "harness": "opencode", "background": false,
                        "result": "active recovered", "error": null}),
    );
    let initial_sub = door.request_count("subscribe");
    let initial_status = door.request_count("status");
    let prompt_before = door.request_count("run-prompt");

    door.close_connections();
    pump(cx, &store, &events_rx, |_| {
        ensured.load(Ordering::SeqCst) >= 1
            && door.request_count("subscribe") > initial_sub
            && door.request_count("status") > initial_status
            && door.request_count("runs") >= 1
    });
    assert_eq!(
        ensured.load(Ordering::SeqCst),
        1,
        "unexpected loss ensures once"
    );
    assert_eq!(
        door.request_count("run-prompt"),
        prompt_before,
        "no prompt resend"
    );
    // Recovered terminal results/reasons appear once in open chats.
    pump(cx, &store, &events_rx, |store| {
        [
            "Recovered result from run run-done",
            "Recovered run run-int: interrupted",
            "Recovered result from run run-active-done",
        ]
        .iter()
            .all(|needle| {
                store.open_tiles.iter().any(|tile| {
                    tile.items.iter().any(|item| {
                        matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text.contains(needle))
                    })
                })
            })
    });
    assert!(store.read_with(cx, |store, _| {
        let count = |needle: &str| {
            store
                .open_tiles
                .iter()
                .flat_map(|tile| tile.items.iter())
                .filter(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text.contains(needle))
                })
                .count()
        };
        count("Recovered result from run run-done") == 1
            && count("Recovered result from run run-active-done") == 1
            && count("Recovered run run-int: interrupted") == 1
            && count("background secret") == 0
            && count("flow result") == 0
            && count("seen already") == 0
            && store.open_tiles.iter().flat_map(|tile| tile.items.iter()).all(|item| {
                !matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-stale" && p.is_pending())
            })
            && !store.open_tiles.iter().any(|tile| {
                matches!(tile.session_id.as_deref(), Some("s-hidden") | Some("s-flow"))
            })
            && !store.workspaces.iter().any(|workspace| {
                workspace.chats.iter().any(|chat| chat.id == "s-flow")
            })
            && store.open_tiles.iter().flat_map(|tile| tile.items.iter()).filter(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-recover")
            }).count() == 1
    }));
    // A repeated reconnect re-reads snapshots but never duplicates recovered
    // notes (in-flight/seen run ids survive).
    let subs_before_second = door.request_count("subscribe");
    let status_before_second = door.request_count("status");
    door.close_connections();
    pump(cx, &store, &events_rx, |_| {
        door.request_count("subscribe") > subs_before_second
            && door.request_count("status") > status_before_second
    });
    pump(cx, &store, &events_rx, |_| true);
    assert!(store.read_with(cx, |store, _| {
        let count = |needle: &str| {
            store
                .open_tiles
                .iter()
                .flat_map(|tile| tile.items.iter())
                .filter(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text.contains(needle))
                })
                .count()
        };
        count("Recovered result from run run-done") == 1
            && count("Recovered run run-int: interrupted") == 1
            && count("seen already") == 0
    }));
    // External Flow events are filtered even under a wildcard subscription.
    door.push_attached(json!({
        "event": "harness-event", "type": "session-changed", "harness": "opencode",
        "session": "s-flow", "data": {"title": "Flow title"}
    }));
    door.push_attached(json!({
        "event": "run-state", "run": "run-flow2", "state": "running", "session": "s-flow",
        "workspace": work_text, "harness": "opencode", "background": false
    }));
    // Positive barrier: the gui-call after those frames must be handled, so the
    // external frames have definitely been drained and filtered.
    door.push_gui_call("gui-barrier", "open-workspace", json!({"path": work_text}));
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-barrier")
    });
    assert!(store.read_with(cx, |store, _| {
        !store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-flow"))
            && !store.workspaces.iter().any(|workspace| {
                workspace
                    .state
                    .sessions
                    .iter()
                    .any(|session| session == "s-flow")
            })
    }));
    // Restored ask remains answerable once after reconnect.
    store.update(cx, |store, cx| {
        store.respond_permission("perm-recover", "once", false, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-recover"
        })
    });
    // Cancel after reconnect targets the durable run id mapped from runs.
    store.update(cx, |store, cx| {
        store.stop_running("s-open", cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "cancel" && frame["run"] == "run-live")
    });
    // Closed-but-visible session queued its recovered note until opened.
    assert!(!store.read_with(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-closed"))
    }));
    store.update(cx, |store, cx| store.select_session("s-closed", cx));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-closed")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                        if text.contains("Recovered result from run run-closed"))
                })
        })
    });
    // Graceful host shutdown is intentional: no ensure/restart and no resubscribe.
    let ensured_before = ensured.load(Ordering::SeqCst);
    let subs_before = door.request_count("subscribe");
    door.push_subscribe_closed("host stopping");
    pump(cx, &store, &events_rx, |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("host stopping"))
    });
    pump(cx, &store, &events_rx, |_| true);
    assert_eq!(ensured.load(Ordering::SeqCst), ensured_before);
    assert_eq!(door.request_count("subscribe"), subs_before);
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn gui_call_new_chat_and_open_workspace_semantics(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("gui-call");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("call-work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([{
        "path": work_text, "name": "call-work", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-1", "harness": "opencode", "title": "Chat",
                      "ownership": "runtime", "running": false}]
    }]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work_text)
    });
    let run_before = door.request_count("run-prompt");
    door.push_gui_call(
        "gui-new",
        "new-chat",
        json!({
            "workspace": work_text, "prefill": "hello from gui",
            "auto_send": true, "harness": "opencode",
            "model": "model-a", "variant": "high"
        }),
    );
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-new")
            && door.request_count("run-prompt") > run_before
    });
    let reply = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-new")
        .expect("gui-reply");
    assert_eq!(
        reply["result"]["workspace"], work_text,
        "new-chat succeeded"
    );
    let prompt = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("gui auto-send");
    assert_eq!(prompt["prompt"], "hello from gui");
    assert_eq!(prompt["workspace"], work_text);
    assert_eq!(prompt["model"], "model-a");
    assert_eq!(prompt["variant"], "high");
    assert_eq!(prompt["harness"], "opencode");
    assert!(store.update(cx, |store, _| store.take_focus_request()));

    // open-workspace "general" creates/selects the presentation General folder.
    let general = warp_agent_core::paths::AppPaths::general_workspace_path()
        .to_string_lossy()
        .to_string();
    door.push_gui_call("gui-general", "open-workspace", json!({"path": "general"}));
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-general")
    });
    let general_reply = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-general")
        .expect("general reply");
    assert_eq!(general_reply["result"]["workspace"], general);
    assert!(
        !std::path::Path::new(&general).is_dir(),
        "the GUI never writes the General folder; the runtime host owns it"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.selected_workspace.clone()),
        Some(general)
    );
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn relaunch_restores_saved_open_chats_and_recovered_results(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("relaunch");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::create_dir_all(&endpoint).expect("endpoint");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    std::fs::write(
        endpoint.join("ui.json"),
        json!({
            "schema_version": 1,
            "workspaces": [{
                "path": work_text,
                "sessions": ["s-open", "s-closed", "s-wait", "s-absent"],
                "open_sessions": ["s-open", "s-wait", "s-absent"]
            }],
            "active_workspace": work_text
        })
        .to_string(),
    )
    .unwrap();
    door.set_workspaces(json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [
            {"id": "s-open", "harness": "opencode", "title": "Open", "ownership": "runtime", "running": false},
            {"id": "s-closed", "harness": "opencode", "title": "Closed", "ownership": "runtime", "running": false},
            {"id": "s-wait", "harness": "opencode", "title": "Wait", "ownership": "runtime", "running": true},
            {"id": "s-absent", "harness": "opencode", "title": "Absent", "ownership": "runtime", "running": false}
        ]
    }]));
    door.set_runs(vec![
        json!({"run": "run-wait", "state": "running", "session": "s-wait",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": null, "error": null}),
        json!({"run": "run-open", "state": "completed", "session": "s-open",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": "relaunch result", "error": null}),
        json!({"run": "run-int", "state": "interrupted", "session": "s-closed",
               "workspace": work_text, "harness": "opencode", "background": false,
               "result": null, "error": "interrupted at relaunch"}),
    ]);
    door.set_asks(json!({
        "asks": [{
            "id": "perm-wait", "kind": "permission", "harness": "opencode",
            "directory": work_text, "session": "s-wait", "owner_session": "s-wait",
            "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }],
        "auto_allow": {"enabled": false, "instant": false,
            "default_min_seconds": 12, "default_max_seconds": 20,
            "away_min_seconds": 30, "away_max_seconds": 60,
            "workday_start_hour": 8, "lunch_start_hour": 12,
            "lunch_end_hour": 13, "off_hours_start_hour": 18}
    }));
    door.set_transcript(vec![json!({
        "message": {"id": "m-r", "session": "s-open", "role": "assistant",
                    "created_ms": 5, "provider": "openai", "model": "model-r",
                    "tokens": {"input": 2, "output": 1, "reasoning": 0,
                               "cache_read": 0, "cache_write": 0},
                    "cost_micros": 1000000},
        "parts": [{"id": "p-r", "payload": {"kind": "text", "text": "relaunch answer"}}]
    })]);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    store.update(cx, |store, cx| {
        store.restore_previous_session(cx);
    });
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work_text)
    });
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-open")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                        if text.contains("Recovered result from run run-open"))
                })
        })
    });
    pump(cx, &store, &events_rx, |store| {
        ["s-open", "s-wait", "s-absent"].iter().all(|id| {
            store
                .open_tiles
                .iter()
                .any(|tile| tile.session_id.as_deref() == Some(*id))
        }) && store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-wait")
                && tile.items.iter().any(
                    |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-wait"),
                )
        })
    });
    assert!(
        store.read_with(cx, |store, _| {
            let tile = store
                .open_tiles
                .iter()
                .find(|tile| tile.session_id.as_deref() == Some("s-open"))
                .expect("restored open tile");
            tile.selected_model.as_deref() == Some("openai/model-r")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::AssistantText { text, .. }
                    if text.contains("relaunch answer"))
                })
                && !store
                    .open_tiles
                    .iter()
                    .any(|tile| tile.session_id.as_deref() == Some("s-closed"))
        }),
        "saved open chat restored with metadata/result; closed chat remains closed"
    );
    store.update(cx, |store, cx| store.select_session("s-closed", cx));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-closed")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                        if text.contains("Recovered run run-int: interrupted"))
                })
        })
    });
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn fresh_general_sidebar_send_works_without_gui_creating_the_folder(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("fresh-general");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    let general = warp_agent_core::paths::AppPaths::general_workspace_path()
        .to_string_lossy()
        .to_string();
    pump(cx, &store, &events_rx, |store| {
        store.selected_workspace.as_deref() == Some(general.as_str())
    });
    assert!(!std::path::Path::new(&general).is_dir());
    store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile_key().expect("general draft");
        store.tile_by_key_mut(&key).unwrap().input = "general hello".into();
        store.send_from_tile(&key, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") >= 1
    });
    let prompt = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("general prompt");
    assert_eq!(prompt["prompt"], "general hello");
    assert_eq!(prompt["workspace"], general);
    assert!(
        !std::path::Path::new(&general).is_dir(),
        "the GUI never creates the General directory; the runtime host owns it"
    );
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn gui_call_disabled_harness_is_named_error_without_tile_or_focus(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("gui-disabled");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-1", "harness": "opencode", "title": "Chat",
                      "ownership": "runtime", "running": false}]
    }]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == work_text)
    });
    let tiles_before = store.read_with(cx, |store, _| store.open_tiles.len());
    door.push_gui_call(
        "gui-disabled",
        "new-chat",
        json!({
            "workspace": work_text, "prefill": "no send", "auto_send": true,
            "harness": "opencode-v2", "model": "model-a"
        }),
    );
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-disabled")
    });
    let reply = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-disabled")
        .expect("gui-reply");
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|error| error.contains("disabled")),
        "disabled harness returns the named error: {reply:?}"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        tiles_before
    );
    assert_eq!(
        door.request_count("run-prompt"),
        0,
        "disabled harness never auto-sends"
    );
    assert!(!store.update(cx, |store, _| store.take_focus_request()));
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn transcript_failure_clears_opening_guard_and_allows_retry(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("transcript-retry");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.state.sessions.contains(&"s-1".to_string()))
    });
    door.fail_harness("transcript", "denied: transcript failed");
    store.update(cx, |store, cx| store.select_session("s-1", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("transcript failed"))
    });
    door.clear_harness_failure("transcript");
    store.update(cx, |store, cx| store.select_session("s-1", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-1"))
    });
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn terminal_run_replayed_from_snapshot_window_is_surfaced_once(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("snapshot-race");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.delay_command("runs", Duration::from_millis(250));
    door.set_workspaces(json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-race", "harness": "opencode", "title": "Race",
                      "ownership": "runtime", "running": true}]
    }]));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    // Wait until the slow runs request is in flight, then complete a run.
    pump(cx, &store, &events_rx, |_| door.request_count("runs") >= 1);
    door.push_attached(json!({
        "event": "run-state", "run": "run-late", "state": "completed",
        "session": "s-race", "workspace": work_text, "harness": "opencode",
        "background": false, "result": "late result", "error": null
    }));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.state.sessions.contains(&"s-race".to_string()))
            && door.request_count("subscribe") >= 1
    });
    store.update(cx, |store, cx| store.select_session("s-race", cx));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-race")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                        if text.contains("Recovered result from run run-late: late result"))
                })
        })
    });
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn user_prompt_attachments_are_sent_and_restored_into_the_bubble(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("attachments");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_transcript(vec![json!({
        "message": {"id": "m-u", "session": "s-1", "role": "user"},
        "parts": [
            {"id": "p-u-text", "payload": {"kind": "text", "text": "hata"}},
            {"id": "p-u-file", "payload": {
                "kind": "file",
                "url": "data:image/png;base64,aGVsbG8=",
                "filename": "ref.png"
            }}
        ]
    })]);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.state.sessions.contains(&"s-1".to_string()))
    });
    store.update(cx, |store, cx| store.select_session("s-1", cx));
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-1"))
    });
    let tile_key = store.update(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .find(|tile| tile.session_id.as_deref() == Some("s-1"))
            .expect("opened tile")
            .key
            .clone()
    });

    // A restored user file lives inside the user bubble rather than as its
    // own transcript image row.
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&tile_key).expect("tile");
        let (text, attachments) = tile
            .items
            .iter()
            .find_map(|item| match item.as_ref() {
                ChatItem::UserMessage {
                    text, attachments, ..
                } => Some((text.clone(), attachments.clone())),
                _ => None,
            })
            .expect("restored user bubble");
        assert_eq!(text, "hata");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].file_name, "ref.png");
        assert_eq!(&*attachments[0].data, b"hello");
        assert!(
            !tile
                .items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::Image { .. })),
            "the restored user file is not a standalone image row"
        );
    });

    // A follow-up with a file sends the bytes and shows them optimistically
    // while the composer's copy is cleared.
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&tile_key).unwrap().input = "ikinci".into();
        store.attach_file(
            &tile_key,
            "note.txt".into(),
            "text/plain".into(),
            b"hello".to_vec(),
            cx,
        );
        store.send_from_tile(&tile_key, cx);
    });
    pump(cx, &store, &events_rx, |_| {
        door.request_count("run-prompt") == 1
    });
    let frame = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt frame");
    assert_eq!(
        frame["attachments"],
        json!([{
            "filename": "note.txt",
            "mime": "text/plain",
            "data": "aGVsbG8="
        }]),
        "the composer attachment reaches the runtime"
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&tile_key).expect("tile");
        assert!(tile.attachments.is_empty(), "the composer chip is consumed");
        let optimistic = tile
            .items
            .iter()
            .rev()
            .find_map(|item| match item.as_ref() {
                ChatItem::UserMessage {
                    text, attachments, ..
                } if text == "ikinci" => Some(attachments.clone()),
                _ => None,
            })
            .expect("optimistic user bubble");
        assert_eq!(optimistic.len(), 1);
        assert_eq!(optimistic[0].file_name, "note.txt");
    });
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn ask_events_buffered_during_snapshot_window_replay_in_order(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("ask-snapshot-race");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.delay_command("runs", Duration::from_millis(250));
    door.set_workspaces(json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": false,
        "sessions": [{"id": "s-race", "harness": "opencode", "title": "Race",
                      "ownership": "runtime", "running": false}]
    }]));
    door.set_asks(json!({
        "asks": [{
            "id": "perm-old", "kind": "permission", "harness": "opencode",
            "directory": work_text, "session": "s-race", "owner_session": "s-race",
            "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }],
        "auto_allow": {"enabled": false, "instant": false,
            "default_min_seconds": 12, "default_max_seconds": 20,
            "away_min_seconds": 30, "away_max_seconds": 60,
            "workday_start_hour": 8, "lunch_start_hour": 12,
            "lunch_end_hour": 13, "off_hours_start_hour": 18}
    }));
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |_| door.request_count("runs") >= 1);
    // New ask arrives after the asks snapshot was taken; old ask resolves after
    // it was included. Both events must be buffered and replayed after snapshot.
    door.push_attached(json!({
        "event": "ask", "action": "asked",
        "ask": {
            "id": "perm-new", "kind": "permission", "harness": "opencode",
            "directory": work_text, "session": "s-race", "owner_session": "s-race",
            "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]}
        }
    }));
    door.push_attached(json!({
        "event": "ask", "action": "resolved",
        "resolution": {
            "id": "perm-old", "kind": "permission", "harness": "opencode",
            "session": "s-race", "owner_session": "s-race", "auto_answered": false,
            "outcome": {"kind": "permission", "decision": "once"},
            "resolved_by": "runtime"
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.state.sessions.contains(&"s-race".to_string()))
            && door.request_count("subscribe") >= 1
    });
    store.update(cx, |store, cx| store.select_session("s-race", cx));
    pump(cx, &store, &events_rx, |store| {
        store.open_tiles.iter().any(|tile| {
            tile.session_id.as_deref() == Some("s-race")
                && tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::Permission(p)
                        if p.id == "perm-new" && p.is_pending())
                })
        })
    });
    assert!(
        store.read_with(cx, |store, _| {
            store.open_tiles.iter().all(|tile| {
                !tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::Permission(p)
                        if p.id == "perm-old" && p.is_pending())
                })
            })
        }),
        "an ask resolved during the snapshot window does not reappear pending"
    );
    assert!(
        !store.read_with(cx, |store, _| store
            .tile_by_key(
                store
                    .open_tiles
                    .iter()
                    .find(|tile| tile.session_id.as_deref() == Some("s-race"))
                    .expect("tile")
                    .key
                    .as_str()
            )
            .is_some_and(|tile| tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-old")
            }))),
        "an ask resolved while parked is removed, not drawn as a stale card"
    );
    store.update(cx, |store, cx| {
        store.respond_permission("perm-new", "once", false, cx)
    });
    pump(cx, &store, &events_rx, |_| {
        door.requests().iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-new"
        })
    });
    let reply = door
        .requests()
        .into_iter()
        .rev()
        .find(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "reply_permission"
                && frame["params"]["request"] == "perm-new"
        })
        .expect("new ask reply");
    assert_eq!(reply["params"]["session"], "s-race");
    store.update(cx, |store, _| store.shutdown());
}

#[gpui::test]
fn open_session_gui_call_reveals_external_flow_session_as_live_tile(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("open-session-external");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let work = home.home.join("work");
    std::fs::create_dir_all(&work).expect("work");
    let work_text = work.to_string_lossy().to_string();
    let workspaces = json!([{
        "path": work_text, "name": "work", "general": false,
        "connected": true, "running": true,
        "sessions": [
            {"id": "s-flow", "harness": "opencode", "title": "warp-flow code abc",
             "ownership": "external", "running": true},
            {"id": "s-1", "harness": "opencode", "title": "Chat",
             "ownership": "runtime", "running": false}
        ]
    }]);
    let door = FakeDoor::start(&endpoint);
    door.filter_subscriptions(true);
    door.set_workspaces(workspaces.clone());
    door.set_transcript(vec![json!({
        "message": {"id": "m-flow", "session": "s-flow", "role": "assistant",
                    "provider": "openai", "model": "model-x"},
        "parts": [{"id": "p-flow", "payload": {"kind": "text", "text": "initial flow answer"}}]
    })]);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store.workspaces.iter().any(|workspace| {
            workspace.folder_path() == work_text
                && workspace.state.sessions.contains(&"s-1".to_string())
        })
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        0,
        "external Flow sessions never open tiles on their own"
    );

    door.push_gui_call("gui-open-bad", "open-session", json!({}));
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-open-bad")
    });
    assert_eq!(
        door.requests()
            .into_iter()
            .find(|frame| { frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-open-bad" })
            .and_then(|frame| frame.get("error").cloned()),
        Some(Value::String("invalid: session is required".to_string()))
    );

    door.push_gui_call(
        "gui-open-flow",
        "open-session",
        json!({
            "session": "s-flow",
            "harness": "opencode",
            "workspace": work_text,
            "title": "warp-flow code abc",
        }),
    );
    pump(cx, &store, &events_rx, |store| {
        store
            .open_tiles
            .iter()
            .any(|tile| tile.session_id.as_deref() == Some("s-flow"))
            && door
                .requests()
                .iter()
                .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-open-flow")
    });
    let reply = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-open-flow")
        .expect("open-session gui-reply");
    assert!(
        reply.get("error").is_none(),
        "open-session succeeded: {reply:?}"
    );
    assert_eq!(reply["result"]["session"], "s-flow");
    assert!(
        store.update(cx, |store, _| store.take_focus_request()),
        "a revealed debug session brings its window forward"
    );

    let tile_key = store.read_with(cx, |store, _| {
        let tile = store
            .open_tiles
            .iter()
            .find(|tile| tile.session_id.as_deref() == Some("s-flow"))
            .expect("debug tile");
        assert_eq!(tile.title, "warp-flow code abc");
        assert!(tile.items.iter().any(|item| {
            matches!(item.as_ref(), ChatItem::AssistantText { text, .. }
                if text.contains("initial flow answer"))
        }));
        assert_eq!(
            store.focused_tile.as_deref(),
            Some(tile.key.as_str()),
            "the revealed debug tile is focused"
        );
        tile.key.clone()
    });
    assert!(
        store.read_with(cx, |store, _| {
            store.workspaces.iter().any(|ws| {
                ws.folder_path() == work_text
                    && !ws.state.sessions.contains(&"s-flow".to_string())
                    && !ws.state.open_sessions.contains(&"s-flow".to_string())
                    && ws.chats.iter().all(|chat| chat.id != "s-flow")
            }) && store
                .ui
                .workspaces
                .iter()
                .all(|ws| !ws.open_sessions.contains(&"s-flow".to_string()))
        }),
        "revealed external session stays out of the sidebar and saved open_sessions"
    );

    // A fresh status push still lists the session as external; the revealed
    // session must not be pruned or have its live events filtered afterwards.
    door.push_attached(json!({"event": "status", "data": {"workspaces": workspaces}}));
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-flow",
        "type": "message", "data": {"id": "m-live", "role": "assistant"}
    }));
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-flow",
        "type": "part",
        "data": {
            "id": "p-live", "message_id": "m-live",
            "payload": {"kind": "text", "text": "live debug token"}
        }
    }));
    pump(cx, &store, &events_rx, |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::AssistantText { text, .. }
                    if text.contains("live debug token"))
            })
        })
    });

    // Calling open-session again focuses the existing tile instead of a duplicate.
    door.push_gui_call(
        "gui-open-again",
        "open-session",
        json!({"session": "s-flow", "harness": "opencode", "workspace": work_text}),
    );
    pump(cx, &store, &events_rx, |_| {
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "gui-reply" && frame["correlation"] == "gui-open-again")
    });
    assert_eq!(
        store.read_with(cx, |store, _| store
            .open_tiles
            .iter()
            .filter(|tile| tile.session_id.as_deref() == Some("s-flow"))
            .count()),
        1
    );

    // Only its owner prompts it: Enter here sends nothing and keeps the text.
    store.update(cx, |store, cx| {
        assert!(store.is_watched_session(Some("s-flow")));
        store.tile_by_key_mut(&tile_key).unwrap().input = "hi".into();
        store.send_from_tile(&tile_key, cx);
        assert_eq!(store.tile_by_key(&tile_key).unwrap().input, "hi");
    });
    assert_eq!(door.request_count("run-prompt"), 0);

    // Our own chat opened the same way stays an ordinary chat.
    door.push_gui_call("gui-open-own", "open-session", json!({"session": "s-1"}));
    pump(cx, &store, &events_rx, |store| {
        store.tile_for_session("s-1").is_some()
    });
    store.update(cx, |store, cx| {
        assert!(!store.is_watched_session(Some("s-1")));
        store.save_state();
        assert!(
            store
                .ui
                .workspaces
                .iter()
                .any(|ws| ws.open_sessions == ["s-1"]),
            "it is remembered for the next launch"
        );
        // A closed debug tile ends the watching.
        store.close_tile(&tile_key, cx);
        assert!(!store.is_watched_session(Some("s-flow")));
    });
    store.update(cx, |store, _| store.shutdown());
}

/// A retryable error re-sends the failed prompt a bounded number of times, and
/// a message queued meanwhile neither replaces it nor overtakes it. The frames
/// arrive in the runtime's own order: error, terminal run-state, idle.
#[gpui::test]
fn auto_retry_is_bounded_and_keeps_the_failed_prompt(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("auto-retry");
    init_runtime_theme(cx);
    let endpoint = home.home.join(".warp").join("agent");
    let door = FakeDoor::start(&endpoint);
    let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint, events_tx, timing());
    wait_attached(&events_rx);
    let sender = runtime.sender();
    let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow_sender()));
    pump(cx, &store, &events_rx, |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.state.sessions.contains(&"s-1".to_string()))
    });
    let tile_key = store.update(cx, |store, cx| {
        store.seed_probe_tile("/tmp/client-work", "s-1", "Retry", Vec::new(), false, cx)
    });
    let send = |cx: &mut TestAppContext, text: &str| {
        store.update(cx, |store, cx| {
            store.tile_by_key_mut(&tile_key).unwrap().input = text.into();
            store.send_from_tile(&tile_key, cx);
        });
    };
    let prompts = || -> Vec<String> {
        door.requests()
            .iter()
            .filter(|frame| frame["cmd"] == "run-prompt")
            .map(|frame| frame["prompt"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    send(cx, "first");
    send(cx, "second");

    for round in 1..=4usize {
        pump(cx, &store, &events_rx, |_| prompts().len() == round);
        assert_eq!(
            prompts(),
            vec!["first".to_string(); round],
            "the failed prompt is re-sent, never the queued one"
        );
        door.push_attached(json!({
            "event": "run-state", "run": format!("run-{round}"), "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-1",
            "workspace": "/tmp/client-work", "background": false,
            "accepted": true, "sent": true
        }));
        door.push_attached(json!({
            "event": "harness-event", "harness": "opencode", "session": "s-1",
            "type": "error", "data": {"message": format!("lost {round}"), "retryable": true}
        }));
        door.push_attached(json!({
            "event": "run-state", "run": format!("run-{round}"), "state": "failed",
            "owner": "runtime", "harness": "opencode", "session": "s-1",
            "workspace": "/tmp/client-work", "background": false,
            "accepted": true, "sent": true, "error": "lost"
        }));
        door.push_attached(json!({
            "event": "harness-event", "harness": "opencode", "session": "s-1",
            "type": "session-status", "data": {"state": "idle"}
        }));
        // A marker behind the four frames: once it lands, they all did.
        door.push_attached(json!({
            "event": "harness-event", "harness": "opencode", "session": "s-1",
            "type": "session-changed", "data": {"title": format!("round {round}")}
        }));
        pump(cx, &store, &events_rx, |store| {
            store
                .tile_by_key(&tile_key)
                .is_some_and(|tile| tile.title == format!("round {round}"))
        });
        cx.executor().advance_clock(Duration::from_secs(20));
    }
    // The fourth failure spent the budget: the error stands and the queue goes on.
    pump(cx, &store, &events_rx, |_| prompts().len() == 5);
    assert_eq!(prompts()[4], "second");
    cx.executor().advance_clock(Duration::from_secs(60));
    pump(cx, &store, &events_rx, |_| true);
    assert_eq!(prompts().len(), 5, "no further resend");
}
