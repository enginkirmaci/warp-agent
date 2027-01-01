//! T12 probe: protocol-4 door over raw loopback sockets, a scratch runtime and
//! a fake harness. No GPUI, legacy net thread or legacy door relay is used.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use async_channel::Sender;
use serde_json::{Value, json};
use warpui_kit_platform::door::MAX_LINE;

use warp_agent_core::door::{DoorServer, PROTOCOL};
use warp_agent_core::harness::test_support::{FakeCreateGate, FakeHarness, FakeSendGate};
use warp_agent_core::harness::{
    ConnectionKind, FileSnapshot, FormAnswer, FormField, FormFieldKind, FormRequest, Harness,
    HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent, HarnessId,
    HarnessRegistry, HistoryMessage, HistoryPart, InstanceScope, MessageRole, MessageSnapshot,
    Model, PartPayload, PartSnapshot, PermissionDecision, PermissionRequest, Prompt, SessionId,
    SessionState, SessionSummary,
};
use warp_agent_core::runtime::{RuntimePaths, RuntimeService, SessionOwnership};

const WORKSPACE: &str = "fake-door";
const PROMPT_SECRET: &str = "door-prompt-secret-8f3a";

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
            label: "Fake door harness",
            default_executable: "fake-door",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("fake descriptor registers");
    (registry, HarnessId::new(WORKSPACE))
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-door-wire-{}-{tag}-{}",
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

