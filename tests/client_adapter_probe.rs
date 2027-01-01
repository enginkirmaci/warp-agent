//! T21 GUI protocol-4 client adapter probes. Headless: a std-only fake door
//! supplies protocol-4 frames in a scratch endpoint directory; the adapter runs
//! on its own background thread and is driven only through its command/event
//! seam. No GPUI window, legacy net thread, harness child or real CLI host is
//! involved.

mod client_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use serde_json::{Value, json};
use warp_agent::client::{
    ClientError, ClientEvent, ClientRuntime, ClientSender, ClientState, RunPrompt,
    RunPromptAttachment, SubscriptionFilter, Timing,
};
use warpui_kit_platform::door::MAX_LINE;

use client_support::FakeDoor;

static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn home_lock() -> std::sync::MutexGuard<'static, ()> {
    HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-client-adapter-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("scratch root");
    root
}

fn fast_timing() -> Timing {
    Timing {
        connect: Duration::from_millis(400),
        call: Duration::from_millis(1_200),
        retry: Duration::from_millis(20),
    }
}

fn wait_event(
    events: &Receiver<ClientEvent>,
    mut wanted: impl FnMut(&ClientEvent) -> bool,
) -> ClientEvent {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match events.try_recv() {
            Ok(event) => {
                if wanted(&event) {
                    return event;
                }
            }
            Err(async_channel::TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "client adapter never delivered the expected event"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(async_channel::TryRecvError::Closed) => {
                panic!("client adapter event lane closed before the expected event")
            }
        }
    }
}

fn wait_state(
    events: &Receiver<ClientEvent>,
    mut wanted: impl FnMut(&ClientState) -> bool,
) -> ClientState {
    match wait_event(
        events,
        |event| matches!(event, ClientEvent::State(state) if wanted(state)),
    ) {
        ClientEvent::State(state) => state,
        other => panic!("expected a state event, got {other:?}"),
    }
}

fn attach_with_events(
    door: &FakeDoor,
    timing: Timing,
) -> (ClientRuntime, ClientSender, Receiver<ClientEvent>) {
    let (tx, rx) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(door.endpoint_dir().to_path_buf(), tx, timing);
    let sender = runtime.sender();
    wait_state(&rx, |state| matches!(state, ClientState::Attached));
    (runtime, sender, rx)
}

