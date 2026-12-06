//! The door itself, on a real store: two live connections, a broadcast push
//! landing between the bytes of one request, and two `run-prompt`s that both
//! use request id 1.
//!
//! This is the coverage the door had none of. It pins the two failures that
//! the store's own tests cannot see:
//!
//! - the reader is a task of its own, so a push mid-request cannot eat the
//!   half-read frame (tokio's `read_line` is not cancel safe) — the
//!   interleaved request is answered, not lost;
//! - the door mints its own run ids, so a second client's id 1 does not
//!   overwrite the first client's run in the store's app-wide map, and a
//!   cancel still names the right run.
//!
//! Both clients are driven through raw sockets on the published contract
//! (auth line, `{"id","cmd",…}` → `{"id","ok",…}` plus pushes), so a wire
//! mistake on either side shows up here.

mod door_support;

use std::time::{Duration, Instant};

use door_support::{DoorEnv, PATIENCE, Wire};
use gpui::TestAppContext;
use serde_json::{Value, json};
use warp_agent::ipc::FIRST_RUN_ID;
use warp_agent::store::Store;

/// Sends one `run-prompt` without waiting for its answer. The door answers
/// only once the turn idles, which the probe controls, so the prompt's
/// bookkeeping is inspectable while it is live.
fn send_prompt(env: &DoorEnv, client: &mut Wire, id: u64) {
    client.say(&json!({
        "id": id,
        "cmd": "run-prompt",
        "prompt": "probe",
        "workspace": env.workspace,
        "background": true,
    }));
}

/// Reads the answer to one run-prompt, idling the turn of the run it is
/// waiting on.
///
/// The session is found **through the run**, not by position: two prompts sent
/// side by side reach the backend in whatever order the net thread schedules
/// them, so "the session at index 1" is not reliably the second client's — the
/// first draft of this probe idled the wrong turn now and then and hung until
/// its deadline.
fn read_answer(
    env: &DoorEnv,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    client: &mut Wire,
    id: u64,
    run: u64,
) -> Value {
    let deadline = Instant::now() + PATIENCE;
    let mut idled = false;
    loop {
        env.pump(cx, store);
        if !idled
            && let Some(session) = store.read_with(cx, |store, _| store.probe_session_for_run(run))
        {
            env.idle(cx, store, &session);
            idled = true;
        }
        if let Some(frame) = client.read(env, cx, store, Duration::from_millis(50)) {
            assert_eq!(frame["id"], id, "the answer names the client's request");
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "the run-prompt answers within {PATIENCE:?}"
        );
    }
}

/// Reads frames until one answers request `want`, returning it and whatever
/// else arrived first. A cancel and the run it cancelled both answer, and the
/// order is the door's to choose.
fn read_until_id(
    env: &DoorEnv,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    client: &mut Wire,
    want: u64,
) -> (Value, Vec<Value>) {
    let deadline = Instant::now() + PATIENCE;
    let mut others = Vec::new();
    loop {
        if let Some(frame) = client.read(env, cx, store, Duration::from_millis(50)) {
            if frame.get("id").and_then(Value::as_u64) == Some(want) {
                return (frame, others);
            }
            others.push(frame);
            continue;
        }
        assert!(
            Instant::now() < deadline,
            "request {want} answers within {PATIENCE:?}"
        );
    }
}

/// The run id a `run-prompt` answer carries.
fn run_id(answer: &Value) -> u64 {
    answer
        .get("run")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("the answer carries the door's run id: {answer}"))
}

