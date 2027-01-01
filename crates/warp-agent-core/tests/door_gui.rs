//! T13 probe: exclusive GUI attach, focus, and UI-only command forwarding over
//! raw loopback sockets with a scratch runtime (no window, no legacy door).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use warp_agent_core::door::{DoorServer, GUI_DISCONNECTED, GUI_REQUIRED, GUI_TIMEOUT};
use warp_agent_core::harness::HarnessRegistry;
use warp_agent_core::runtime::{RuntimePaths, RuntimeService};

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-door-gui-{}-{tag}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    root
}

struct GuiEnv {
    rt: tokio::runtime::Runtime,
    root: PathBuf,
    runtime: RuntimeService,
    door: DoorServer,
}

impl GuiEnv {
    fn start(tag: &str) -> Self {
        Self::start_inner(tag, None)
    }

    /// A host whose index already holds one external session.
    fn start_with_session(tag: &str, harness: &str, session: &str) -> Self {
        let root = scratch(tag);
        std::fs::create_dir_all(root.join("state")).expect("state dir");
        let paths = RuntimePaths::under(root.join("state"));
        std::fs::write(
            &paths.runtime_state_file,
            json!({"schema_version": 1, "sessions": [{
                "harness": harness, "id": session, "title": "Flow step",
                "ownership": "external"}]})
            .to_string(),
        )
        .expect("runtime state");
        Self::start_at(root, None)
    }

    fn start_with_timeout(tag: &str, ui_timeout: Duration) -> Self {
        Self::start_inner(tag, Some(ui_timeout))
    }

    fn start_inner(tag: &str, ui_timeout: Option<Duration>) -> Self {
        Self::start_at(scratch(tag), ui_timeout)
    }

    fn start_at(root: PathBuf, ui_timeout: Option<Duration>) -> Self {
        let paths = RuntimePaths::under(root.join("state"));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let endpoint = root.join("endpoint");
        let (runtime, door) = rt.block_on(async move {
            let runtime = RuntimeService::with_paths(HarnessRegistry::new(), paths);
            let door = match ui_timeout {
                Some(ui_timeout) => {
                    DoorServer::start_with_ui_timeout(runtime.clone(), endpoint, ui_timeout)
                        .await
                        .expect("door starts")
                }
                None => DoorServer::start(runtime.clone(), endpoint)
                    .await
                    .expect("door starts"),
            };
            (runtime, door)
        });
        Self {
            rt,
            root,
            runtime,
            door,
        }
    }

    fn authed(&self) -> Wire {
        Wire::authed_at(self.door.port(), self.door.token())
    }

    fn shutdown(&self) {
        self.rt
            .block_on(self.door.shutdown())
            .expect("door shuts down");
    }
}

impl Drop for GuiEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Wire {
    writer: std::net::TcpStream,
    reader: BufReader<std::net::TcpStream>,
    next_id: u64,
    seen: Vec<Value>,
}