fn stop_runtime(mut runtime: ClientRuntime, events: &Receiver<ClientEvent>) {
    runtime.stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !events.is_closed() {
        assert!(
            Instant::now() < deadline,
            "stopping the client runtime closes its event lane"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.metadata().expect("metadata").is_dir() {
                stack.push(path);
            } else {
                files.push((path.clone(), fs::read(&path).unwrap_or_default()));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn adapter_attaches_and_drives_runtime_snapshots_and_runs() {
    let _home = home_lock();
    let root = scratch("snapshots");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let before = snapshot(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());
    // Before any explicit snapshot/harness/run request, attach performs only
    // ping + gui-attach: no prompt, harness, UI or shutdown command sneaks in.
    let pre_requests = door.requests();
    let pre_commands: Vec<&str> = pre_requests
        .iter()
        .filter_map(|frame| frame["cmd"].as_str())
        .collect();
    assert_eq!(
        pre_commands,
        ["ping", "gui-attach"],
        "initial attach commands"
    );
    for forbidden in [
        "run-prompt",
        "harness",
        "run",
        "runs",
        "cancel",
        "settings-set",
        "gui-reply",
        "open-workspace",
        "new-chat",
        "shutdown",
    ] {
        assert!(
            !pre_commands.contains(&forbidden),
            "pre-explicit traffic must not contain {forbidden}: {pre_commands:?}"
        );
    }

    let status = sender.status().recv_blocking().expect("status");
    assert_eq!(status["protocol"], 4);
    assert_eq!(status["pid"], 4242);
    assert_eq!(status["gui_attached"], true);
    assert_eq!(status["workspaces"][0]["sessions"][0]["id"], "s-1");

    let settings = sender.settings().recv_blocking().expect("settings");
    assert_eq!(settings["settings"]["marker"], "settings-snapshot");
    let saved = sender
        .settings_set(json!({"default_harness": "opencode", "marker": "saved"}))
        .recv_blocking()
        .expect("settings-set");
    assert_eq!(saved["settings"]["marker"], "saved");

    let sessions = sender
        .sessions(Some("opencode"))
        .recv_blocking()
        .expect("sessions");
    assert_eq!(sessions["sessions"][0]["id"], "s-1");
    assert_eq!(sessions["sessions"][0]["ownership"], "runtime");
    let session = sender
        .session("s-1", Some("opencode"))
        .recv_blocking()
        .expect("session");
    assert_eq!(session["session_id"], "s-1");

    let models = sender
        .models(Some("opencode"), true)
        .recv_blocking()
        .expect("models");
    assert_eq!(models["models"][0], "model-a");
    assert_eq!(models["catalog"][0]["harness"], "opencode");

    let accepted = sender
        .run_prompt(RunPrompt {
            prompt: "hello runtime".into(),
            workspace: Some("/tmp/client-work".into()),
            harness: Some("opencode".into()),
            model: Some("model-a".into()),
            variant: Some("high".into()),
            background: true,
            idempotency: Some("gui-key-1".into()),
            attachments: vec![RunPromptAttachment {
                filename: "ref.txt".into(),
                mime: "text/plain".into(),
                data: Arc::new(b"hello".to_vec()),
            }],
            ..RunPrompt::default()
        })
        .recv_blocking()
        .expect("run-prompt");
    assert_eq!(accepted["run"], "run-1");
    assert_eq!(accepted["state"], "running");
    let recorded = door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt wire frame");
    assert_eq!(recorded["prompt"], "hello runtime");
    assert_eq!(recorded["workspace"], "/tmp/client-work");
    assert_eq!(recorded["harness"], "opencode");
    assert_eq!(recorded["model"], "model-a");
    assert_eq!(recorded["variant"], "high");
    assert_eq!(recorded["background"], true);
    assert_eq!(recorded["idempotency"], "gui-key-1");
    assert_eq!(
        recorded["attachments"],
        json!([{
            "filename": "ref.txt",
            "mime": "text/plain",
            "data": "aGVsbG8=",
        }]),
        "composer attachments reach the runtime as base64 wire files"
    );

    let run = sender.run("run-1").recv_blocking().expect("run");
    assert_eq!(run["run"], "run-1");
    assert_eq!(run["state"], "running");
    let runs = sender.runs(Some(5)).recv_blocking().expect("runs");
    assert_eq!(runs["runs"][0]["run"], "run-1");
    let cancelled = sender.cancel("run-1").recv_blocking().expect("cancel");
    assert_eq!(cancelled["run"], "run-1");
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["state"], "cancelled");

    let transcript = sender
        .harness_call(
            "transcript",
            json!({"harness": "opencode", "session": "s-1"}),
        )
        .recv_blocking()
        .expect("harness call");
    assert_eq!(transcript["messages"][0]["message"]["id"], "m-1");

    // The adapter is a reader of the published endpoint, not its owner: no
    // file was created or rewritten and no harness/child command was issued.
    let after = snapshot(&endpoint);
    assert_eq!(after, before, "adapter must not write endpoint state");
    let commands: Vec<String> = door
        .requests()
        .iter()
        .filter_map(|frame| frame["cmd"].as_str().map(str::to_string))
        .collect();
    assert!(commands.contains(&"ping".to_string()));
    assert!(commands.contains(&"gui-attach".to_string()));
    assert!(
        !commands.iter().any(|command| matches!(
            command.as_str(),
            "shutdown" | "gui-reply" | "open-workspace" | "new-chat"
        )),
        "attach/snapshot reads must not send control, UI or shutdown commands: {commands:?}"
    );
    assert!(
        !door.requests().iter().any(|frame| {
            (frame["cmd"] == "harness"
                && matches!(
                    frame["method"].as_str(),
                    Some("create" | "start" | "send_prompt")
                ))
                || frame["cmd"] == "shutdown"
        }),
        "adapter must not create sessions, start harnesses, send client prompts or stop the host"
    );
    assert_eq!(door.attached_connection_count(), 1);

    stop_runtime(runtime, &events);
    assert_eq!(
        snapshot(&endpoint),
        before,
        "adapter never owns/writes endpoint"
    );
}

#[test]
fn second_attach_is_refused_and_first_gui_receives_focus() {
    let _home = home_lock();
    let root = scratch("second-attach");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (first, _first_sender, first_events) = attach_with_events(&door, fast_timing());

    let (second_tx, second_events) = async_channel::unbounded::<ClientEvent>();
    let second = ClientRuntime::spawn_with(endpoint.clone(), second_tx, fast_timing());
    let refusal = wait_state(&second_events, |state| {
        matches!(state, ClientState::AttachRefused { .. })
    });
    let ClientState::AttachRefused { reason } = refusal else {
        unreachable!()
    };
    assert!(reason.contains("gui-already-attached"), "{reason}");
    let failed = wait_event(&second_events, |event| {
        matches!(event, ClientEvent::AttachFailed { .. })
    });
    match failed {
        ClientEvent::AttachFailed { error } => {
            assert!(error.contains("gui-already-attached"), "{error}");
        }
        _ => unreachable!(),
    }
    let focus = wait_event(&first_events, |event| {
        matches!(event, ClientEvent::Focus { .. })
    });
    match focus {
        ClientEvent::Focus { reason } => {
            assert_eq!(reason.as_deref(), Some("gui-already-attached"));
        }
        _ => unreachable!(),
    }
    assert_eq!(door.attached_connection_count(), 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while door.connection_count() > 1 {
        assert!(
            Instant::now() < deadline,
            "the refused second GUI closes its connection"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(door.connection_count(), 1);
    // Wait well past Timing::retry: an attach refusal must NOT auto-retry.
    let pings = door.request_count("ping");
    let attaches = door.request_count("gui-attach");
    std::thread::sleep(fast_timing().retry * 6);
    assert_eq!(
        door.request_count("ping"),
        pings,
        "no retry ping after attach refusal"
    );
    assert_eq!(
        door.request_count("gui-attach"),
        attaches,
        "no retry gui-attach after attach refusal"
    );
    assert_eq!(door.connection_count(), 1);

    stop_runtime(second, &second_events);
    stop_runtime(first, &first_events);
}

#[test]
fn subscriptions_preserve_push_order_and_request_id_correlation() {
    let _home = home_lock();
    let root = scratch("subscriptions-order");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());

    let ack = sender
        .subscribe(
            "sub-1",
            SubscriptionFilter {
                harness: Some("opencode".into()),
                ..SubscriptionFilter::default()
            },
        )
        .recv_blocking()
        .expect("subscribe");
    assert_eq!(ack["subscription"], "sub-1");
    let frames = [
        json!({"event": "status", "subscription": "sub-1", "data": {"seq": 1}}),
        json!({"event": "harness-event", "subscription": "sub-1",
               "harness": "opencode", "session": "s-1", "type": "session-status",
               "data": {"state": "busy"}}),
        json!({"event": "run-state", "subscription": "sub-1",
               "run": "run-1", "state": "running"}),
    ];
    for frame in &frames {
        door.push_attached(frame.clone());
    }
    let mut received = Vec::new();
    for expected in &frames {
        let event = wait_event(&events, |event| match event {
            ClientEvent::Push { frame, .. } => frame["event"] == expected["event"],
            _ => false,
        });
        match event {
            ClientEvent::Push {
                subscription,
                frame,
            } => {
                assert_eq!(subscription.as_deref(), Some("sub-1"));
                received.push(frame);
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(received, frames.to_vec(), "push order is preserved");

    let unsubscribed = sender
        .unsubscribe("sub-1")
        .recv_blocking()
        .expect("unsubscribe");
    assert_eq!(unsubscribed["unsubscribed"], true);
    assert!(door.requests().iter().any(|frame| {
        frame["cmd"] == "subscribe"
            && frame["subscription"] == "sub-1"
            && frame["harness"] == "opencode"
    }));
    assert!(
        door.requests()
            .iter()
            .any(|frame| frame["cmd"] == "unsubscribe" && frame["subscription"] == "sub-1")
    );

    // Out-of-order answers still land on the request that asked: status is
    // delayed while settings is answered immediately on the same connection.
    door.delay_command("status", Duration::from_millis(90));
    let status = sender.status();
    let settings = sender.settings();
    let settings_result = settings.recv_blocking().expect("settings first");
    assert_eq!(settings_result["settings"]["marker"], "settings-snapshot");
    let status_result = status.recv_blocking().expect("status after delay");
    assert_eq!(status_result["protocol"], 4);
    let wire_ids: Vec<u64> = door
        .requests()
        .iter()
        .filter(|frame| matches!(frame["cmd"].as_str(), Some("status" | "settings")))
        .filter_map(|frame| frame["id"].as_u64())
        .collect();
    assert!(wire_ids.len() >= 2);
    assert!(
        wire_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == wire_ids.len(),
        "request ids are unique on the wire: {wire_ids:?}"
    );

    stop_runtime(runtime, &events);
}

/// The host hangs up on a line over the limit, which used to fail every other
/// pending request too. The client refuses it by name and stays attached.
#[test]
fn an_oversize_prompt_is_refused_and_the_connection_stays() {
    let _home = home_lock();
    let root = scratch("oversize-prompt");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, _events) = attach_with_events(&door, fast_timing());

    let error = sender
        .run_prompt(RunPrompt {
            attachments: vec![RunPromptAttachment {
                filename: "huge.png".into(),
                mime: "image/png".into(),
                data: Arc::new(vec![0; MAX_LINE]),
            }],
            ..RunPrompt::new("look at this")
        })
        .recv_blocking()
        .expect_err("over the door line");
    assert!(
        matches!(&error, ClientError::Refused(reason) if reason.contains("the limit is 8 MB")),
        "{error:?}"
    );
    assert_eq!(door.request_count("run-prompt"), 0);
    sender
        .run_prompt(RunPrompt::new("small"))
        .recv_blocking()
        .expect("the same connection still answers");
    assert_eq!(door.request_count("gui-attach"), 1, "never reconnected");
    drop(runtime);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn run_prompt_disconnect_fails_pending_without_resending_the_prompt() {
    let _home = home_lock();
    let root = scratch("no-resend");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());

    door.close_on_next("run-prompt");
    let reply = sender.run_prompt(RunPrompt {
        prompt: "only once".into(),
        workspace: Some("/tmp/client-work".into()),
        background: false,
        idempotency: Some("gui-retry-key".into()),
        ..RunPrompt::default()
    });
    let error = reply
        .recv_blocking()
        .expect_err("connection closed mid-submit");
    assert!(
        matches!(error, ClientError::Disconnected(_)),
        "expected named disconnect, got {error:?}"
    );
    wait_state(&events, |state| {
        matches!(state, ClientState::Disconnected { .. })
    });
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    std::thread::sleep(Duration::from_millis(120));
    let prompts_frames = door.requests();
    let prompts: Vec<&Value> = prompts_frames
        .iter()
        .filter(|frame| frame["cmd"] == "run-prompt" && frame["prompt"] == "only once")
        .collect();
    assert_eq!(
        prompts.len(),
        1,
        "the adapter never resends a prompt on reconnect"
    );
    assert_eq!(prompts[0]["idempotency"], "gui-retry-key");
    assert!(
        sender.status().recv_blocking().is_ok(),
        "reattached and usable"
    );
    stop_runtime(runtime, &events);
}

#[test]
fn ask_replies_are_explicit_and_events_never_create_sessions() {
    let _home = home_lock();
    let root = scratch("asks-explicit");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());

    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-1",
        "type": "session-created", "data": {"title": "from event"}
    }));
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-1",
        "type": "permission-asked",
        "data": {"id": "perm-1", "action": "bash", "resources": ["ls"]}
    }));
    door.push_attached(json!({
        "event": "harness-event", "harness": "opencode", "session": "s-1",
        "type": "question-asked",
        "data": {"id": "form-1", "title": "Proceed?", "fields": []}
    }));
    for wanted in ["session-created", "permission-asked", "question-asked"] {
        wait_event(&events, |event| match event {
            ClientEvent::Push { frame, .. } => frame["type"] == wanted,
            _ => false,
        });
    }
    // Nothing was auto-answered and the session-created event did not create a
    // session or send a prompt through the client.
    let harness_requests_before: Vec<Value> = door
        .requests()
        .into_iter()
        .filter(|frame| frame["cmd"] == "harness")
        .collect();
    assert!(
        harness_requests_before.is_empty(),
        "no automatic ask reply/session creation: {harness_requests_before:?}"
    );

    let permissions = sender
        .permissions("opencode", "s-1")
        .recv_blocking()
        .expect("permissions");
    assert_eq!(permissions["permissions"][0]["id"], "perm-1");
    let forms = sender
        .forms("opencode", "s-1")
        .recv_blocking()
        .expect("forms");
    assert_eq!(forms["forms"][0]["id"], "form-1");
    let replied = sender
        .reply_permission("opencode", "s-1", "perm-1", "once")
        .recv_blocking()
        .expect("reply_permission");
    assert_eq!(replied, json!({}));
    let formed = sender
        .reply_form("opencode", "s-1", "form-1", json!({"target": "release"}))
        .recv_blocking()
        .expect("reply_form");
    assert_eq!(formed, json!({}));

    let frames = door.requests();
    let call = |method: &str| -> &Value {
        frames
            .iter()
            .find(|frame| frame["cmd"] == "harness" && frame["method"] == method)
            .unwrap_or_else(|| panic!("missing harness method {method}: {frames:?}"))
    };
    assert_eq!(call("permissions")["params"]["session"], "s-1");
    assert_eq!(call("forms")["params"]["session"], "s-1");
    assert_eq!(call("reply_permission")["params"]["session"], "s-1");
    assert_eq!(call("reply_permission")["params"]["request"], "perm-1");
    assert_eq!(call("reply_permission")["params"]["decision"], "once");
    assert_eq!(call("reply_form")["params"]["form"], "form-1");
    assert_eq!(call("reply_form")["params"]["values"]["target"], "release");
    assert!(
        !frames.iter().any(|frame| {
            frame["cmd"] == "harness"
                && matches!(frame["method"].as_str(), Some("create" | "send_prompt"))
        }),
        "events/ask replies must not create sessions or use client-owned send_prompt"
    );
    stop_runtime(runtime, &events);
}

