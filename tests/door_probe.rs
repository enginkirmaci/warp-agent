//! The protocol-4 door on a real headless runtime and a fake harness.
//!
//! The GUI-owned door is gone: the CLI host owns the one door, and the app is
//! a client of it. This probe pins the wire contract the GUI and Station rely
//! on, with two raw connections against the real door:
//!
//! - two clients' `run-prompt` requests mint distinct durable run ids, and a
//!   cancel names exactly one run without touching the other;
//! - a push arriving between the bytes of a half-written request cannot eat
//!   that request (the reader is a task of its own);
//! - a run's answer is the durable run id, `run-state` pushes carry it, and a
//!   dead backend settles the run instead of parking a client forever.
//!
//! No GPUI window, no legacy in-process door and no GUI net thread is involved.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use warp_agent_core::door::DoorServer;
use warp_agent_core::harness::test_support::FakeHarness;
use warp_agent_core::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessEvent,
    HarnessId, HarnessRegistry, InstanceScope, MessageRole, MessageSnapshot, Model, PartPayload,
    PartSnapshot, SessionId, SessionState, SessionSummary, TurnObservation,
};
use warp_agent_core::runtime::{RuntimePaths, RuntimeService};

const HARNESS: &str = "fake-door";
const PATIENCE: Duration = Duration::from_secs(10);

fn workspace_factory(config: HarnessConfig) -> Box<dyn Harness> {
    let mut fake = FakeHarness::new(HARNESS);
    if let Some(directory) = config.directory {
        fake = fake.scoped(directory);
    }
    Box::new(fake)
}