impl Wire {
    fn connect_to(port: u16) -> Wire {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect to door");
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(8)))
            .expect("write timeout");
        let reader = BufReader::new(stream.try_clone().expect("clone stream"));
        Wire {
            writer: stream,
            reader,
            next_id: 1,
            seen: Vec::new(),
        }
    }

    fn authed_at(port: u16, token: &str) -> Wire {
        let mut wire = Wire::connect_to(port);
        wire.say(&json!({"auth": token}));
        let welcome = wire.read_frame().expect("welcome frame");
        assert_eq!(welcome, json!({"ok": true}), "welcome frame");
        wire
    }

    fn say(&mut self, value: &Value) {
        self.write_raw(&format!("{value}\n"));
    }

    fn write_raw(&mut self, text: &str) {
        self.writer
            .write_all(text.as_bytes())
            .expect("socket write");
        self.writer.flush().expect("socket flush");
    }

    fn read_frame(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(
                serde_json::from_str(&line)
                    .unwrap_or_else(|error| panic!("door sent invalid JSON ({error}): {line:?}")),
            ),
            Err(error) => {
                if error.kind() == std::io::ErrorKind::ConnectionReset {
                    None
                } else {
                    panic!("door read failed: {error}")
                }
            }
        }
    }

    fn send_request(&mut self, id: u64, cmd: &str, params: Value) {
        let mut frame = json!({"id": id, "cmd": cmd});
        if let (Some(target), Some(extra)) = (frame.as_object_mut(), params.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        self.say(&frame);
    }

    fn read_until_id(&mut self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(index) = self
                .seen
                .iter()
                .position(|frame| frame.get("id").and_then(Value::as_u64) == Some(id))
            {
                return self.seen.remove(index);
            }
            assert!(
                Instant::now() < deadline,
                "answer id {id}; seen {:?}",
                self.seen
            );
            let Some(frame) = self.read_frame() else {
                panic!("connection closed before answer id {id}");
            };
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            self.seen.push(frame);
        }
    }

    fn read_until_event(&mut self, event: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(index) = self
                .seen
                .iter()
                .position(|frame| frame["event"] == event && predicate(frame))
            {
                return self.seen.remove(index);
            }
            assert!(
                Instant::now() < deadline,
                "push {event} within deadline; seen {:?}",
                self.seen
            );
            let Some(frame) = self.read_frame() else {
                panic!("connection closed before push {event}");
            };
            self.seen.push(frame);
        }
    }

    fn read_gui_calls(&mut self, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut calls = Vec::new();
        let mut index = 0;
        while index < self.seen.len() {
            if self.seen[index]["event"] == "gui-call" {
                calls.push(self.seen.remove(index));
            } else {
                index += 1;
            }
        }
        while calls.len() < count {
            assert!(
                Instant::now() < deadline,
                "gui-call count {count}; seen {:?}",
                self.seen
            );
            let Some(frame) = self.read_frame() else {
                panic!("connection closed before gui-call {count}");
            };
            if frame["event"] == "gui-call" {
                calls.push(frame);
            } else {
                self.seen.push(frame);
            }
        }
        calls
    }

    fn call(&mut self, cmd: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_request(id, cmd, params);
        self.read_until_id(id)
    }

    fn call_ok(&mut self, cmd: &str, params: Value) -> Value {
        let frame = self.call(cmd, params);
        assert_eq!(frame["ok"], true, "{cmd} answer: {frame}");
        frame
    }

    fn call_err(&mut self, cmd: &str, params: Value) -> String {
        let frame = self.call(cmd, params);
        assert_eq!(frame["ok"], false, "{cmd} should fail: {frame}");
        frame["error"]
            .as_str()
            .unwrap_or_else(|| panic!("error string: {frame}"))
            .to_string()
    }
}