#[test]
fn gui_call_events_forward_and_gui_replies_correlate() {
    let _home = home_lock();
    let root = scratch("gui-call");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());

    door.push_gui_call(
        "gui-call-1",
        "open-workspace",
        json!({"path": "/tmp/opened", "workspace": "/tmp/opened"}),
    );
    let open = wait_event(&events, |event| {
        matches!(event, ClientEvent::GuiCall { .. })
    });
    match &open {
        ClientEvent::GuiCall {
            correlation,
            command,
            params,
            frame,
        } => {
            assert_eq!(correlation, "gui-call-1");
            assert_eq!(command, "open-workspace");
            assert_eq!(params["path"], "/tmp/opened");
            assert_eq!(frame["event"], "gui-call");
            assert_eq!(frame["cmd"], "open-workspace");
        }
        _ => unreachable!(),
    }
    let name = match &open {
        ClientEvent::GuiCall { command, .. } => command.clone(),
        _ => unreachable!(),
    };
    assert_eq!(name, "open-workspace");
    let ack = sender
        .gui_reply("gui-call-1", Ok(json!({"workspace": "/tmp/opened"})))
        .recv_blocking()
        .expect("gui-reply result");
    assert_eq!(ack["acknowledged"], true);
    assert_eq!(ack["correlation"], "gui-call-1");

    door.push_gui_call(
        "gui-call-2",
        "new-chat",
        json!({"workspace": "general", "prefill": "hello", "auto_send": true}),
    );
    let new_chat = wait_event(&events, |event| {
        matches!(event, ClientEvent::GuiCall { .. })
    });
    match new_chat {
        ClientEvent::GuiCall {
            correlation,
            command,
            params,
            ..
        } => {
            assert_eq!(correlation, "gui-call-2");
            assert_eq!(command, "new-chat");
            assert_eq!(params["workspace"], "general");
            assert_eq!(params["prefill"], "hello");
            assert_eq!(params["auto_send"], true);
        }
        _ => unreachable!(),
    }
    sender
        .gui_reply("gui-call-2", Err("invalid: folder does not exist".into()))
        .recv_blocking()
        .expect("gui-reply error");

    let reply_frames = door.requests();
    let replies: Vec<&Value> = reply_frames
        .iter()
        .filter(|frame| frame["cmd"] == "gui-reply")
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["correlation"], "gui-call-1");
    assert_eq!(replies[0]["result"]["workspace"], "/tmp/opened");
    assert!(replies[0].get("error").is_none());
    assert_eq!(replies[1]["correlation"], "gui-call-2");
    assert_eq!(replies[1]["error"], "invalid: folder does not exist");
    assert!(replies[1].get("result").is_none());

    door.push_focus("gui-already-attached");
    let focus = wait_event(&events, |event| matches!(event, ClientEvent::Focus { .. }));
    match focus {
        ClientEvent::Focus { reason } => {
            assert_eq!(reason.as_deref(), Some("gui-already-attached"))
        }
        _ => unreachable!(),
    }
    stop_runtime(runtime, &events);
}