fn summary(id: &str, directory: &Path) -> SessionSummary {
    SessionSummary {
        id: SessionId::new(id),
        title: "Door chat".into(),
        parent: None,
        directory: Some(directory.to_path_buf()),
        updated_ms: 10,
        created_ms: 5,
        running: false,
        origin: None,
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

#[derive(Clone)]
struct Records {
    prompt_calls: Arc<Mutex<Vec<(SessionId, Prompt)>>>,
    permission_replies: Arc<Mutex<Vec<(SessionId, String, PermissionDecision)>>>,
    form_replies: Arc<Mutex<Vec<(SessionId, String, FormAnswer)>>>,
}

struct DoorEnv {
    rt: tokio::runtime::Runtime,
    root: PathBuf,
    workspace: PathBuf,
    paths: RuntimePaths,
    runtime: RuntimeService,
    door: DoorServer,
    sender: Sender<HarnessEvent>,
    records: Records,
}

impl DoorEnv {
    fn start(tag: &str) -> Self {
        Self::start_with(tag, |fake, _| fake)
    }

    fn start_with(tag: &str, configure: impl FnOnce(FakeHarness, &Path) -> FakeHarness) -> Self {
        let root = scratch(tag);
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let paths = RuntimePaths::under(root.join("state"));
        let (registry, harness) = registry();
        let fake = configure(
            FakeHarness::new(WORKSPACE)
                .scoped(workspace.clone())
                .seed_session(summary("s-1", &workspace))
                .seed_models(vec![Model {
                    key: "provider/model-a".into(),
                    provider: "provider".into(),
                    variants: vec!["low".into(), "high".into()],
                    context_limit: 4096,
                }])
                .with_turn_observation(warp_agent_core::harness::TurnObservation::active()),
            &workspace,
        );
        let sender = fake.event_sender();
        let records = Records {
            prompt_calls: Arc::clone(&fake.prompt_calls),
            permission_replies: Arc::clone(&fake.permission_replies),
            form_replies: Arc::clone(&fake.form_replies),
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let endpoint = root.join("endpoint");
        let start_paths = paths.clone();
        let start_workspace = workspace.clone();
        let (runtime, door) = rt.block_on(async move {
            let runtime = RuntimeService::with_paths(registry, start_paths);
            runtime
                .register_instance(Box::new(fake))
                .expect("fake instance registers");
            runtime
                .refresh_sessions(&harness, Some(&start_workspace))
                .await
                .expect("initial session index");
            let door = DoorServer::start(runtime.clone(), endpoint)
                .await
                .expect("door starts");
            (runtime, door)
        });
        Self {
            rt,
            root,
            workspace,
            paths,
            runtime,
            door,
            sender,
            records,
        }
    }

    fn connect(&self) -> Wire {
        let stream =
            std::net::TcpStream::connect(("127.0.0.1", self.door.port())).expect("connect to door");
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
            seen_pushes: Vec::new(),
        }
    }

    fn authed(&self) -> Wire {
        Wire::authed_at(self.door.port(), self.door.token())
    }

    fn prompt_count(&self) -> usize {
        self.records
            .prompt_calls
            .lock()
            .expect("prompt calls")
            .len()
    }

    fn send(&self, event: HarnessEvent) {
        self.sender.try_send(event).expect("fake event sends");
    }

    fn complete_turn(&self, session: &str, answer: &str) {
        self.send(HarnessEvent::SessionStatus {
            session: SessionId::new(session),
            state: SessionState::Busy,
        });
        self.send(HarnessEvent::MessageSnapshot {
            message: message("msg-door", session, MessageRole::Assistant),
        });
        self.send(HarnessEvent::PartSnapshot {
            part: text_part("part-door", session, "msg-door", answer),
        });
        self.send(HarnessEvent::SessionStatus {
            session: SessionId::new(session),
            state: SessionState::Idle,
        });
    }

    fn shutdown(&self) {
        let result = self.rt.block_on(self.door.shutdown());
        result.expect("door shuts down");
    }
}

impl Drop for DoorEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Wire {
    writer: std::net::TcpStream,
    reader: BufReader<std::net::TcpStream>,
    next_id: u64,
    seen_pushes: Vec<Value>,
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
            seen_pushes: Vec::new(),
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

    fn request(&mut self, id: u64, cmd: &str, params: Value) -> Value {
        let mut frame = json!({"id": id, "cmd": cmd});
        if let (Some(target), Some(extra)) = (frame.as_object_mut(), params.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        self.say(&frame);
        loop {
            let frame = self.read_frame().expect("answer frame");
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            self.seen_pushes.push(frame);
        }
    }

    fn read_until_id(&mut self, id: u64) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(index) = self
                .seen_pushes
                .iter()
                .position(|frame| frame.get("id").and_then(Value::as_u64) == Some(id))
            {
                return self.seen_pushes.remove(index);
            }
            assert!(std::time::Instant::now() < deadline, "answer id {id}");
            let Some(frame) = self.read_frame() else {
                panic!("connection closed before answer id {id}");
            };
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
            self.seen_pushes.push(frame);
        }
    }

    fn call(&mut self, cmd: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.request(id, cmd, params)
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

    fn read_until_event(&mut self, wanted: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(index) = self
                .seen_pushes
                .iter()
                .position(|frame| frame["event"] == wanted && predicate(frame))
            {
                return self.seen_pushes.remove(index);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "push {wanted} within deadline; seen {:?}",
                self.seen_pushes
            );
            let Some(frame) = self.read_frame() else {
                panic!("connection closed before {wanted}");
            };
            self.seen_pushes.push(frame);
        }
    }

    fn expect_eof(&mut self) {
        let frame = self.read_frame();
        assert!(frame.is_none(), "expected EOF, got {frame:?}");
    }
}

fn relative_from_cwd(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().expect("current dir");
    let cwd: Vec<_> = cwd.components().collect();
    let target: Vec<_> = path.components().collect();
    let common = cwd
        .iter()
        .zip(target.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut relative = PathBuf::new();
    for _ in common..cwd.len() {
        relative.push("..");
    }
    for component in &target[common..] {
        relative.push(component.as_os_str());
    }
    relative
}

#[test]
fn auth_framing_malformed_reserved_unknown_and_oversized_are_enforced() {
    let env = DoorEnv::start("framing");
    // Wrong token: auth error then close.
    let mut wrong = env.connect();
    wrong.say(&json!({"auth": "wrong"}));
    assert_eq!(
        wrong.read_frame(),
        Some(json!({"ok": false, "error": "auth"}))
    );
    wrong.expect_eof();

    let mut malformed_auth = env.connect();
    malformed_auth.write_raw("not-json\n");
    assert_eq!(
        malformed_auth.read_frame(),
        Some(json!({"ok": false, "error": "auth"}))
    );
    malformed_auth.expect_eof();

    let mut wire = env.authed();
    wire.write_raw("{not json\n");
    let bad = wire.read_frame().expect("bad frame answer");
    assert_eq!(bad["id"], 0);
    assert_eq!(bad["ok"], false);
    assert!(
        bad["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("invalid:")),
        "{bad}"
    );
    wire.say(&json!({"cmd": "ping"}));
    let missing_id = wire.read_frame().expect("missing id answer");
    assert_eq!(missing_id["id"], 0);
    assert_eq!(missing_id["ok"], false);
    wire.say(&json!({"id": 70}));
    let missing_cmd = wire.read_frame().expect("missing cmd answer");
    assert_eq!(missing_cmd["id"], 70);
    assert_eq!(missing_cmd["ok"], false);
    assert!(
        missing_cmd["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid:")
    );
    wire.say(&json!({"id": 71, "cmd": "ping", "ok": true}));
    let reserved = wire.read_frame().expect("reserved frame answer");
    assert_eq!(reserved["id"], 71);
    assert_eq!(reserved["ok"], false);
    assert!(
        reserved["error"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("reserved")
    );
    let unknown = wire.call_err("bogus", json!({}));
    assert!(unknown.starts_with("invalid:"), "{unknown}");
    assert!(unknown.contains("unknown command"), "{unknown}");
    let ping = wire.call_ok("ping", json!({}));
    assert_eq!(ping["version"], PROTOCOL);
    assert_eq!(ping["version"], 4);
    assert_eq!(ping["app"], "warp-agent");

    // A line over MAX_LINE drops the connection with no answer.
    let mut oversized = env.authed();
    let mut line = vec![b'x'; MAX_LINE + 1];
    line.push(b'\n');
    oversized.writer.write_all(&line).expect("oversize write");
    oversized.writer.flush().expect("oversize flush");
    oversized.expect_eof();

    env.shutdown();
}

/// An answer or push the client would hang up on never goes out: a transcript
/// gives up its oldest attachment bytes, anything else becomes a named error.
#[test]
fn an_oversize_answer_or_push_keeps_the_connection() {
    let file = |index: usize| HistoryMessage {
        message: message(&format!("m-{index}"), "s-1", MessageRole::User),
        parts: vec![HistoryPart {
            id: format!("p-{index}"),
            payload: PartPayload::File(FileSnapshot {
                url: format!("data:image/png;base64,{}", "A".repeat(3 * 1024 * 1024)),
                filename: format!("shot-{index}.png"),
            }),
        }],
    };
    let env = DoorEnv::start_with("oversize-files", |fake, _| {
        fake.seed_transcript((0..4).map(file).collect())
    });
    let mut wire = env.authed();
    let read = json!({"method": "transcript",
        "params": {"harness": WORKSPACE, "session": "s-1", "directory": env.workspace}});
    let answer = wire.call_ok("harness", read.clone());
    let kept: Vec<bool> = (0..4)
        .map(|index| {
            let payload = &answer["messages"][index]["parts"][0]["payload"];
            assert_eq!(payload["filename"], format!("shot-{index}.png"));
            !payload["url"].as_str().expect("url").is_empty()
        })
        .collect();
    assert_eq!(kept, [false, false, true, true], "the newest files stay");

    wire.call_ok("subscribe", json!({"subscription": "all"}));
    env.send(HarnessEvent::PartSnapshot {
        part: text_part("huge", "s-1", "m-9", &"x".repeat(MAX_LINE)),
    });
    env.send(HarnessEvent::PartSnapshot {
        part: text_part("small", "s-1", "m-9", "next"),
    });
    let next = wire.read_until_event("harness-event", |frame| {
        frame["type"]
            .as_str()
            .is_some_and(|kind| kind.contains("part"))
    });
    assert!(next.to_string().contains("small"), "{next}");
    env.shutdown();

    let env = DoorEnv::start_with("oversize-text", |fake, _| {
        fake.seed_transcript(vec![HistoryMessage {
            message: message("m-1", "s-1", MessageRole::Assistant),
            parts: vec![HistoryPart {
                id: "p-1".into(),
                payload: PartPayload::Text("x".repeat(MAX_LINE)),
            }],
        }])
    });
    let mut wire = env.authed();
    let mut read = read;
    read["params"]["directory"] = json!(env.workspace);
    let error = wire.call_err("harness", read);
    assert!(error.starts_with("unavailable:"), "{error}");
    wire.call_ok("ping", json!({}));
    env.shutdown();
}

#[test]
fn ping_status_models_settings_and_gui_required_work_headless() {
    let env = DoorEnv::start("commands");
    let mut wire = env.authed();

    let ping = wire.call_ok("ping", json!({}));
    assert_eq!(ping["version"], 4);
    assert_eq!(ping["app"], "warp-agent");

    let status = wire.call_ok("status", json!({}));
    assert_eq!(status["gui_attached"], false);
    assert!(
        status["workspaces"]
            .as_array()
            .expect("workspaces")
            .iter()
            .any(|workspace| workspace["path"] == env.workspace.to_string_lossy().as_ref()),
        "{status}"
    );
    assert!(
        status["harnesses"]
            .as_array()
            .expect("harnesses")
            .iter()
            .any(|harness| harness["id"] == WORKSPACE),
        "{status}"
    );
    assert_eq!(status["runs"]["total"], 0);
    assert_eq!(status["runs"]["active"], 0);

    let models = wire.call_ok("models", json!({"harness": WORKSPACE, "refresh": true}));
    assert_eq!(models["models"], json!(["provider/model-a"]));
    assert_eq!(models["catalog"][0]["harness"], WORKSPACE);
    assert_eq!(models["catalog"][0]["variants"], json!(["low", "high"]));
    assert!(
        models["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|harness| harness["id"] == WORKSPACE),
        "{models}"
    );
    let cached = wire.call_ok("models", json!({"harness": WORKSPACE}));
    assert_eq!(cached["models"], json!(["provider/model-a"]));
    let refresh_error = wire.call_err("models", json!({"refresh": true}));
    assert!(refresh_error.starts_with("invalid:"), "{refresh_error}");

    let settings = wire.call_ok("settings", json!({}));
    let mut body = settings["settings"].clone();
    assert!(body.is_object(), "settings object: {settings}");
    body["reduce_motion"] = json!(true);
    let saved = wire.call_ok("settings-set", json!({"settings": body}));
    assert_eq!(saved["settings"]["reduce_motion"], true);
    let in_memory = env.rt.block_on(env.runtime.settings()).expect("settings");
    assert!(in_memory.reduce_motion);
    let mut invalid = body.clone();
    invalid["auto_allow_default_min_seconds"] = json!(999);
    let error = wire.call_err("settings-set", json!({"settings": invalid}));
    assert!(error.starts_with("invalid:"), "{error}");

    for command in ["open-workspace", "new-chat"] {
        let error = wire.call_err(
            command,
            json!({"path": env.workspace, "workspace": env.workspace, "prefill": "hello"}),
        );
        assert_eq!(
            error, "gui-required: no Warp Agent window is attached",
            "{command}"
        );
    }
    assert_eq!(wire.call_ok("status", json!({}))["gui_attached"], false);

    env.shutdown();
}

#[test]
fn run_prompt_is_immediate_durable_idempotent_and_queryable_across_reconnect() {
    // The finished background run retires the session it created, so the run
    // cancelled below needs another one to be created.
    let env = DoorEnv::start_with("runs", |fake, workspace| {
        fake.seed_session(summary("s-2", workspace))
    });
    let mut wire = env.authed();
    let sub = wire.call_ok("subscribe", json!({"subscription": "sub-all"}));
    assert_eq!(sub["subscription"], "sub-all");

    let first = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "model": "chosen-model",
            "variant": "high",
            "background": true,
            "idempotency": "door-key-1",
        }),
    );
    let run_id = first["run"].as_str().expect("opaque run id").to_string();
    assert!(!run_id.is_empty());
    assert!(!run_id.chars().all(|ch| ch.is_ascii_digit()));
    assert!(
        matches!(first["state"].as_str(), Some("queued" | "running")),
        "{first}"
    );
    assert!(!first.to_string().contains(PROMPT_SECRET));
    let duplicate = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "another wording",
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "idempotency": "door-key-1",
        }),
    );
    assert_eq!(duplicate["run"], run_id, "idempotency key dedupes");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        env.prompt_count(),
        1,
        "the duplicate never sends a second prompt"
    );

    let snapshot = wire.call_ok("run", json!({"run": run_id}));
    assert_eq!(snapshot["run"], run_id);
    assert_eq!(snapshot["harness"], WORKSPACE);
    assert_eq!(snapshot["model"], "chosen-model");
    assert_eq!(snapshot["variant"], "high");
    assert_eq!(snapshot["background"], true);
    assert_eq!(
        snapshot["workspace"],
        env.workspace.to_string_lossy().as_ref()
    );
    assert!(snapshot["created_at"].is_i64());
    assert!(snapshot["updated_at"].is_i64());
    assert_eq!(snapshot["recovery_attempts"], 0);
    assert!(snapshot.get("prompt").is_none());
    assert!(!snapshot.to_string().contains(PROMPT_SECRET));

    let list = wire.call_ok("runs", json!({}));
    let entries = list["runs"].as_array().expect("runs array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["run"], run_id);
    assert!(entries[0].get("prompt").is_none());
    assert!(entries[0].get("result").is_none());
    assert!(!list.to_string().contains(PROMPT_SECRET));
    let limited = wire.call_ok("runs", json!({"limit": 1}));
    assert_eq!(limited["runs"].as_array().unwrap().len(), 1);
    assert!(
        wire.call_err("runs", json!({"limit": -1}))
            .starts_with("invalid:")
    );

    // Drop the first connection, reconnect, query the same durable run and
    // subscribe by its stable id; completion arrives on the new connection.
    drop(wire);
    let mut reconnected = env.authed();
    let current = reconnected.call_ok("run", json!({"run": run_id}));
    assert_eq!(current["run"], run_id);
    let subscription = reconnected.call_ok(
        "subscribe",
        json!({"subscription": "sub-run", "run": run_id}),
    );
    assert_eq!(subscription["subscription"], "sub-run");
    env.complete_turn("s-1", "final door answer");
    let state = reconnected.read_until_event("run-state", |frame| {
        frame["run"] == run_id && frame["state"] == "completed"
    });
    assert_eq!(state["run"], run_id);
    assert_eq!(state["result"], "final door answer");
    assert_eq!(state["subscription"], "sub-run");
    let progress = reconnected.read_until_event("run-progress", |frame| frame["run"] == run_id);
    assert_eq!(progress["run"], run_id);

    let finished = reconnected.call_ok("run", json!({"run": run_id}));
    assert_eq!(finished["state"], "completed");
    assert_eq!(finished["result"], "final door answer");
    let list = reconnected.call_ok("runs", json!({}));
    assert_eq!(list["runs"][0]["state"], "completed");
    assert!(list["runs"][0].get("result").is_none());

    let unsub = reconnected.call_ok("unsubscribe", json!({"subscription": "sub-run"}));
    assert_eq!(unsub["subscription"], "sub-run");

    // Cancel by durable id is idempotent; unknown ids are not-found.
    let second = reconnected.call_ok(
        "run-prompt",
        json!({
            "prompt": "cancel me",
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    let second_id = second["run"].as_str().expect("second run").to_string();
    let cancelled = reconnected.call_ok("cancel", json!({"run": second_id}));
    assert_eq!(cancelled["run"], second_id);
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    let repeated = reconnected.call_ok("cancel", json!({"run": second_id}));
    assert_eq!(repeated["cancelled"], true);
    let missing = reconnected.call_err("cancel", json!({"run": "run_missing"}));
    assert!(missing.starts_with("not-found: run"), "{missing}");
    let missing_query = reconnected.call_err("run", json!({"run": "run_missing"}));
    assert!(
        missing_query.starts_with("not-found: run"),
        "{missing_query}"
    );
    let bad_limit = reconnected.call_err("runs", json!({"limit": "many"}));
    assert!(bad_limit.starts_with("invalid:"), "{bad_limit}");

    env.shutdown();
}

#[test]
fn run_prompt_carries_explicit_command_and_skill_fields() {
    let env = DoorEnv::start("run-command-skill");
    let mut wire = env.authed();
    let first = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "/review fast",
            "command": {"name": "review", "text": "fast"},
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    assert!(first["run"].is_string(), "{first}");
    let second = wire.call_ok(
        "run-prompt",
        json!({
            "skill": "sk1",
            "skill_text": "check prod",
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    assert!(second["run"].is_string(), "{second}");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let calls = env
        .records
        .prompt_calls
        .lock()
        .expect("prompt calls")
        .clone();
    assert_eq!(calls.len(), 2, "both tracked runs reached the adapter");
    assert_eq!(
        calls[0].1.command.as_ref().map(|c| c.name.as_str()),
        Some("review")
    );
    assert_eq!(
        calls[0].1.command.as_ref().map(|c| c.text.as_str()),
        Some("fast")
    );
    assert_eq!(calls[0].1.skill, None);
    assert_eq!(
        calls[1].1.skill.as_ref().map(|s| s.name.as_str()),
        Some("sk1")
    );
    assert_eq!(
        calls[1].1.skill.as_ref().map(|s| s.text.as_str()),
        Some("check prod")
    );

    let both = wire.call_err(
        "run-prompt",
        json!({
            "command": {"name": "review"},
            "skill": "sk1",
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    assert!(both.starts_with("invalid:"), "{both}");
}

#[test]
fn run_prompt_carries_attachments_and_rejects_malformed_files() {
    let env = DoorEnv::start("run-attachments");
    let mut wire = env.authed();
    let accepted = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "look at this",
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "attachments": [{
                "filename": "ref.txt",
                "mime": "text/plain",
                "data": "aGVsbG8=",
            }],
        }),
    );
    assert!(accepted["run"].is_string(), "{accepted}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let calls = env
        .records
        .prompt_calls
        .lock()
        .expect("prompt calls")
        .clone();
    assert_eq!(calls.len(), 1, "the prompt reached the harness once");
    assert_eq!(calls[0].1.text, "look at this");
    assert_eq!(calls[0].1.attachments.len(), 1);
    assert_eq!(calls[0].1.attachments[0].filename, "ref.txt");
    assert_eq!(calls[0].1.attachments[0].mime, "text/plain");
    assert_eq!(&*calls[0].1.attachments[0].bytes, b"hello");

    let bad = wire.call_err(
        "run-prompt",
        json!({
            "prompt": "x",
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "attachments": [{"filename": "bad.txt", "data": "not base64!"}],
        }),
    );
    assert!(bad.starts_with("invalid:"), "{bad}");
    assert!(bad.contains("bad.txt"), "{bad}");

    let missing = wire.call_err(
        "run-prompt",
        json!({"workspace": env.workspace, "harness": WORKSPACE}),
    );
    assert_eq!(missing, "invalid: prompt is required", "{missing}");

    let only = wire.call_ok(
        "run-prompt",
        json!({
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "attachments": [{
                "filename": "only.txt",
                "mime": "text/plain",
                "data": "aGVsbG8=",
            }],
        }),
    );
    assert!(only["run"].is_string(), "{only}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        env.prompt_count(),
        2,
        "the attachment-only prompt reached the harness"
    );

    env.shutdown();
}

#[test]
fn harness_namespace_preserves_shapes_and_ownership() {
    let env = DoorEnv::start("harness");
    let mut wire = env.authed();

    let metadata = wire.call_ok("harness", json!({"method": "metadata"}));
    assert!(
        metadata["harnesses"]
            .as_array()
            .expect("harnesses")
            .iter()
            .any(|harness| harness["id"] == WORKSPACE && harness["label"] == "Fake door harness"),
        "{metadata}"
    );
    assert_eq!(
        metadata["harnesses"][0]["capabilities"]["permissions"],
        true
    );

    let created = wire.call_ok(
        "harness",
        json!({
            "method": "create",
            "params": {"harness": WORKSPACE, "title": "External chat", "model": "m"}
        }),
    );
    assert_eq!(created["session"], "s-1");
    assert_eq!(created["session_id"], "s-1");
    assert_eq!(created["title"], "External chat");
    assert_eq!(created["ownership"], "external");
    assert_eq!(
        env.rt
            .block_on(
                env.runtime
                    .get_session(&HarnessId::new(WORKSPACE), &SessionId::new("s-1"))
            )
            .expect("session indexed")
            .ownership,
        SessionOwnership::External
    );

    let forked = wire.call_ok(
        "harness",
        json!({
            "method": "fork",
            "params": {"harness": WORKSPACE, "session": "s-1"}
        }),
    );
    assert_eq!(forked["ownership"], "external", "fork inherits ownership");
    let fork_id = forked["session"].as_str().expect("fork id").to_string();
    assert_ne!(fork_id, "s-1", "the fork is a distinct indexed session");

    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    let listed = sessions["sessions"].as_array().expect("sessions");
    assert_eq!(listed.len(), 2);
    let parent = listed
        .iter()
        .find(|session| session["id"] == "s-1")
        .expect("parent session listed");
    assert_eq!(parent["harness"], WORKSPACE);
    assert_eq!(parent["ownership"], "external");
    let fork = listed
        .iter()
        .find(|session| session["id"] == fork_id.as_str())
        .expect("fork listed");
    assert_eq!(fork["ownership"], "external", "fork inherited ownership");

    let session = wire.call_ok(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert_eq!(session["session"], "s-1");
    assert_eq!(session["ownership"], "external");
    let missing_session = wire.call_err(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "nope"}}),
    );
    assert!(
        missing_session.starts_with("not-found: session"),
        "{missing_session}"
    );

    let before_runs = env.rt.block_on(env.runtime.list_runs()).expect("runs");
    wire.call_ok(
        "harness",
        json!({
            "method": "send_prompt",
            "params": {"harness": WORKSPACE, "session": "s-1", "text": "client-only"}
        }),
    );
    assert_eq!(
        env.prompt_count(),
        1,
        "harness send_prompt reaches the adapter"
    );
    let after_runs = env.rt.block_on(env.runtime.list_runs()).expect("runs");
    assert_eq!(
        before_runs.len(),
        after_runs.len(),
        "client send is not a run"
    );
    assert_eq!(
        env.rt
            .block_on(
                env.runtime
                    .get_session(&HarnessId::new(WORKSPACE), &SessionId::new("s-1"))
            )
            .expect("session indexed")
            .ownership,
        SessionOwnership::External,
        "client-owned send never promotes/recovery-couples the session"
    );

    let health = wire.call_ok(
        "harness",
        json!({"method": "health", "params": {"harness": WORKSPACE}}),
    );
    assert_eq!(health["state"], "ready");
    wire.call_ok(
        "harness",
        json!({"method": "stop", "params": {"harness": WORKSPACE}}),
    );
    wire.call_ok(
        "harness",
        json!({"method": "start", "params": {"harness": WORKSPACE}}),
    );
    let health = wire.call_ok(
        "harness",
        json!({"method": "health", "params": {"harness": WORKSPACE}}),
    );
    assert_eq!(health["state"], "ready");

    let unknown_method = wire.call_err(
        "harness",
        json!({"method": "no-such-method", "params": {"harness": WORKSPACE}}),
    );
    assert!(
        unknown_method.starts_with("unsupported: harness method"),
        "{unknown_method}"
    );
    let missing_harness = wire.call_err("harness", json!({"method": "start", "params": {}}));
    assert!(missing_harness.starts_with("invalid:"), "{missing_harness}");

    env.shutdown();
}

#[test]
fn harness_fork_inherits_runtime_ownership_and_send_stays_client_owned() {
    let env = DoorEnv::start("harness-runtime");
    let mut wire = env.authed();
    let submitted = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    let run_id = submitted["run"].as_str().expect("run");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let runtime_owner = env
        .rt
        .block_on(
            env.runtime
                .get_session(&HarnessId::new(WORKSPACE), &SessionId::new("s-1")),
        )
        .expect("runtime session")
        .ownership;
    assert_eq!(runtime_owner, SessionOwnership::Runtime);
    let forked = wire.call_ok(
        "harness",
        json!({
            "method": "fork",
            "params": {"harness": WORKSPACE, "session": "s-1"}
        }),
    );
    assert_eq!(forked["ownership"], "runtime");
    // A client-owned send in the runtime session is not a runtime run.
    wire.call_ok(
        "harness",
        json!({
            "method": "send_prompt",
            "params": {"harness": WORKSPACE, "session": "s-1", "text": "client turn"}
        }),
    );
    env.complete_turn("s-1", "runtime run answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = wire.call_ok("run", json!({"run": run_id}));
        if snapshot["state"] == "completed" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "run completes");
        std::thread::sleep(Duration::from_millis(10));
    }
    let runs = wire.call_ok("runs", json!({}));
    assert_eq!(runs["runs"].as_array().unwrap().len(), 1);

    env.shutdown();
}

#[test]
fn run_prompt_defaults_follow_up_directory_and_external_refusal() {
    let env = DoorEnv::start("followup-defaults");
    let mut wire = env.authed();
    let settings = wire.call_ok("settings", json!({}));
    let mut body = settings["settings"].clone();
    body["default_model"] = json!("default-model");
    body["default_variant"] = json!("default-variant");
    wire.call_ok("settings-set", json!({"settings": body}));

    let first = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    let first_id = first["run"].as_str().expect("first run").to_string();
    let snapshot = wire.call_ok("run", json!({"run": first_id}));
    assert_eq!(snapshot["model"], "default-model");
    assert_eq!(snapshot["variant"], "default-variant");
    for _ in 0..500 {
        if env.prompt_count() >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    env.complete_turn("s-1", "first answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = wire.call_ok("run", json!({"run": first_id}));
        if snapshot["state"] == "completed" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "first run completes");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Follow-up: harness and directory are inferred from the session.
    let follow_up = wire.call_ok(
        "run-prompt",
        json!({"prompt": "follow up", "session": "s-1"}),
    );
    let follow_up_id = follow_up["run"]
        .as_str()
        .expect("follow-up run")
        .to_string();
    let snapshot = wire.call_ok("run", json!({"run": follow_up_id}));
    assert_eq!(snapshot["session"], "s-1");
    assert_eq!(snapshot["harness"], WORKSPACE);
    assert_eq!(
        snapshot["workspace"],
        env.workspace.to_string_lossy().as_ref()
    );
    let missing = wire.call_err("run-prompt", json!({"prompt": "x", "session": "missing"}));
    assert!(missing.starts_with("not-found: session"), "{missing}");
    env.shutdown();

    // An external session created through the harness namespace is refused by
    // runtime run-prompt and stays external.
    let external_env = DoorEnv::start("followup-external");
    let mut external_wire = external_env.authed();
    external_wire.call_ok(
        "harness",
        json!({"method": "create", "params": {"harness": WORKSPACE, "title": "External"}}),
    );
    let refused = external_wire.call_err(
        "run-prompt",
        json!({"prompt": PROMPT_SECRET, "session": "s-1", "harness": WORKSPACE}),
    );
    assert!(refused.starts_with("invalid:"), "{refused}");
    assert!(refused.contains("external"), "{refused}");
    assert!(!refused.contains(PROMPT_SECRET));
    let session = external_wire.call_ok(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert_eq!(session["ownership"], "external");
    external_env.shutdown();
}

#[test]
fn subscriptions_filter_harness_events_and_status_pushes_remain() {
    let env = DoorEnv::start("subscriptions");
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "all"}));
    wire.call_ok(
        "subscribe",
        json!({"subscription": "fake", "harness": WORKSPACE, "session": "s-1"}),
    );
    wire.call_ok(
        "subscribe",
        json!({"subscription": "other", "harness": "another-harness"}),
    );
    env.send(HarnessEvent::SessionStatus {
        session: SessionId::new("s-1"),
        state: SessionState::Busy,
    });
    let status = wire.read_until_event("status", |frame| frame["data"]["workspaces"].is_array());
    assert!(status["data"]["gui_attached"] == false);
    let first = wire.read_until_event("harness-event", |frame| {
        frame["harness"] == WORKSPACE && frame["type"] == "session-status"
    });
    assert!(
        first["subscription"] == "all" || first["subscription"] == "fake",
        "{first}"
    );
    let second = wire.read_until_event("harness-event", |frame| {
        frame["harness"] == WORKSPACE && frame["type"] == "session-status"
    });
    assert_ne!(first["subscription"], second["subscription"]);
    assert!(
        first["subscription"] == "all" || first["subscription"] == "fake",
        "{second}"
    );
    assert!(
        wire.seen_pushes
            .iter()
            .all(|frame| frame["subscription"] != "other"),
        "other-harness filter receives no harness frame"
    );
    wire.call_ok("unsubscribe", json!({"subscription": "all"}));
    wire.call_ok("unsubscribe", json!({"subscription": "fake"}));
    wire.call_ok("unsubscribe", json!({"subscription": "other"}));
    let ping = wire.call_ok("ping", json!({}));
    assert_eq!(ping["version"], 4);
    env.shutdown();
}

#[test]
fn endpoint_files_are_private_owned_and_shutdown_answers_then_closes() {
    let env = DoorEnv::start("endpoint");
    let token_file = env.root.join("endpoint").join("ipc.token");
    let port_file = env.root.join("endpoint").join("ipc.port");
    let token = std::fs::read_to_string(&token_file).expect("token file");
    let port = std::fs::read_to_string(&port_file).expect("port file");
    assert_eq!(token.trim(), env.door.token());
    assert_eq!(port.trim().parse::<u16>().expect("port"), env.door.port());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&token_file, &port_file] {
            let mode = std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{} is private", path.display());
        }
    }

    // Keep one active run to prove clean stop preserves it durably.
    let mut first = env.authed();
    let mut second = env.authed();
    first.call_ok("subscribe", json!({"subscription": "sub-one"}));
    second.call_ok("subscribe", json!({"subscription": "sub-two"}));
    let submitted = first.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "idempotency": "shutdown-run-key",
        }),
    );
    let run_id = submitted["run"].as_str().expect("run id").to_string();

    let answer = first.call_ok("shutdown", json!({}));
    assert_eq!(answer["shutting_down"], true);
    let closed = first.read_until_event("subscribe-closed", |_| true);
    assert!(
        closed["reason"]
            .as_str()
            .is_some_and(|reason| reason.to_ascii_lowercase().contains("shut")),
        "{closed}"
    );
    first.expect_eof();
    let closed_second = second.read_until_event("subscribe-closed", |_| true);
    assert!(closed_second["reason"].is_string());
    second.expect_eof();

    env.rt
        .block_on(env.door.wait())
        .expect("door wait completes");
    assert!(env.runtime.is_shutdown());
    assert!(!token_file.exists(), "ipc.token is unpublished");
    assert!(!port_file.exists(), "ipc.port is unpublished");

    // The active run stayed recoverable in the durable run file.
    let (registry, _) = registry();
    let fresh = RuntimeService::with_paths(registry, env.paths.clone());
    let loaded = env
        .rt
        .block_on(fresh.get_run(&warp_agent_core::runtime::RunId::new(run_id)))
        .expect("run survives shutdown");
    assert!(
        !loaded.is_terminal(),
        "clean stop keeps the run recoverable"
    );
    drop(first);
    drop(second);
}