#[test]
fn gui_attach_is_exclusive_and_disconnect_returns_to_gui_required() {
    let env = GuiEnv::start("exclusive");
    let mut gui = env.authed();
    gui.call_ok("subscribe", json!({"subscription": "gui-stream"}));
    let before = gui.call_ok("status", json!({}));
    assert_eq!(before["gui_attached"], false);

    let attached = gui.call_ok("gui-attach", json!({}));
    assert_eq!(attached["attached"], true, "{attached}");
    let pushed = gui.read_until_event("status", |frame| frame["data"]["gui_attached"] == true);
    assert_eq!(pushed["data"]["gui_attached"], true);

    let mut other = env.authed();
    other.call_ok("subscribe", json!({"subscription": "monitor"}));
    assert_eq!(other.call_ok("status", json!({}))["gui_attached"], true);
    let second = other.call("gui-attach", json!({}));
    assert_eq!(second["ok"], false, "{second}");
    let error = second["error"].as_str().expect("error");
    assert!(
        error.starts_with("gui-already-attached"),
        "stable prefix: {error}"
    );
    let focus = gui.read_until_event("focus", |_| true);
    assert_eq!(focus["event"], "focus");
    assert_eq!(other.call_ok("status", json!({}))["gui_attached"], true);

    drop(gui);
    let detached = other.read_until_event("status", |frame| frame["data"]["gui_attached"] == false);
    assert_eq!(detached["data"]["gui_attached"], false);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = other.call_ok("status", json!({}));
        if status["gui_attached"] == false {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "GUI disconnect clears attachment"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        other.call_err("open-workspace", json!({"path": "/tmp/nowhere"})),
        GUI_REQUIRED
    );
    assert_eq!(
        other.call_err("new-chat", json!({"workspace": "/tmp/nowhere"})),
        GUI_REQUIRED
    );
    assert!(
        !env.runtime.is_shutdown(),
        "GUI close does not stop the runtime"
    );
    let ping = other.call_ok("ping", json!({}));
    assert_eq!(ping["version"], 4);

    let reattached = other.call_ok("gui-attach", json!({}));
    assert_eq!(reattached["attached"], true);
    assert_eq!(other.call_ok("status", json!({}))["gui_attached"], true);
    env.shutdown();
}

#[test]
fn ui_commands_forward_all_fields_and_gui_replies_resolve_callers() {
    let env = GuiEnv::start("forwarding");
    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();

    caller.say(&json!({
        "id": 7,
        "cmd": "open-workspace",
        "path": "/tmp/work",
        "workspace": "/tmp/work",
        "extra": "keep-me",
        "nested": {"a": 1},
    }));
    let call = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-workspace");
    let correlation = call["correlation"].as_str().expect("string correlation");
    assert!(!correlation.is_empty());
    assert!(
        call.get("id").is_none(),
        "a push never carries the caller's answer id: {call}"
    );
    assert_eq!(call["cmd"], "open-workspace");
    assert_eq!(call["path"], "/tmp/work");
    assert_eq!(call["extra"], "keep-me");
    assert_eq!(call["nested"]["a"], 1);
    assert_eq!(call["params"]["path"], "/tmp/work");
    assert_eq!(call["params"]["workspace"], "/tmp/work");
    assert_eq!(call["params"]["extra"], "keep-me");
    assert_eq!(call["params"]["nested"]["a"], 1);
    assert!(call["params"].get("id").is_none());
    assert!(call["params"].get("cmd").is_none());

    gui.send_request(
        50,
        "gui-reply",
        json!({"correlation": correlation, "result": {"workspace": "/tmp/work"}}),
    );
    let ack = gui.read_until_id(50);
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(ack["correlation"], correlation);
    let answer = caller.read_until_id(7);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["id"], 7);
    assert_eq!(answer["workspace"], "/tmp/work");

    caller.say(&json!({
        "id": 8,
        "cmd": "  new-chat  ",
        "workspace": "/tmp/work",
        "prefill": "hello",
        "auto_send": true,
        "model": "chosen",
        "variant": "high",
        "harness": "fake",
        "extra": "keep-me-too",
    }));
    let call = gui.read_until_event("gui-call", |frame| frame["cmd"] == "new-chat");
    assert_eq!(call["cmd"], "new-chat", "forwarded cmd is normalized");
    let correlation = call["correlation"].as_str().expect("string correlation");
    assert!(call.get("id").is_none());
    for key in [
        "workspace",
        "prefill",
        "auto_send",
        "model",
        "variant",
        "harness",
    ] {
        assert_eq!(call["params"][key], call[key], "field {key} preserved");
    }
    assert_eq!(call["params"]["extra"], "keep-me-too");
    gui.send_request(
        51,
        "gui-reply",
        json!({"correlation": correlation, "error": "invalid: folder does not exist"}),
    );
    let ack = gui.read_until_id(51);
    assert_eq!(ack["ok"], true, "a GUI error reply is still acked: {ack}");
    let answer = caller.read_until_id(8);
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["id"], 8);
    assert_eq!(answer["error"], "invalid: folder does not exist");
    env.shutdown();
}