#[test]
fn old_owner_v3_and_unknown_are_named_states() {
    let _home = home_lock();
    let root = scratch("old-owner");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    door.set_ping(3, "warp-agent");
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), tx, fast_timing());
    let sender = runtime.sender();
    let state = wait_state(&events, |state| {
        matches!(state, ClientState::OldOwner { .. })
    });
    assert_eq!(state, ClientState::OldOwner { version: Some(3) });
    assert!(!matches!(state, ClientState::Attached));
    // Old owners are not replaced or auto-retried in a loop.
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(door.request_count("ping"), 1);
    // An explicit reconnect re-tries; once a protocol-4 owner replaces the v3
    // door the adapter attaches normally.
    door.set_ping(4, "warp-agent");
    sender.reconnect();
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    stop_runtime(runtime, &events);

    let endpoint = root.join("endpoint-unknown");
    let door = FakeDoor::start(&endpoint);
    door.set_ping(4, "not-warp-agent");
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint, tx, fast_timing());
    let state = wait_state(&events, |state| {
        matches!(state, ClientState::OldOwner { .. })
    });
    assert_eq!(state, ClientState::OldOwner { version: None });
    stop_runtime(runtime, &events);
}

#[test]
fn auth_refusal_retries_with_rotated_token_and_timeout_is_named() {
    let _home = home_lock();
    let root = scratch("auth-retry");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    door.set_reject_auth(true);
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), tx, fast_timing());
    wait_state(&events, |state| matches!(state, ClientState::AuthRefused));

    // Rotate the published token while auth is still refused so the retry must
    // re-read `ipc.token` and succeed with the new value.
    door.rotate_token("rotated-token");
    door.set_reject_auth(false);
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    assert_eq!(door.token(), "rotated-token");
    assert_eq!(door.request_count("gui-attach"), 1);
    stop_runtime(runtime, &events);

    let root = scratch("connect-timeout");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    door.set_silent_ping(true);
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    let timing = Timing {
        connect: Duration::from_millis(120),
        call: Duration::from_millis(500),
        retry: Duration::from_millis(20),
    };
    let runtime = ClientRuntime::spawn_with(endpoint.clone(), tx, timing);
    wait_state(&events, |state| matches!(state, ClientState::Timeout));
    stop_runtime(runtime, &events);
}