#[test]
fn unpublish_leaves_foreign_endpoint_files_alone_and_pushes_do_not_corrupt_reads() {
    let env = DoorEnv::start("unpublish");
    let endpoint = env.root.join("endpoint");
    let token_file = endpoint.join("ipc.token");
    let port_file = endpoint.join("ipc.port");

    // A partial request followed by a push, then the rest of the request.
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    let frame = json!({"id": 500, "cmd": "ping"}).to_string();
    let (head, tail) = frame.split_at(frame.len() / 2);
    wire.write_raw(head);
    env.send(HarnessEvent::SessionStatus {
        session: SessionId::new("s-1"),
        state: SessionState::Busy,
    });
    std::thread::sleep(Duration::from_millis(50));
    wire.write_raw(&format!("{tail}\n"));
    let answer = wire.read_until_id(500);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["id"], 500);
    let _ = wire.read_until_event("harness-event", |_| true);

    // Overwrite the endpoint with a foreign publication before shutdown; the
    // door must only remove files that still match its own port/token.
    std::fs::write(&token_file, "foreign-token\n").expect("foreign token");
    std::fs::write(&port_file, "65500\n").expect("foreign port");
    env.shutdown();
    assert_eq!(
        std::fs::read_to_string(&token_file).expect("token remains"),
        "foreign-token\n"
    );
    assert_eq!(
        std::fs::read_to_string(&port_file).expect("port remains"),
        "65500\n"
    );
}