#[gpui_kit::gpui::test]
fn two_clients_get_their_own_runs(cx: &mut TestAppContext) {
    let _turn = DoorEnv::lock_home();
    let env = DoorEnv::start("two-clients");
    let store = env.store(cx);
    let mut first = env.connect();
    let mut second = env.connect();

    // both clients start at request id 1, as every fresh connection does, and
    // both name the same request id for their prompt. Both prompts go out
    // before either answer is read: the fake backend holds each turn open, so
    // both runs are live at once — which is exactly what the old app-wide map
    // could not do.
    send_prompt(&env, &mut first, 1);
    send_prompt(&env, &mut second, 1);
    let live = env.wait_for_runs(cx, &store, 2, PATIENCE);
    assert_eq!(
        live.len(),
        2,
        "the store tracks both runs side by side, not one per id 1: {live:?}"
    );
    for run in &live {
        assert!(
            *run >= FIRST_RUN_ID,
            "the door mints run ids above the client namespace, got {run}"
        );
    }

    let before = store.read_with(cx, |store, _| store.probe_ipc_runs());
    // a cancel in the client's own namespace reaches its own run while that
    // run is still live. The client only ever knew request id 1.
    first.say(&json!({"id": 2, "cmd": "cancel", "run": 1}));
    let (cancelled, others) = read_until_id(&env, cx, &store, &mut first, 2);
    assert_eq!(
        cancelled["ok"], true,
        "the cancel itself answers: {cancelled}"
    );
    assert_eq!(
        cancelled["cancelled"], true,
        "the cancel resolved to this client's run: {cancelled}"
    );
    // its run's reply sender dropped with the entry: the waiting request
    // answers "cancelled", exactly as a Station run reads it
    let first_answer = others
        .iter()
        .find(|frame| frame.get("id") == Some(&json!(1)))
        .unwrap_or_else(|| panic!("the cancelled run answers too: {others:?}"));
    assert_eq!(first_answer["ok"], false);
    assert_eq!(first_answer["error"], "cancelled");

    // a cancel naming an id this connection never used does not reach a live
    // run: the second client's own run is untouched
    second.say(&json!({"id": 2, "cmd": "cancel", "run": 2}));
    let (stranger, _) = read_until_id(&env, cx, &store, &mut second, 2);
    assert_eq!(
        stranger["cancelled"], false,
        "an id this connection never used does not name a run: {stranger}"
    );

    // The cancelled run has already left the map, so the one still live is the
    // second client's — found by what is left, not by an index in `before`.
    let surviving = store.read_with(cx, |store, _| store.probe_ipc_runs());
    let second_run = *surviving
        .iter()
        .find(|run| before.contains(run))
        .expect("the second client's run is still live after the first was cancelled");
    let second_answer = read_answer(&env, cx, &store, &mut second, 1, second_run);
    let second_id = run_id(&second_answer);
    assert_eq!(second_answer["ok"], true, "the untouched run answers");
    assert!(
        second_id >= FIRST_RUN_ID,
        "the surviving answer carries the door's run id: {second_answer}"
    );

    // the cancelled run is not in the map and the survivor's answer is the
    // one that arrived: the two clients never shared a single run
    let first_id = before
        .iter()
        .copied()
        .find(|run| *run != second_id)
        .expect("the first client's run was live before its cancel");
    assert_ne!(first_id, second_id);
    let live = store.read_with(cx, |store, _| store.probe_ipc_runs());
    assert!(
        !live.contains(&first_id),
        "the cancelled run ({first_id}) is not still live: {live:?}"
    );
}

/// A `run-log` push is rewritten to the id this connection asked with. Warp
/// Station's run loop drops every log line whose `run` is not its own request
/// id, so the door must not leak its minted id onto the wire for a client that
/// only ever knew that request id.
#[gpui_kit::gpui::test]
fn run_log_lines_come_back_in_the_clients_own_id(cx: &mut TestAppContext) {
    let _turn = DoorEnv::lock_home();
    let env = DoorEnv::start("run-log");
    let store = env.store(cx);
    let mut client = env.connect();
    send_prompt(&env, &mut client, 1);
    let live = env.wait_for_runs(cx, &store, 1, PATIENCE);
    let minted = live[0];
    assert!(minted >= FIRST_RUN_ID);

    // the store's own log line for the run, as it broadcasts it. The
    // connection has no subscription, so the frame goes out unchanged in
    // shape but with this connection's own id in `run`.
    env.push(json!({"event": "run-log", "run": minted, "line": "prompt queued"}));
    let frame = client.expect_frame(&env, cx, &store, PATIENCE, "the run-log line");
    assert_eq!(frame["event"], "run-log");
    assert_eq!(
        frame["run"], 1,
        "the log line names the request id this client used: {frame}"
    );
    assert_eq!(frame["line"], "prompt queued");
}