#[test]
fn open_session_proxies_to_gui_and_validates_session_and_attachment() {
    let env = GuiEnv::start_with_session("open-session", "opencode-v2", "s-flow");
    let mut unattached_caller = env.authed();
    assert_eq!(
        unattached_caller.call_err(
            "open-session",
            json!({"session": "s-flow", "harness": "opencode"}),
        ),
        GUI_REQUIRED
    );

    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();
    assert!(
        caller
            .call_err("open-session", json!({"harness": "opencode"}))
            .starts_with("invalid:")
    );
    for request in [
        json!({"session": "s-gone"}),
        json!({"session": "s-flow", "harness": "opencode"}),
    ] {
        assert!(
            caller
                .call_err("open-session", request)
                .starts_with("not-found: session"),
            "a session nobody can read is not opened"
        );
    }

    caller.say(&json!({
        "id": 21,
        "cmd": "open-session",
        "session": "s-flow",
        "harness": "opencode-v2",
        "workspace": "/tmp/worktree",
        "title": "warp-flow code",
    }));
    let call = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-session");
    let correlation = call["correlation"].as_str().expect("string correlation");
    assert!(
        call.get("id").is_none(),
        "push never carries caller id: {call}"
    );
    assert_eq!(call["params"]["session"], "s-flow");
    assert_eq!(call["params"]["harness"], "opencode-v2");
    assert_eq!(call["params"]["workspace"], "/tmp/worktree");
    assert_eq!(call["params"]["title"], "warp-flow code");

    gui.send_request(
        70,
        "gui-reply",
        json!({"correlation": correlation, "result": {"session": "s-flow", "tile": "t3"}}),
    );
    assert_eq!(gui.read_until_id(70)["ok"], true);
    let answer = caller.read_until_id(21);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["session"], "s-flow");
    assert_eq!(answer["tile"], "t3");
    env.shutdown();
}