#[test]
fn request_timeout_is_named_and_does_not_resend() {
    let _home = home_lock();
    let root = scratch("request-timeout");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let timing = Timing {
        connect: Duration::from_millis(300),
        call: Duration::from_millis(90),
        retry: Duration::from_millis(20),
    };
    door.delay_command("status", Duration::from_millis(400));
    let (runtime, sender, events) = attach_with_events(&door, timing);
    let error = sender
        .status()
        .recv_blocking()
        .expect_err("status times out");
    assert!(matches!(error, ClientError::Timeout), "got {error:?}");
    // A request deadline is local to its request: the connection is still the
    // attached one, so the adapter neither reconnects nor reports Timeout as a
    // connection state. A slow answer is not mistaken for a dead door.
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        door.request_count("ping"),
        1,
        "a request timeout does not tear down and re-handshake the door"
    );
    assert_eq!(door.attached_connection_count(), 1);
    assert!(
        sender.settings().recv_blocking().is_ok(),
        "the same attachment keeps serving requests after one times out"
    );
    assert_eq!(
        door.request_count("status"),
        1,
        "no automatic request retry"
    );
    stop_runtime(runtime, &events);
}

#[test]
fn one_request_timeout_leaves_its_sibling_answered_and_drops_the_late_answer() {
    let _home = home_lock();
    let root = scratch("concurrent-request-timeout");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let timing = Timing {
        connect: Duration::from_millis(400),
        call: Duration::from_millis(90),
        retry: Duration::from_millis(20),
    };
    // `status` outlives its own deadline; `settings` is prompt. Both are in
    // flight on the same attached connection when the deadline expires.
    door.delay_command("status", Duration::from_millis(260));
    let (runtime, sender, events) = attach_with_events(&door, timing);
    let slow = sender.status();
    let fast = sender.settings();
    let fast_value = fast
        .recv_blocking()
        .expect("the concurrent request is not failed by its sibling's deadline");
    assert_eq!(fast_value["settings"]["marker"], "settings-snapshot");
    let error = slow.recv_blocking().expect_err("status times out");
    assert!(matches!(error, ClientError::Timeout), "got {error:?}");
    // The late answer arrives with an id the adapter no longer tracks: it must
    // be dropped, never surfaced as an unsolicited push. Watch the event lane
    // until the delayed answer has had time to land.
    let watch_until = Instant::now() + Duration::from_millis(600);
    let mut surfaced: Vec<Value> = Vec::new();
    while Instant::now() < watch_until {
        while let Ok(event) = events.try_recv() {
            match event {
                ClientEvent::Push { frame, .. } if frame.get("id").is_some() => {
                    surfaced.push(frame)
                }
                ClientEvent::State(ClientState::Disconnected { .. }) => {
                    surfaced.push(json!({"disconnected": true}))
                }
                ClientEvent::State(ClientState::Timeout) => surfaced.push(json!({"timeout": true})),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        surfaced.is_empty(),
        "no late answer surfaced as a push and no connection teardown: {surfaced:?}"
    );
    // Still the one attached connection, still usable, and the timed-out
    // request was never re-sent.
    assert_eq!(door.request_count("ping"), 1, "no re-handshake");
    assert_eq!(door.attached_connection_count(), 1);
    assert_eq!(
        door.request_count("status"),
        1,
        "no automatic request retry"
    );
    assert!(
        sender.settings().recv_blocking().is_ok(),
        "still attached after a sibling timed out"
    );
    stop_runtime(runtime, &events);
}

#[test]
fn unexpected_disconnect_and_graceful_shutdown_have_named_states() {
    let _home = home_lock();
    let root = scratch("disconnect");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, _sender, events) = attach_with_events(&door, fast_timing());
    door.close_connections();
    let disconnected = wait_state(&events, |state| {
        matches!(state, ClientState::Disconnected { .. })
    });
    let ClientState::Disconnected { reason } = disconnected else {
        unreachable!()
    };
    assert!(!reason.is_empty());
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    stop_runtime(runtime, &events);

    let root = scratch("shutdown");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, sender, events) = attach_with_events(&door, fast_timing());
    door.delay_command("status", Duration::from_millis(400));
    let pending = sender.status();
    door.push_subscribe_closed("app shutting down");
    wait_state(&events, |state| matches!(state, ClientState::Shutdown));
    let pending_error = pending
        .recv_blocking()
        .expect_err("a pending request fails when the host shuts down");
    assert!(
        matches!(pending_error, ClientError::Shutdown),
        "got {pending_error:?}"
    );
    let shutdown = wait_event(&events, |event| {
        matches!(event, ClientEvent::Shutdown { .. })
    });
    match shutdown {
        ClientEvent::Shutdown { reason } => {
            assert_eq!(reason.as_deref(), Some("app shutting down"))
        }
        _ => unreachable!(),
    }
    door.close_connections();
    std::thread::sleep(Duration::from_millis(160));
    assert_eq!(
        door.connection_count(),
        0,
        "graceful host shutdown is not automatically reconnected"
    );
    let ping_count = door.request_count("ping");
    assert!(ping_count >= 1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        door.request_count("ping"),
        ping_count,
        "no reconnect ping after shutdown"
    );
    let error = sender
        .status()
        .recv_blocking()
        .expect_err("requests after host shutdown are named");
    assert!(matches!(error, ClientError::Shutdown), "got {error:?}");
    assert!(
        !door
            .requests()
            .iter()
            .any(|frame| frame["cmd"] == "shutdown"),
        "the GUI adapter detaches and never sends host shutdown"
    );
    stop_runtime(runtime, &events);
}