#[test]
fn disconnect_does_not_cancel_run_prompt_and_settings_mutations() {
    let env = DoorEnv::start("detached-mutations");
    let mut wire = env.authed();
    wire.say(&json!({
        "id": 100,
        "cmd": "run-prompt",
        "prompt": PROMPT_SECRET,
        "workspace": env.workspace,
        "harness": WORKSPACE,
        "idempotency": "detached-key",
    }));
    drop(wire);

    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let run_id = loop {
        let runs = env.rt.block_on(env.runtime.list_runs()).expect("runs");
        if runs.len() == 1 && env.prompt_count() >= 1 {
            break runs[0].id.as_str().to_string();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the disconnected run-prompt still creates and drives one run"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut other = env.authed();
    let runs = other.call_ok("runs", json!({}));
    assert_eq!(runs["runs"].as_array().unwrap().len(), 1);
    assert_eq!(runs["runs"][0]["run"], run_id);
    let duplicate = other.call_ok(
        "run-prompt",
        json!({
            "prompt": "duplicate after reconnect",
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "idempotency": "detached-key",
        }),
    );
    assert_eq!(duplicate["run"], run_id, "idempotency is not duplicated");
    assert_eq!(env.prompt_count(), 1);
    let snapshot = other.call_ok("run", json!({"run": run_id}));
    assert_ne!(
        snapshot["state"], "completed",
        "the run is still progressing"
    );
    env.complete_turn("s-1", "detached answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = other.call_ok("run", json!({"run": run_id}));
        if snapshot["state"] == "completed" {
            assert_eq!(snapshot["result"], "detached answer");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the detached run completes"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // A settings-set request whose connection drops before its answer must
    // still persist the validated snapshot.
    let settings = other.call_ok("settings", json!({}));
    let mut body = settings["settings"].clone();
    body["reduce_motion"] = json!(true);
    other.say(&json!({"id": 101, "cmd": "settings-set", "settings": body}));
    std::thread::sleep(Duration::from_millis(20));
    drop(other);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let saved = env.rt.block_on(env.runtime.settings()).expect("settings");
        if saved.reduce_motion {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the disconnected settings-set still persists"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut verifier = env.authed();
    let saved = verifier.call_ok("settings", json!({}));
    assert_eq!(saved["settings"]["reduce_motion"], true);
    env.shutdown();
}

#[test]
fn disconnect_does_not_abort_a_gated_harness_mutation() {
    let (entered_tx, entered_rx) = async_channel::bounded(4);
    let (release_tx, release_rx) = async_channel::bounded(4);
    let env = DoorEnv::start_with("detached-create", move |fake, _| {
        fake.with_create_gate(FakeCreateGate {
            entered: entered_tx,
            release: release_rx,
        })
    });
    let mut wire = env.authed();
    wire.say(&json!({
        "id": 8,
        "cmd": "harness",
        "method": "create",
        "params": {"harness": WORKSPACE, "title": "Detached create"},
    }));
    entered_rx.recv_blocking().expect("harness create started");
    drop(wire);
    std::thread::sleep(Duration::from_millis(50));
    release_tx.send_blocking(()).expect("release create");

    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let record = loop {
        let record = env
            .rt
            .block_on(
                env.runtime
                    .get_session(&HarnessId::new(WORKSPACE), &SessionId::new("s-1")),
            )
            .expect("session indexed");
        if record.ownership == SessionOwnership::External && record.title == "Detached create" {
            break record;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the detached harness mutation finishes after the client drops"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(record.ownership, SessionOwnership::External);
    env.shutdown();
}

#[test]
fn hidden_background_sessions_stay_out_of_door_events_and_listings() {
    let env = DoorEnv::start_with("hidden-background", |fake, workspace| {
        fake.seed_session(summary("s-2", workspace))
    });
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    let answer = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "background": true,
        }),
    );
    let run_id = answer["run"].as_str().expect("background run").to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(env.prompt_count(), 1);

    let status = wire.call_ok("status", json!({}));
    let workspace_status = status["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["path"] == env.workspace.to_string_lossy().as_ref())
        .expect("workspace in status");
    let listed: Vec<&str> = workspace_status["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(
        listed.contains(&"s-2"),
        "normal session stays visible: {status}"
    );
    assert!(
        !listed.contains(&"s-1"),
        "background session hidden: {status}"
    );
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    let listed: Vec<&str> = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(listed.contains(&"s-2"));
    assert!(!listed.contains(&"s-1"));
    let hidden_once = wire.call_err(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert!(
        hidden_once.starts_with("not-found: session"),
        "{hidden_once}"
    );
    let hidden_send = wire.call_err(
        "harness",
        json!({
            "method": "send_prompt",
            "params": {"harness": WORKSPACE, "session": "s-1", "text": "blocked"}
        }),
    );
    assert!(
        hidden_send.starts_with("not-found: session"),
        "{hidden_send}"
    );

    // Raw harness events for the hidden session are not forwarded; a visible
    // session's event still is.
    env.send(HarnessEvent::PartSnapshot {
        part: text_part(
            "hidden-part",
            "s-1",
            "hidden-msg",
            "hidden-transcript-secret",
        ),
    });
    env.send(HarnessEvent::SessionStatus {
        session: SessionId::new("s-2"),
        state: SessionState::Busy,
    });
    let visible = wire.read_until_event("harness-event", |frame| frame["session"] == "s-2");
    assert_eq!(visible["harness"], WORKSPACE);
    assert!(
        wire.seen_pushes
            .iter()
            .all(|frame| !(frame["event"] == "harness-event" && frame["session"] == "s-1")),
        "no raw event leaks for the hidden session: {:?}",
        wire.seen_pushes
    );
    assert!(
        wire.seen_pushes
            .iter()
            .all(|frame| !frame.to_string().contains("hidden-transcript-secret")),
        "hidden transcript text never reaches the wire: {:?}",
        wire.seen_pushes
    );
    assert!(
        wire.seen_pushes
            .iter()
            .any(|frame| frame["event"] == "run-state" && frame["run"] == run_id),
        "run push frames still carry the stable background run id"
    );

    env.complete_turn("s-1", "background answer");
    let completed = wire.read_until_event("run-state", |frame| {
        frame["run"] == run_id && frame["state"] == "completed"
    });
    assert_eq!(completed["result"], "background answer");
    let status = wire.call_ok("status", json!({}));
    let workspace_status = status["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["path"] == env.workspace.to_string_lossy().as_ref())
        .expect("workspace still present");
    let listed: Vec<&str> = workspace_status["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(listed.contains(&"s-2"));
    assert!(!listed.contains(&"s-1"));
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    let listed: Vec<&str> = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(listed.contains(&"s-2"));
    assert!(!listed.contains(&"s-1"));
    env.shutdown();
}

#[test]
fn harness_rename_and_delete_update_the_session_index() {
    let env = DoorEnv::start("rename-delete");
    let mut wire = env.authed();
    wire.call_ok(
        "harness",
        json!({
            "method": "create",
            "params": {"harness": WORKSPACE, "title": "Before rename"}
        }),
    );
    let renamed = wire.call_ok(
        "harness",
        json!({
            "method": "rename",
            "params": {"harness": WORKSPACE, "session": "s-1", "title": "After rename"}
        }),
    );
    assert_eq!(renamed["ok"], true);
    let session = wire.call_ok(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert_eq!(session["title"], "After rename");
    assert_eq!(session["ownership"], "external");
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    assert_eq!(sessions["sessions"][0]["title"], "After rename");

    let deleted = wire.call_ok(
        "harness",
        json!({"method": "delete", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert_eq!(deleted["ok"], true);
    let missing = wire.call_err(
        "harness",
        json!({"method": "session", "params": {"harness": WORKSPACE, "session": "s-1"}}),
    );
    assert!(missing.starts_with("not-found: session"), "{missing}");
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    assert!(sessions["sessions"].as_array().unwrap().is_empty());

    // The tombstone keeps late adapter events from resurrecting the session.
    env.send(HarnessEvent::SessionCreated {
        session: SessionId::new("s-1"),
        title: Some("ghost".into()),
        parent: None,
        agent: None,
    });
    std::thread::sleep(Duration::from_millis(50));
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    assert!(sessions["sessions"].as_array().unwrap().is_empty());
    env.shutdown();
}

#[test]
fn workspace_paths_are_normalized_at_the_door_boundary() {
    let env = DoorEnv::start("workspace-trailing");
    let canonical = std::fs::canonicalize(&env.workspace).expect("canonical workspace");
    let trailing = format!("{}/", env.workspace.display());
    let mut wire = env.authed();
    let answer = wire.call_ok(
        "run-prompt",
        json!({"prompt": "trailing slash", "workspace": trailing, "harness": WORKSPACE}),
    );
    let run_id = answer["run"].as_str().expect("run").to_string();
    let snapshot = wire.call_ok("run", json!({"run": run_id}));
    assert_eq!(
        snapshot["workspace"],
        canonical.to_string_lossy().as_ref(),
        "trailing slash normalized"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    env.complete_turn("s-1", "trailing answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = wire.call_ok("run", json!({"run": run_id}));
        if snapshot["state"] == "completed" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "trailing run completes"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = wire.call_ok("status", json!({}));
    let workspace_status = status["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["path"] == canonical.to_string_lossy().as_ref())
        .expect("canonical workspace grouped");
    assert_eq!(
        workspace_status["connected"], true,
        "connected uses the normalized workspace: {status}"
    );
    let listed: Vec<&str> = workspace_status["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert_eq!(
        listed,
        vec!["s-1"],
        "session grouped under normalized workspace"
    );
    let sessions = wire.call_ok(
        "harness",
        json!({"method": "sessions", "params": {"harness": WORKSPACE}}),
    );
    assert_eq!(
        sessions["sessions"][0]["directory"],
        canonical.to_string_lossy().as_ref(),
        "session directory normalized"
    );
    env.shutdown();

    let relative_env = DoorEnv::start("workspace-relative");
    let canonical = std::fs::canonicalize(&relative_env.workspace).expect("canonical workspace");
    let relative = relative_from_cwd(&relative_env.workspace);
    assert!(
        relative.is_relative(),
        "test path is relative: {relative:?}"
    );
    let mut wire = relative_env.authed();
    let answer = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "relative path",
            "workspace": relative.to_string_lossy(),
            "harness": WORKSPACE,
        }),
    );
    let snapshot = wire.call_ok("run", json!({"run": answer["run"].as_str().unwrap()}));
    assert_eq!(snapshot["workspace"], canonical.to_string_lossy().as_ref());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while relative_env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let status = wire.call_ok("status", json!({}));
    let workspace_status = status["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["path"] == canonical.to_string_lossy().as_ref())
        .expect("canonical workspace grouped for relative input");
    assert_eq!(workspace_status["connected"], true);
    let listed: Vec<&str> = workspace_status["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert_eq!(listed, vec!["s-1"]);
    relative_env.shutdown();
}

#[test]
fn settings_set_requires_a_full_snapshot_and_applies_auto_allow_live() {
    let env = DoorEnv::start("settings-full");
    let mut wire = env.authed();
    let initial = wire.call_ok("settings", json!({}));
    let initial_settings = initial["settings"].clone();
    let partial = wire.call_err("settings-set", json!({"settings": {"reduce_motion": true}}));
    assert!(partial.starts_with("invalid:"), "{partial}");
    let after = env.rt.block_on(env.runtime.settings()).expect("settings");
    assert_eq!(
        serde_json::to_value(&after).expect("settings json"),
        initial_settings,
        "partial input changes nothing"
    );
    let mut invalid = initial_settings.clone();
    invalid["auto_allow_default_min_seconds"] = json!(999);
    let rejected = wire.call_err("settings-set", json!({"settings": invalid}));
    assert!(rejected.starts_with("invalid:"), "{rejected}");
    let after = env.rt.block_on(env.runtime.settings()).expect("settings");
    assert_eq!(
        serde_json::to_value(&after).expect("settings json"),
        initial_settings
    );

    let mut full = initial_settings;
    full["reduce_motion"] = json!(true);
    full["auto_allow_always"] = json!(false);
    full["auto_allow_instant"] = json!(true);
    full["auto_allow_default_min_seconds"] = json!(2);
    full["auto_allow_default_max_seconds"] = json!(10);
    let saved = wire.call_ok("settings-set", json!({"settings": full}));
    assert_eq!(saved["settings"]["reduce_motion"], true);
    let after = env.rt.block_on(env.runtime.settings()).expect("settings");
    assert!(after.reduce_motion);
    let policy = env.runtime.auto_allow_policy();
    assert!(!policy.enabled, "auto-allow disabled live");
    assert!(policy.instant, "auto-allow instant set live");
    assert_eq!(policy.default_min_seconds, 2);
    assert_eq!(policy.default_max_seconds, 10);
    env.shutdown();
}

#[test]
fn numeric_run_filters_are_invalid_and_follow_up_workspace_must_match() {
    let env = DoorEnv::start("filters-workspace");
    let mut wire = env.authed();
    let numeric = wire.call_err("subscribe", json!({"subscription": "bad", "run": 123}));
    assert!(numeric.starts_with("invalid:"), "{numeric}");
    let first = wire.call_ok(
        "run-prompt",
        json!({"prompt": "first", "workspace": env.workspace, "harness": WORKSPACE}),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let run_id = first["run"].as_str().expect("run");
    env.complete_turn("s-1", "first answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = wire.call_ok("run", json!({"run": run_id}));
        if snapshot["state"] == "completed" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "first run completes");
        std::thread::sleep(Duration::from_millis(10));
    }

    let other = env.root.join("other-workspace");
    std::fs::create_dir_all(&other).expect("other workspace");
    let mismatch = wire.call_err(
        "run-prompt",
        json!({
            "prompt": "mismatch",
            "session": "s-1",
            "workspace": other,
            "harness": WORKSPACE,
        }),
    );
    assert!(mismatch.starts_with("invalid:"), "{mismatch}");
    let runs = wire.call_ok("runs", json!({}));
    assert_eq!(
        runs["runs"].as_array().unwrap().len(),
        1,
        "mismatch starts no run"
    );
    let follow = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "follow up",
            "session": "s-1",
            "workspace": env.workspace,
            "harness": WORKSPACE,
        }),
    );
    let snapshot = wire.call_ok(
        "run",
        json!({"run": follow["run"].as_str().expect("follow-up")}),
    );
    assert_eq!(snapshot["session"], "s-1");
    assert_eq!(
        snapshot["workspace"],
        env.workspace.to_string_lossy().as_ref()
    );
    env.shutdown();
}

#[test]
fn subscription_overflow_is_explicit_and_the_connection_stays_usable() {
    let env = DoorEnv::start("overflow");
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    let large = "x".repeat(128 * 1024);
    for index in 0..192 {
        env.send(HarnessEvent::PartSnapshot {
            part: text_part(
                &format!("overflow-part-{index}"),
                "s-1",
                "overflow-message",
                &large,
            ),
        });
    }
    let overflow = wire.read_until_event("subscribe-overflow", |_| true);
    assert_eq!(overflow["event"], "subscribe-overflow");
    let ping = wire.call_ok("ping", json!({}));
    assert_eq!(ping["version"], 4);
    env.shutdown();
}

#[test]
fn concurrent_duplicate_idempotency_creates_one_run() {
    let env = DoorEnv::start("concurrent-idempotency");
    let port = env.door.port();
    let token = env.door.token().to_string();
    let workspace = env.workspace.clone();
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let token = token.clone();
        let workspace = workspace.clone();
        handles.push(std::thread::spawn(move || {
            let mut wire = Wire::authed_at(port, &token);
            barrier.wait();
            let frame = wire.call(
                "run-prompt",
                json!({
                    "prompt": PROMPT_SECRET,
                    "workspace": workspace,
                    "harness": WORKSPACE,
                    "idempotency": "concurrent-key",
                }),
            );
            assert_eq!(frame["ok"], true, "{frame}");
            frame["run"].as_str().expect("run id").to_string()
        }));
    }
    let ids: Vec<String> = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread"))
        .collect();
    assert_eq!(ids[0], ids[1], "both concurrent requests return one run");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let runs = env.rt.block_on(env.runtime.list_runs()).expect("runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id.as_str(), ids[0]);
    assert_eq!(env.prompt_count(), 1, "one prompt reaches the adapter");
    env.shutdown();
}

#[test]
fn run_query_survives_a_clean_restart() {
    let env = DoorEnv::start("restart-query");
    let mut wire = env.authed();
    let first = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "idempotency": "restart-key",
        }),
    );
    let run_id = first["run"].as_str().expect("run").to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    env.complete_turn("s-1", "restart answer");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = wire.call_ok("run", json!({"run": run_id}));
        if snapshot["state"] == "completed" {
            assert_eq!(snapshot["result"], "restart answer");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "run completes");
        std::thread::sleep(Duration::from_millis(10));
    }
    env.shutdown();

    let (registry, _) = registry();
    let (fresh_runtime, fresh_door) = env.rt.block_on(async {
        let runtime = RuntimeService::with_paths(registry, env.paths.clone());
        let door = DoorServer::start(runtime.clone(), env.root.join("endpoint-restart"))
            .await
            .expect("fresh door starts");
        (runtime, door)
    });
    let mut fresh = Wire::authed_at(fresh_door.port(), fresh_door.token());
    let snapshot = fresh.call_ok("run", json!({"run": run_id}));
    assert_eq!(snapshot["run"], run_id);
    assert_eq!(snapshot["state"], "completed");
    assert_eq!(snapshot["result"], "restart answer");
    assert!(snapshot.get("prompt").is_none());
    let runs = fresh.call_ok("runs", json!({}));
    assert_eq!(runs["runs"][0]["run"], run_id);
    env.rt
        .block_on(fresh_door.shutdown())
        .expect("fresh door shuts down");
    env.rt
        .block_on(fresh_runtime.shutdown())
        .expect("runtime shutdown");
}

#[test]
fn shutdown_with_an_in_flight_handler_aborts_it_and_finishes() {
    let (entered_tx, entered_rx) = async_channel::bounded(4);
    let (release_tx, release_rx) = async_channel::bounded(4);
    let env = DoorEnv::start_with("shutdown-inflight", move |fake, _| {
        fake.with_send_gate(FakeSendGate {
            entered: entered_tx,
            release: release_rx,
        })
    });
    let mut sender = env.authed();
    sender.say(&json!({
        "id": 9,
        "cmd": "harness",
        "method": "send_prompt",
        "params": {"harness": WORKSPACE, "session": "s-1", "text": "blocked client turn"},
    }));
    entered_rx.recv_blocking().expect("in-flight send started");
    let mut stopper = env.authed();
    let answer = stopper.call_ok("shutdown", json!({}));
    assert_eq!(answer["shutting_down"], true);
    release_tx.send_blocking(()).expect("release blocked send");
    let closed = stopper.read_until_event("subscribe-closed", |_| true);
    assert!(closed["reason"].is_string());
    env.rt
        .block_on(env.door.wait())
        .expect("shutdown finishes with in-flight request");
    drop(sender);
    drop(stopper);
}

#[test]
fn status_pushes_do_not_block_run_state_pushes() {
    let env = DoorEnv::start("status-nonblocking");
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    let answer = wire.call_ok(
        "run-prompt",
        json!({"prompt": "nonblocking", "workspace": env.workspace, "harness": WORKSPACE}),
    );
    let run_id = answer["run"].as_str().expect("run").to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    env.complete_turn("s-1", "nonblocking answer");
    let completed = wire.read_until_event("run-state", |frame| {
        frame["run"] == run_id && frame["state"] == "completed"
    });
    assert_eq!(completed["result"], "nonblocking answer");
    env.shutdown();
}

#[test]
fn hidden_background_ask_events_forward_but_transcripts_stay_hidden() {
    let env = DoorEnv::start_with("hidden-ask-events", |fake, workspace| {
        fake.seed_session(summary("s-2", workspace))
    });
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    let answer = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": PROMPT_SECRET,
            "workspace": env.workspace,
            "harness": WORKSPACE,
            "background": true,
        }),
    );
    let run_id = answer["run"].as_str().expect("background run").to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while env.prompt_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(env.prompt_count(), 1);

    // Hidden transcript/status/error/command frames stay private.
    env.send(HarnessEvent::MessageSnapshot {
        message: message("hidden-msg", "s-1", MessageRole::Assistant),
    });
    env.send(HarnessEvent::PartSnapshot {
        part: text_part(
            "hidden-part",
            "s-1",
            "hidden-msg",
            "hidden-transcript-secret",
        ),
    });
    env.send(HarnessEvent::SessionStatus {
        session: SessionId::new("s-1"),
        state: SessionState::Busy,
    });
    env.send(HarnessEvent::CommandOutput {
        session: SessionId::new("s-1"),
        result: Ok("hidden-command-output".into()),
    });

    // Approval and question asks/resolutions for the hidden run are the one
    // raw harness-event class Station needs for its cards.
    env.send(HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id: "perm-1".into(),
            session: SessionId::new("s-1"),
            action: "bash".into(),
            resources: vec!["rm -rf build".into()],
            message: Some("Allow the build cleanup?".into()),
            diff: Some("--- a/build\n+++ b/build\n".into()),
        },
    });
    env.send(HarnessEvent::QuestionAsked {
        request: FormRequest {
            id: "form-1".into(),
            session: SessionId::new("s-1"),
            title: "Which target?".into(),
            fields: vec![FormField {
                id: "target".into(),
                title: "Target".into(),
                kind: FormFieldKind::Text,
                required: true,
                options: vec![],
            }],
        },
    });
    env.send(HarnessEvent::PermissionReplied {
        session: Some(SessionId::new("s-1")),
        request: "perm-1".into(),
        decision: PermissionDecision::Once,
    });
    env.send(HarnessEvent::QuestionResolved {
        session: Some(SessionId::new("s-1")),
        request: "form-1".into(),
        summary: Some("target=release".into()),
    });

    let asked = wire.read_until_event("harness-event", |frame| frame["type"] == "permission-asked");
    assert_eq!(asked["session"], "s-1");
    assert_eq!(asked["harness"], WORKSPACE);
    assert_eq!(asked["data"]["id"], "perm-1");
    assert_eq!(asked["data"]["action"], "bash");
    assert_eq!(asked["data"]["resources"], json!(["rm -rf build"]));
    assert_eq!(asked["data"]["message"], "Allow the build cleanup?");

    let question =
        wire.read_until_event("harness-event", |frame| frame["type"] == "question-asked");
    assert_eq!(question["session"], "s-1");
    assert_eq!(question["data"]["id"], "form-1");
    assert_eq!(question["data"]["title"], "Which target?");
    assert_eq!(question["data"]["fields"][0]["id"], "target");

    let replied = wire.read_until_event("harness-event", |frame| {
        frame["type"] == "permission-replied"
    });
    assert_eq!(replied["session"], "s-1");
    assert_eq!(replied["data"]["id"], "perm-1");
    assert_eq!(replied["data"]["decision"], "once");

    let resolved = wire.read_until_event("harness-event", |frame| {
        frame["type"] == "question-resolved"
    });
    assert_eq!(resolved["session"], "s-1");
    assert_eq!(resolved["data"]["id"], "form-1");
    assert_eq!(resolved["data"]["summary"], "target=release");

    // No transcript/message/part/status/error/command frame for the hidden
    // session reached the wire, and no hidden content leaked anywhere.
    let allowed = [
        "permission-asked",
        "question-asked",
        "permission-replied",
        "question-resolved",
    ];
    assert!(
        wire.seen_pushes.iter().all(|frame| {
            !(frame["event"] == "harness-event"
                && frame["session"] == "s-1"
                && !allowed.contains(&frame["type"].as_str().unwrap_or("")))
        }),
        "only ask events may carry a hidden session: {:?}",
        wire.seen_pushes
    );
    for frame in &wire.seen_pushes {
        let text = frame.to_string();
        for secret in ["hidden-transcript-secret", "hidden-command-output"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }

    // Station's ask introspection/reply methods are allowed for the hidden
    // session and reach the adapter.
    // The door must let introspection through for the hidden session; the
    // test fake does not implement these catalogs, so reaching its
    // Unsupported answer (rather than not-found) proves the hidden refusal
    // was bypassed.
    let permissions = wire.call_err(
        "harness",
        json!({
            "method": "permissions",
            "params": {"harness": WORKSPACE, "session": "s-1"}
        }),
    );
    assert_eq!(
        permissions, "unsupported: harness operation permissions",
        "hidden permissions introspection must reach the adapter: {permissions}"
    );
    let forms = wire.call_err(
        "harness",
        json!({
            "method": "forms",
            "params": {"harness": WORKSPACE, "session": "s-1"}
        }),
    );
    assert_eq!(
        forms, "unsupported: harness operation forms",
        "hidden forms introspection must reach the adapter: {forms}"
    );
    let replied = wire.call_ok(
        "harness",
        json!({
            "method": "reply_permission",
            "params": {
                "harness": WORKSPACE,
                "session": "s-1",
                "request": "perm-1",
                "decision": "always"
            }
        }),
    );
    assert_eq!(replied["ok"], true, "{replied}");
    let formed = wire.call_ok(
        "harness",
        json!({
            "method": "reply_form",
            "params": {
                "harness": WORKSPACE,
                "session": "s-1",
                "form": "form-1",
                "values": {"target": "release"}
            }
        }),
    );
    assert_eq!(formed["ok"], true, "{formed}");
    {
        let replies = env
            .records
            .permission_replies
            .lock()
            .expect("permission replies");
        assert_eq!(
            replies.as_slice(),
            &[(
                SessionId::new("s-1"),
                "perm-1".to_string(),
                PermissionDecision::Always
            )]
        );
    }
    {
        let replies = env.records.form_replies.lock().expect("form replies");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, SessionId::new("s-1"));
        assert_eq!(replies[0].1, "form-1");
        assert_eq!(replies[0].2.values.get("target"), Some(&json!("release")));
    }

    // Transcript and prompt-sending stay refused for the hidden session.
    for (method, params) in [
        (
            "send_prompt",
            json!({"harness": WORKSPACE, "session": "s-1", "text": "blocked"}),
        ),
        (
            "transcript",
            json!({"harness": WORKSPACE, "session": "s-1"}),
        ),
        ("session", json!({"harness": WORKSPACE, "session": "s-1"})),
    ] {
        let error = wire.call_err("harness", json!({"method": method, "params": params}));
        assert!(
            error.starts_with("not-found: session"),
            "{method} must stay refused for hidden session: {error}"
        );
    }
    assert!(
        wire.seen_pushes
            .iter()
            .any(|frame| frame["event"] == "run-state" && frame["run"] == run_id),
        "run state still flows for the hidden background run"
    );
    env.shutdown();
}

#[test]
fn asks_command_status_and_ask_pushes_expose_the_ask_contract() {
    let env = DoorEnv::start("asks-wire");
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "sub"}));
    env.send(HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id: "perm-wire".into(),
            session: SessionId::new("s-1"),
            action: "bash".into(),
            resources: vec!["ls".into()],
            message: Some("run ls".into()),
            diff: None,
        },
    });
    let asked = wire.read_until_event("ask", |frame| frame["action"] == "asked");
    assert_eq!(asked["ask"]["id"], "perm-wire");
    assert_eq!(asked["ask"]["kind"], "permission");
    assert_eq!(asked["ask"]["session"], "s-1");
    assert_eq!(asked["ask"]["request"]["action"], "bash");
    assert!(asked["ask"].get("auto_countdown").is_some());
    assert!(asked.get("prompt").is_none());
    assert!(asked.get("result").is_none());

    let asks = wire.call_ok("asks", json!({}));
    assert_eq!(asks["asks"][0]["id"], "perm-wire");
    assert!(asks["auto_allow"].get("enabled").is_some());
    let status = wire.call_ok("status", json!({}));
    assert_eq!(status["asks"]["asks"][0]["id"], "perm-wire");
    assert!(status["asks"]["auto_allow"].get("enabled").is_some());

    env.send(HarnessEvent::PermissionReplied {
        session: Some(SessionId::new("s-1")),
        request: "perm-wire".into(),
        decision: PermissionDecision::Once,
    });
    let resolved = wire.read_until_event("ask", |frame| frame["action"] == "resolved");
    assert_eq!(resolved["resolution"]["id"], "perm-wire");
    assert_eq!(resolved["resolution"]["outcome"]["decision"], "once");
    assert!(resolved.get("prompt").is_none());
    assert!(resolved.get("result").is_none());

    let after = wire.call_ok("asks", json!({}));
    assert!(after["asks"].as_array().is_some_and(|asks| asks.is_empty()));
}