/// The AG1 regression: a push that lands between the bytes of a request must
/// not cost that request its head. With the old `select!` over `read_line`,
/// the push branch was polled first (`biased`), the partially read frame was
/// dropped, the tail parsed as a bad frame, and this `run-prompt` never
/// answered.
#[gpui_kit::gpui::test]
fn a_push_between_the_bytes_of_a_request_does_not_lose_it(cx: &mut TestAppContext) {
    let _turn = DoorEnv::lock_home();
    let env = DoorEnv::start("push-mid-request");
    let store = env.store(cx);
    let mut client = env.connect();
    // a subscription so the push has somewhere to go on this connection; the
    // unfiltered shape is what a Station run opens before its prompt
    client.say(&json!({"id": 1, "cmd": "subscribe", "subscription": "probe"}));
    let ack = client.expect_frame(&env, cx, &store, PATIENCE, "the subscribe ack");
    assert_eq!(ack["subscription"], "probe");

    // one request, written in two halves, with a push between them
    let frame = json!({
        "id": 2,
        "cmd": "run-prompt",
        "prompt": "probe",
        "workspace": env.workspace,
        "background": true,
    })
    .to_string();
    let (head, tail) = frame.split_at(frame.len() / 2);
    client.write(head);
    // the door's read is now parked mid-frame; a push is what used to poach it
    std::thread::sleep(Duration::from_millis(50));
    env.push(json!({"event": "status", "data": {"workspaces": []}}));
    std::thread::sleep(Duration::from_millis(50));
    client.write(tail);
    client.write("\n");

    // frames may arrive in either order: the push and the answer share the
    // connection, and that is the point — neither may swallow the other
    let mut answered = None;
    let mut pushed = 0;
    let mut idled = false;
    let deadline = Instant::now() + PATIENCE;
    while answered.is_none() && Instant::now() < deadline {
        env.pump(cx, &store);
        if !idled && let Some(session) = env.held_sessions().first().cloned() {
            env.idle(cx, &store, &session);
            idled = true;
        }
        let Some(frame) = client.read(&env, cx, &store, Duration::from_millis(100)) else {
            continue;
        };
        if frame.get("id") == Some(&json!(2)) {
            answered = Some(frame);
        } else {
            assert_eq!(frame["event"], "status", "only the push is interleaved");
            pushed += 1;
        }
    }
    let answered = answered.expect("the interleaved request is answered, not lost");
    assert_eq!(
        answered["ok"], true,
        "the interleaved request is not read as a bad frame: {answered}"
    );
    assert!(
        run_id(&answered) >= FIRST_RUN_ID,
        "the answer carries the minted run id: {answered}"
    );
    assert!(
        pushed >= 1,
        "the push was delivered instead of being dropped with the frame"
    );
}

/// The C regression: a server that dies after the run's session exists must
/// still answer the run.
///
/// The sweep used to name only runs with `session_id.is_none()`, the parked
/// drafts. Once the session existed the run's reply was parked on the turn's
/// idle, and a dead server can never idle a turn — so the `oneshot` sender sat
/// in the store for the process lifetime and the client, which reads
/// `run-prompt` without a timeout, waited forever. `ServerCrashed` now fails
/// every run the key owns.
#[gpui_kit::gpui::test]
fn a_crashed_server_answers_a_run_that_already_has_its_session(cx: &mut TestAppContext) {
    let _turn = DoorEnv::lock_home();
    let env = DoorEnv::start("crash-session");
    let store = env.store(cx);
    let mut client = env.connect();
    send_prompt(&env, &mut client, 1);
    // the fake backend hands the run its session and holds the turn open, so
    // the run is in exactly the state the old predicate skipped
    let live = env.wait_for_runs(cx, &store, 1, PATIENCE);
    let run = live[0];
    let deadline = Instant::now() + PATIENCE;
    let session = loop {
        env.pump(cx, &store);
        if let Some(session) = store.read_with(cx, |store, _| store.probe_session_for_run(run)) {
            break session;
        }
        assert!(
            Instant::now() < deadline,
            "the run binds its session within {PATIENCE:?}"
        );
    };
    assert!(
        store.read_with(cx, |store, _| store.probe_ipc_runs().contains(&run)),
        "the run is still live while its turn is open"
    );

    // the workspace's server dies under it
    store.update(cx, |store, cx| {
        store.on_net_event(
            warp_agent::oc::UiEvent::ServerCrashed {
                ws_key: env.workspace.clone(),
            },
            cx,
        );
    });

    let answer = client.expect_frame(&env, cx, &store, PATIENCE, "the crashed run answers");
    assert_eq!(answer["id"], 1, "the answer names the client's request");
    assert_eq!(
        answer["ok"], false,
        "a run with no server is an error, not a forever wait: {answer}"
    );
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|error| error.contains("crashed")),
        "the error says why the run ended: {answer}"
    );
    assert!(
        !store.read_with(cx, |store, _| store.probe_ipc_runs().contains(&run)),
        "the failed run leaves the map instead of parking its sender: session {session}"
    );
}