struct HomeGuard {
    home: PathBuf,
    old_home: Option<std::ffi::OsString>,
    old_profile: Option<std::ffi::OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home = scratch(name);
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        // edition 2024 marks the process environment as unsafe to mutate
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
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn default_endpoint_uses_the_app_folder_under_a_scratch_home() {
    let _home = home_lock();
    let home = HomeGuard::new("scratch-home");
    let endpoint = home.home.join(".warp").join("agent");
    let _door = FakeDoor::start(&endpoint);
    let before = snapshot(&home.home);
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    // `spawn` (not `spawn_with`) resolves `~/.warp/agent` from AppPaths for
    // this process's scratch HOME.
    let mut runtime = ClientRuntime::spawn(tx);
    let sender = runtime.sender();
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    assert_eq!(
        sender.status().recv_blocking().expect("status")["pid"],
        4242
    );
    runtime.stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !events.is_closed() {
        assert!(Instant::now() < deadline, "scratch-HOME runtime stops");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        snapshot(&home.home),
        before,
        "the default-endpoint adapter creates no host/state files under HOME"
    );
}

#[test]
fn client_adapter_source_guards_keep_legacy_ownership_out_and_legacy_default() {
    let _home = home_lock();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let client = fs::read_to_string(manifest_dir.join("src/client.rs")).expect("client source");
    let code: String = client
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let lower = code.to_ascii_lowercase();
    assert!(
        !lower.contains("gpui::") && !lower.contains("use gpui") && !lower.contains("gpui_kit"),
        "adapter must not use GPUI types"
    );
    for forbidden in [
        "spawn_net_thread",
        "crate::oc",
        "crate::ipc",
        "host::serve",
        "RuntimeService",
        "DoorServer",
        "TcpListener",
        "std::process::Command",
        "Command::new",
        "std::process",
        "tokio::process",
        "tokio::fs",
        "std::net::TcpListener",
        "UnixListener",
        "UdpSocket",
        "std::fs",
        "fs::",
        "File::",
        "OpenOptions",
        "remove_file",
        "create_dir",
        "warp_agent::",
    ] {
        assert!(
            !code.contains(forbidden),
            "adapter must not own the legacy runtime/door or spawn processes: {forbidden}"
        );
    }
    assert!(client.contains("warp_agent_core"));
    assert!(client.contains("TcpStream"));
    assert!(
        client.contains("read_endpoint_in") || client.contains("read_endpoint"),
        "adapter discovers the published endpoint"
    );

    let lib = fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("lib source");
    assert!(lib.contains("pub mod client;"), "client module is exported");
    // T22 cut the app over: production startup ensures/attaches the protocol-4
    // runtime and builds the store in runtime mode. The old embedded owner and
    // its fallback must not remain in the production entry point.
    for forbidden in [
        "oc::spawn_net_thread",
        "spawn_net_thread",
        "ipc::try_forward",
        "reap_stale_children",
        "Store::new(cx, net_sender, flow_sender)",
    ] {
        assert!(
            !lib.contains(forbidden),
            "T22 production startup must not own the legacy runtime/door: {forbidden}"
        );
    }
    assert!(
        lib.contains("startup::prepare"),
        "production startup ensures/attaches through the shared companion helper"
    );
    assert!(
        lib.contains("Store::new_runtime"),
        "production startup constructs the Store over the protocol-4 client"
    );
    let core_protocol =
        fs::read_to_string(manifest_dir.join("crates/warp-agent-core/src/protocol.rs"))
            .expect("core protocol");
    assert!(
        !core_protocol.to_ascii_lowercase().contains("gpui"),
        "core protocol code has no GPUI types"
    );
}

#[test]
fn oversized_line_without_newline_drops_the_connection_with_a_named_state() {
    let _home = home_lock();
    let root = scratch("oversized-frame");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    let (runtime, _sender, events) = attach_with_events(&door, fast_timing());
    // More than MAX_LINE bytes with no newline: a bounded read must reject the
    // frame instead of waiting for a terminator or buffering without bound.
    let oversized = vec![b'x'; MAX_LINE + 128];
    door.write_raw_attached(&oversized);
    let disconnected = wait_state(&events, |state| {
        matches!(state, ClientState::Disconnected { .. })
    });
    let ClientState::Disconnected { reason } = disconnected else {
        unreachable!()
    };
    assert!(
        reason.contains("exceeds") || reason.contains("line limit"),
        "oversized frame has a named disconnect reason: {reason}"
    );
    wait_state(&events, |state| matches!(state, ClientState::Attached));
    stop_runtime(runtime, &events);
}

#[test]
fn handshake_timeout_is_one_absolute_bound_despite_pre_ping_pushes() {
    let _home = home_lock();
    let root = scratch("pre-ping-pushes");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    door.spam_before_ping(Duration::from_millis(10));
    let timing = Timing {
        connect: Duration::from_millis(120),
        call: Duration::from_millis(500),
        retry: Duration::from_millis(20),
    };
    let (tx, events) = async_channel::unbounded::<ClientEvent>();
    let started = Instant::now();
    let runtime = ClientRuntime::spawn_with(endpoint, tx, timing);
    wait_state(&events, |state| matches!(state, ClientState::Timeout));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the whole connect/auth/ping handshake shares one absolute bound, even with pushes before the ping answer"
    );
    stop_runtime(runtime, &events);
}