#[test]
fn status_sessions_carry_lineage_and_create_can_record_runtime_ownership() {
    let env = DoorEnv::start_with("status-lineage", |fake, workspace| {
        fake.seed_session(SessionSummary {
            id: SessionId::new("s-child"),
            title: "Child chat".into(),
            parent: Some(SessionId::new("s-1")),
            directory: Some(workspace.to_path_buf()),
            updated_ms: 33,
            created_ms: 11,
            running: false,
            origin: Some(warp_agent_core::oc::SessionOrigin::Subagent),
        })
    });
    let mut wire = env.authed();

    let status = wire.call_ok("status", json!({}));
    let workspace = status["workspaces"]
        .as_array()
        .expect("workspaces")
        .iter()
        .find(|workspace| workspace["path"] == env.workspace.to_string_lossy().as_ref())
        .expect("workspace in status");
    let sessions = workspace["sessions"].as_array().expect("sessions");
    let root = sessions
        .iter()
        .find(|session| session["id"] == "s-1")
        .expect("root session in status");
    assert!(root["parent"].is_null(), "a top-level chat has no parent");
    assert!(root["origin"].is_null(), "a top-level chat is no subagent");
    let child = sessions
        .iter()
        .find(|session| session["id"] == "s-child")
        .expect("child session in status");
    assert_eq!(child["parent"], "s-1");
    assert_eq!(child["origin"], "subagent");
    assert_eq!(child["updated_ms"], 33);
    assert_eq!(child["created_ms"], 11);

    // The GUI's draft command path creates a runtime-owned session through the
    // harness namespace; the default create stays external for Flow.
    let created = wire.call_ok(
        "harness",
        json!({
            "method": "create",
            "params": {
                "harness": WORKSPACE,
                "workspace": env.workspace,
                "title": "Command chat",
                "ownership": "runtime",
            },
        }),
    );
    assert_eq!(created["ownership"], "runtime");
    let session = created["session"].as_str().expect("session id");
    let status = wire.call_ok("status", json!({}));
    assert!(
        status["workspaces"]
            .as_array()
            .expect("workspaces")
            .iter()
            .flat_map(|workspace| { workspace["sessions"].as_array().into_iter().flatten() })
            .any(|row| row["id"] == session && row["ownership"] == "runtime"),
        "the created session is visible in status as runtime-owned: {status}"
    );
    let bad = wire.call_err(
        "harness",
        json!({
            "method": "create",
            "params": {"harness": WORKSPACE, "ownership": "someone"},
        }),
    );
    assert!(bad.starts_with("invalid:"), "{bad}");

    env.shutdown();
}