#[test]
fn concurrent_gui_calls_and_out_of_order_replies_stay_isolated() {
    let env = GuiEnv::start("concurrent");
    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut first = env.authed();
    let mut second = env.authed();

    // Same request id on two connections; correlations must stay unique.
    first.say(&json!({
        "id": 1,
        "cmd": "open-workspace",
        "path": "/tmp/first",
    }));
    second.say(&json!({
        "id": 1,
        "cmd": "new-chat",
        "workspace": "/tmp/second",
        "prefill": "hi",
    }));
    let calls = gui.read_gui_calls(2);
    let first_call = calls
        .iter()
        .find(|call| call["cmd"] == "open-workspace")
        .expect("first call");
    let second_call = calls
        .iter()
        .find(|call| call["cmd"] == "new-chat")
        .expect("second call");
    let first_correlation = first_call["correlation"].as_str().unwrap().to_string();
    let second_correlation = second_call["correlation"].as_str().unwrap().to_string();
    assert_ne!(first_correlation, second_correlation);

    // Focus push while calls are pending must not corrupt the GUI's reads.
    let mut third = env.authed();
    let attached_again = third.call("gui-attach", json!({}));
    assert_eq!(attached_again["ok"], false);
    let focus = gui.read_until_event("focus", |_| true);
    assert_eq!(focus["event"], "focus");

    // Reply in reverse order; each caller gets only its own result.
    gui.send_request(
        60,
        "gui-reply",
        json!({"correlation": second_correlation, "result": {"tile": "tile-2"}}),
    );
    let ack = gui.read_until_id(60);
    assert_eq!(ack["ok"], true);
    let answer = second.read_until_id(1);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["tile"], "tile-2");

    gui.send_request(
        61,
        "gui-reply",
        json!({"correlation": first_correlation, "result": {"workspace": "/tmp/first"}}),
    );
    let ack = gui.read_until_id(61);
    assert_eq!(ack["ok"], true);
    let answer = first.read_until_id(1);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["workspace"], "/tmp/first");

    // Duplicate and unknown correlations are safely rejected.
    gui.send_request(
        62,
        "gui-reply",
        json!({"correlation": first_correlation, "result": {"workspace": "/tmp/again"}}),
    );
    let duplicate = gui.read_until_id(62);
    assert_eq!(duplicate["ok"], false);
    assert!(
        duplicate["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("not-found:")),
        "{duplicate}"
    );
    gui.send_request(
        63,
        "gui-reply",
        json!({"correlation": "gui-call-missing", "result": {"workspace": "/tmp/unknown"}}),
    );
    let unknown = gui.read_until_id(63);
    assert_eq!(unknown["ok"], false);
    assert!(
        unknown["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("not-found:")),
        "{unknown}"
    );
    // The callers were resolved exactly once and remain usable.
    assert_eq!(first.call_ok("ping", json!({}))["version"], 4);
    assert_eq!(second.call_ok("ping", json!({}))["version"], 4);
    assert_eq!(gui.call_ok("status", json!({}))["gui_attached"], true);
    env.shutdown();
}

#[test]
fn mid_call_gui_disconnect_answers_gui_disconnected_and_clears_attachment() {
    let env = GuiEnv::start("disconnect");
    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();
    caller.say(&json!({"id": 9, "cmd": "open-workspace", "path": "/tmp/lost"}));
    let _ = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-workspace");
    drop(gui);
    let answer = caller.read_until_id(9);
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(answer["id"], 9);
    assert_eq!(answer["error"], GUI_DISCONNECTED);

    let mut other = env.authed();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if other.call_ok("status", json!({}))["gui_attached"] == false {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "attachment cleared after mid-call drop"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        other.call_err("new-chat", json!({"workspace": "/tmp/lost"})),
        GUI_REQUIRED
    );
    assert!(!env.runtime.is_shutdown());
    env.shutdown();
}

#[test]
fn timed_out_ui_call_cleans_up_and_late_reply_is_harmless() {
    let env = GuiEnv::start_with_timeout("timeout", Duration::from_millis(250));
    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();
    caller.say(&json!({"id": 11, "cmd": "open-workspace", "path": "/tmp/slow"}));
    let call = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-workspace");
    let correlation = call["correlation"]
        .as_str()
        .expect("correlation")
        .to_string();

    let answer = caller.read_until_id(11);
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(answer["error"], GUI_TIMEOUT, "bounded named timeout");

    // A late reply to the timed-out call is safely rejected and never resolves
    // the original caller a second time.
    gui.send_request(
        70,
        "gui-reply",
        json!({"correlation": correlation, "result": {"workspace": "/tmp/slow"}}),
    );
    let late = gui.read_until_id(70);
    assert_eq!(late["ok"], false, "{late}");
    assert!(
        late["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("not-found:")),
        "{late}"
    );
    assert_eq!(caller.call_ok("ping", json!({}))["version"], 4);
    assert_eq!(gui.call_ok("status", json!({}))["gui_attached"], true);

    // The GUI connection remains usable for the next proxied call.
    caller.say(&json!({"id": 12, "cmd": "open-workspace", "path": "/tmp/next"}));
    let call = gui.read_until_event("gui-call", |frame| frame["path"] == "/tmp/next");
    let correlation = call["correlation"].as_str().expect("correlation");
    gui.send_request(
        71,
        "gui-reply",
        json!({"correlation": correlation, "result": {"workspace": "/tmp/next"}}),
    );
    assert_eq!(gui.read_until_id(71)["ok"], true);
    let answer = caller.read_until_id(12);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["workspace"], "/tmp/next");
    env.shutdown();
}

#[test]
fn unauthorized_and_malformed_gui_replies_leave_the_pending_call_unresolved() {
    let env = GuiEnv::start("bad-replies");
    let mut gui = env.authed();
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();
    caller.say(&json!({"id": 20, "cmd": "open-workspace", "path": "/tmp/real"}));
    let call = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-workspace");
    let correlation = call["correlation"]
        .as_str()
        .expect("correlation")
        .to_string();

    // A non-attached connection cannot spoof a reply for a pending call.
    let mut bystander = env.authed();
    bystander.send_request(
        80,
        "gui-reply",
        json!({"correlation": correlation, "result": {"workspace": "/tmp/spoof"}}),
    );
    let spoof = bystander.read_until_id(80);
    assert_eq!(spoof["ok"], false, "{spoof}");

    // Malformed replies from the GUI connection are rejected and keep the
    // pending call parked.
    let malformed = [
        json!({"result": {"workspace": "/tmp/a"}}),
        json!({"correlation": "", "result": {"workspace": "/tmp/b"}}),
        json!({"correlation": correlation}),
        json!({"correlation": correlation, "error": 5}),
    ];
    for (index, reply) in malformed.into_iter().enumerate() {
        let id = 81 + index as u64;
        gui.send_request(id, "gui-reply", reply);
        let ack = gui.read_until_id(id);
        assert_eq!(ack["ok"], false, "malformed reply {index}: {ack}");
    }

    // The real GUI reply still resolves the caller with its real result.
    gui.send_request(
        90,
        "gui-reply",
        json!({"correlation": correlation, "result": {"workspace": "/tmp/real"}}),
    );
    let ack = gui.read_until_id(90);
    assert_eq!(ack["ok"], true, "{ack}");
    let answer = caller.read_until_id(20);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["workspace"], "/tmp/real");
    env.shutdown();
}