/// A request deadline never reconnects, so the exclusive attachment is never
/// released and re-taken: even when the door is slow to process an EOF (the
/// race that used to end in a permanent `AttachRefused`), the one original
/// attachment simply keeps serving. Only a broken socket (a write timeout)
/// may drop the connection.
#[test]
fn request_timeout_keeps_the_one_exclusive_attachment() {
    let _home = home_lock();
    let root = scratch("timeout-keeps-attachment");
    let endpoint = root.join("endpoint");
    let door = FakeDoor::start(&endpoint);
    // The server would keep the exclusive attachment for a while after an EOF,
    // so any reconnect here would race into `gui-already-attached`.
    door.delay_detach(Duration::from_millis(30));
    door.delay_command("status", Duration::from_millis(250));
    let timing = Timing {
        connect: Duration::from_millis(300),
        call: Duration::from_millis(80),
        retry: Duration::from_millis(70),
    };
    let (runtime, sender, events) = attach_with_events(&door, timing);
    let attachments_before = door.attached_connection_count();
    let attach_requests_before = door.request_count("gui-attach");
    let error = sender
        .status()
        .recv_blocking()
        .expect_err("status times out");
    assert!(matches!(error, ClientError::Timeout), "got {error:?}");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        door.request_count("gui-attach"),
        attach_requests_before,
        "a request timeout never tears down and re-attaches the door"
    );
    assert_eq!(
        door.attached_connection_count(),
        attachments_before,
        "the one exclusive attachment is still held by the same connection"
    );
    assert!(
        sender.settings().recv_blocking().is_ok(),
        "the original attachment still answers requests"
    );
    stop_runtime(runtime, &events);
}