fn registry() -> (HarnessRegistry, HarnessId) {
    let mut registry = HarnessRegistry::new();
    registry
        .register(HarnessDescriptor {
            id: HarnessId::new(HARNESS),
            label: "Fake door harness",
            default_executable: "fake-door",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::OPENCODE_V1,
            launch: None,
            factory: Some(workspace_factory),
        })
        .expect("fake descriptor registers");
    (registry, HarnessId::new(HARNESS))
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-door-probe-{}-{tag}-{}",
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

fn summary(id: &str, directory: &std::path::Path) -> SessionSummary {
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
        completed_ms: if role == MessageRole::Assistant {
            Some(100)
        } else {
            None
        },
        provider: Some("test".into()),
        model: Some("model".into()),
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

struct DoorEnv {
    rt: tokio::runtime::Runtime,
    root: PathBuf,
    workspace: PathBuf,
    door: DoorServer,
    sender: async_channel::Sender<HarnessEvent>,
}

impl DoorEnv {
    fn start(tag: &str) -> Self {
        let root = scratch(tag);
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let paths = RuntimePaths::under(root.join("state"));
        let (registry, harness) = registry();
        let fake = FakeHarness::new(HARNESS)
            .scoped(workspace.clone())
            .seed_session(summary("s-a", &workspace))
            .seed_session(summary("s-b", &workspace))
            .seed_models(vec![Model {
                key: "provider/model-a".into(),
                provider: "provider".into(),
                variants: vec!["low".into(), "high".into()],
                context_limit: 4096,
            }])
            .with_turn_observation(TurnObservation::active());
        let sender = fake.event_sender();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let endpoint = root.join("endpoint");
        let start_workspace = workspace.clone();
        let door = rt.block_on(async move {
            let runtime = RuntimeService::with_paths(registry, paths);
            runtime
                .register_instance(Box::new(fake))
                .expect("fake instance registers");
            runtime
                .refresh_sessions(&harness, Some(&start_workspace))
                .await
                .expect("initial session index");
            DoorServer::start(runtime, endpoint)
                .await
                .expect("door starts")
        });
        Self {
            rt,
            root,
            workspace,
            door,
            sender,
        }
    }

    fn authed(&self) -> Wire {
        Wire::authed_at(self.door.port(), self.door.token())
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
        self.rt
            .block_on(self.door.shutdown())
            .expect("door shuts down");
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
    seen: Vec<Value>,
}

impl Wire {
    fn connect(port: u16) -> Wire {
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
        let mut wire = Wire::connect(port);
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
            self.seen.push(frame);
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

    fn read_until(&mut self, what: &str, mut predicate: impl FnMut(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(index) = self.seen.iter().position(&mut predicate) {
                return self.seen.remove(index);
            }
            if let Some(frame) = self.read_frame()
                && predicate(&frame)
            {
                return frame;
            } else if let Some(frame) = None::<Value> {
                let _ = frame;
            }
            assert!(Instant::now() < deadline, "door delivered {what}");
        }
    }
}

/// Polls one run snapshot until `done` holds, printing the last answer on
/// timeout so a stuck state names itself.
fn wait_run(
    wire: &mut Wire,
    run: &str,
    label: &str,
    mut done: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let snapshot = wire.call_ok("run", json!({"run": run}));
        if done(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "run {run} never reached {label}; last snapshot: {snapshot}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn two_door_clients_get_their_own_runs_and_cancel_only_their_own() {
    let env = DoorEnv::start("two-clients");
    let mut first = env.authed();
    let mut second = env.authed();
    let workspace = env.workspace.to_string_lossy().to_string();

    // Both connections use request id 1: the door's run ids are its own.
    let first_answer = first.request(
        1,
        "run-prompt",
        json!({
            "prompt": "first client's prompt",
            "workspace": workspace,
            "harness": HARNESS,
            "session": "s-a",
        }),
    );
    let second_answer = second.request(
        1,
        "run-prompt",
        json!({
            "prompt": "second client's prompt",
            "workspace": workspace,
            "harness": HARNESS,
            "session": "s-b",
        }),
    );
    assert_eq!(first_answer["ok"], true, "{first_answer}");
    assert_eq!(second_answer["ok"], true, "{second_answer}");
    assert_eq!(first_answer["id"], 1);
    assert_eq!(second_answer["id"], 1);
    let first_run = first_answer["run"].as_str().expect("run id").to_string();
    let second_run = second_answer["run"].as_str().expect("run id").to_string();
    assert_ne!(first_run, second_run, "two runs never share one durable id");

    // Both runs are live; cancelling the first leaves the second alone.
    wait_run(&mut first, &second_run, "active", |run| {
        matches!(
            run["state"].as_str(),
            Some("queued" | "running" | "waiting")
        )
    });
    let cancelled = first.call_ok("cancel", json!({"run": first_run}));
    assert_eq!(cancelled["cancelled"], true);
    // the harness acknowledges the interrupt by ending its turn; only then is
    // the cancelled run terminal
    env.send(HarnessEvent::SessionStatus {
        session: SessionId::new("s-a"),
        state: SessionState::Idle,
    });
    let first_snapshot = wait_run(&mut first, &first_run, "cancelled", |run| {
        run["state"] == "cancelled"
    });
    assert_eq!(first_snapshot["cancel_requested"], true);
    let second_snapshot = first.call_ok("run", json!({"run": second_run}));
    assert!(
        matches!(
            second_snapshot["state"].as_str(),
            Some("queued" | "running" | "waiting")
        ),
        "the other client's run is untouched: {second_snapshot}"
    );

    // The second run still completes with its own answer.
    env.complete_turn("s-b", "second client's answer");
    let completed = wait_run(&mut first, &second_run, "completed", |run| {
        run["state"] == "completed"
    });
    assert_eq!(completed["result"], "second client's answer");
    assert_eq!(completed["session"], "s-b");

    env.shutdown();
}

#[test]
fn a_push_between_the_bytes_of_a_request_does_not_lose_it() {
    let env = DoorEnv::start("push-mid-request");
    let mut reader = env.authed();
    reader.call_ok("subscribe", json!({"subscription": "all"}));
    let mut trigger = env.authed();
    let workspace = env.workspace.to_string_lossy().to_string();

    // Half a request sits on the wire with no newline yet.
    reader.write_raw("{\"id\":42,\"cmd\":\"ru");
    // The other connection causes runtime events, which push status/run-state
    // frames to every subscribed connection while the frame is half-read.
    let started = trigger.call_ok(
        "run-prompt",
        json!({
            "prompt": "push mid request",
            "workspace": workspace,
            "harness": HARNESS,
            "session": "s-a",
            "background": true,
        }),
    );
    let run = started["run"].as_str().expect("run id").to_string();
    // A push lands before the half-written request is completed.
    let push = reader.read_until("a status push", |frame| {
        frame.get("event").and_then(Value::as_str) == Some("status")
            || frame.get("event").and_then(Value::as_str) == Some("run-state")
    });
    assert!(
        push.get("event").and_then(Value::as_str).is_some(),
        "the interleaved push is a door push: {push}"
    );

    // Finishing the request now gets its answer: the push did not eat the
    // half-read frame.
    reader.write_raw("ns\"}\n");
    let answer = reader.read_until("the runs answer", |frame| {
        frame.get("id").and_then(Value::as_u64) == Some(42)
    });
    assert_eq!(answer["ok"], true, "{answer}");
    let runs = answer["runs"].as_array().expect("runs array");
    assert!(
        runs.iter()
            .any(|entry| entry["run"].as_str() == Some(run.as_str())),
        "the runs answer names the live run: {answer}"
    );

    env.shutdown();
}

#[test]
fn run_state_pushes_carry_the_durable_run_id_and_cancel_targets_it() {
    let env = DoorEnv::start("run-state");
    let mut wire = env.authed();
    wire.call_ok("subscribe", json!({"subscription": "all"}));
    let workspace = env.workspace.to_string_lossy().to_string();
    let answer = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "watch my run",
            "workspace": workspace,
            "harness": HARNESS,
            "session": "s-a",
            "background": true,
        }),
    );
    let run = answer["run"].as_str().expect("run id").to_string();
    let pushed = wire.read_until("a run-state push", |frame| {
        frame["event"] == "run-state" && frame["run"].as_str() == Some(run.as_str())
    });
    assert_eq!(
        pushed["run"],
        run.as_str(),
        "the push names the durable run"
    );
    assert_ne!(
        pushed["id"],
        json!(1),
        "the push is not a client request id"
    );

    let cancelled = wire.call_ok("cancel", json!({"run": run}));
    assert_eq!(cancelled["cancelled"], true);
    let terminal = wire.read_until("the cancelled run-state", |frame| {
        frame["event"] == "run-state"
            && frame["run"].as_str() == Some(run.as_str())
            && frame["state"] == "cancelled"
    });
    assert_eq!(terminal["state"], "cancelled");

    env.shutdown();
}

#[test]
fn a_dead_backend_settles_the_run_instead_of_parking_the_client() {
    let env = DoorEnv::start("dead-backend");
    let mut wire = env.authed();
    let workspace = env.workspace.to_string_lossy().to_string();
    let answer = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "will die with the harness",
            "workspace": workspace,
            "harness": HARNESS,
            "session": "s-a",
        }),
    );
    let run = answer["run"].as_str().expect("run id").to_string();
    // let the run reach the adapter before the fake child "dies": an
    // accepted/sent run is attached to the dead instance, while a still-queued
    // follow-up is deliberately reused on the replacement (ADR-style rule)
    wait_run(&mut wire, &run, "a sent turn", |run| {
        run["sent"].as_bool().unwrap_or(false)
    });
    // the fake child dies under the running turn
    env.send(HarnessEvent::Exited);
    let snapshot = wait_run(&mut wire, &run, "a terminal failure", |run| {
        matches!(
            run["state"].as_str(),
            Some("failed" | "interrupted" | "cancelled")
        )
    });
    assert_eq!(
        snapshot["state"], "failed",
        "a dead backend fails the run: {snapshot}"
    );
    assert!(
        snapshot["error"]
            .as_str()
            .is_some_and(|error| error.contains("exited")),
        "the run names why it ended: {snapshot}"
    );
    // a later run still starts a fresh harness rather than waiting forever
    let next = wire.call_ok(
        "run-prompt",
        json!({
            "prompt": "next run",
            "workspace": env.workspace.to_string_lossy(),
            "harness": HARNESS,
            "session": "s-b",
        }),
    );
    let next_run = next["run"].as_str().expect("run id").to_string();
    assert_ne!(next_run, run);

    env.shutdown();
}