#[test]
fn graceful_shutdown_with_attached_gui_and_pending_call_is_bounded() {
    let env = GuiEnv::start("shutdown-gui");
    let mut gui = env.authed();
    gui.call_ok("subscribe", json!({"subscription": "gui"}));
    gui.call_ok("gui-attach", json!({}));
    let mut caller = env.authed();
    caller.say(&json!({"id": 30, "cmd": "open-workspace", "path": "/tmp/pending"}));
    let _ = gui.read_until_event("gui-call", |frame| frame["cmd"] == "open-workspace");

    let mut stopper = env.authed();
    let answer = stopper.call_ok("shutdown", json!({}));
    assert_eq!(answer["shutting_down"], true);
    drop(stopper);

    let started = Instant::now();
    let mut gui_closed = false;
    loop {
        let Some(frame) = gui.read_frame() else { break };
        if frame["event"] == "subscribe-closed" {
            assert_eq!(frame["reason"], "app shutting down");
            gui_closed = true;
        }
    }
    assert!(
        gui_closed,
        "attached GUI receives subscribe-closed on shutdown"
    );
    let mut caller_closed = false;
    loop {
        let Some(frame) = caller.read_frame() else {
            break;
        };
        if frame["event"] == "subscribe-closed" {
            caller_closed = true;
            continue;
        }
        if frame.get("id") == Some(&json!(30)) {
            assert_eq!(
                frame["ok"], false,
                "pending caller never gets false success: {frame}"
            );
        }
    }
    assert!(
        caller_closed,
        "pending caller connection closes on shutdown"
    );
    env.rt
        .block_on(env.door.wait())
        .expect("shutdown finishes with GUI and pending call");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "shutdown bounded: {:?}",
        started.elapsed()
    );
}

#[test]
fn close_gui_attach_race_never_leaves_a_stale_attachment() {
    let env = GuiEnv::start("attach-race");
    let mut monitor = env.authed();
    for _ in 0..80 {
        let mut gui = env.authed();
        gui.say(&json!({"id": 1, "cmd": "gui-attach"}));
        drop(gui);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = monitor.call_ok("status", json!({}));
            if status["gui_attached"] == false {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "stale gui_attached after attach/close race"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    env.shutdown();
}
