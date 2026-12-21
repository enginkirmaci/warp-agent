//! The GUI's own Flow runtime: warp-flow's door client runs on a background
//! thread/runtime of its own (not the agent runtime client) and reports its
//! events on its own lane, which the app pumps into the store separately from
//! the agent runtime events.
//!
//! The door is `tests/flow_support`: std threads speaking the published
//! contract, so the probe proves the seam without warp-flow running.

mod client_support;
mod flow_support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use warp_agent::flow::{FlowCommand, FlowEvent, Timing};
use warp_agent::flow_runtime::FlowRuntime;

use flow_support::{FakeDoor, board_run, question, repos_with_run};

/// A scratch home for the agent endpoint next to the Flow one. Holds the
/// per-binary HOME lock so the env mutation cannot race another probe.
struct AgentHome {
    home: PathBuf,
    old_home: Option<std::ffi::OsString>,
    old_profile: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl AgentHome {
    fn new(tag: &str) -> Self {
        let lock = HOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let home = std::env::temp_dir().join(format!(
            "warp-agent-flow-runtime-home-{tag}-{}",
            std::process::id()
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
            _lock: lock,
        }
    }
}

impl Drop for AgentHome {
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

/// A disposable folder under the system temp dir.
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "warp-agent-flow-runtime-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch folder");
    dir
}

/// Fast clocks: a probe waits in tens of milliseconds, not in seconds.
fn timing() -> Timing {
    Timing {
        poll: Duration::from_millis(80),
        retry: Duration::from_millis(80),
        call: Duration::from_secs(2),
    }
}

/// A poll slow enough that only the command lane can refresh the board after
/// attach's one immediate ask.
fn command_only_timing() -> Timing {
    Timing {
        poll: Duration::from_secs(30),
        retry: Duration::from_millis(80),
        call: Duration::from_secs(2),
    }
}

/// Seed one repository with one run that waits on an `approve` question.
struct Seed {
    repo: PathBuf,
    issue: PathBuf,
    question: PathBuf,
}

fn seed(door: &FakeDoor, home: &Path, title: &str) -> Seed {
    let repo = home.join("repo");
    let issue = repo.join(".scratch").join("001-demo");
    let question_path = issue.join("questions").join("01.md");
    std::fs::create_dir_all(question_path.parent().expect("question dir"))
        .expect("seed the question folder");
    std::fs::write(
        &question_path,
        "---\nkind: approve\noptions: yes, no\nstate: open\n---\n\n# Question 01\n\nGo on?\n",
    )
    .expect("seed the question file");
    let questions = json!([question(
        &question_path,
        "approve",
        "Question 01",
        "# Question 01\n\nGo on?",
        "analyze",
        &["yes", "no"],
    )]);
    door.set_board(repos_with_run(
        &repo,
        board_run(&repo, "001-demo", &issue, title, questions),
    ));
    Seed {
        repo,
        issue,
        question: question_path,
    }
}

/// Wait for one Flow event on the app's own Flow event lane.
fn wait_for_flow(
    events: &async_channel::Receiver<FlowEvent>,
    mut wanted: impl FnMut(&FlowEvent) -> bool,
) -> FlowEvent {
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
                    "the Flow runtime never delivered the expected event"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(async_channel::TryRecvError::Closed) => {
                panic!("the Flow event lane closed before the expected event arrived")
            }
        }
    }
}

fn board_with_title(title: &str) -> impl FnMut(&FlowEvent) -> bool + '_ {
    move |event| {
        matches!(
            event,
            FlowEvent::Board(board)
                if board.runs().next().is_some_and(|run| run.title == title)
        )
    }
}

#[test]
fn flow_events_reach_their_own_lane_without_the_agent_net_thread() {
    // The Flow runtime's event lane is its own: `spawn` takes a FlowEvent
    // sender, never the agent `UiEvent` channel.
    let _: fn(async_channel::Sender<FlowEvent>) -> FlowRuntime = FlowRuntime::spawn;

    let dir = scratch_dir("runtime");
    let home = scratch_dir("runtime-home");
    let door = FakeDoor::start(&dir);
    let seed = seed(&door, &home, "Independent of the net thread");
    let (flow_tx, flow_rx) = async_channel::unbounded::<FlowEvent>();

    // No agent net thread exists in this probe: the Flow runtime is the only
    // producer on the Flow event lane.
    // Attach asks `runs` once immediately; after that the 30 s poll cannot
    // produce the refreshed board below, so only a working command lane can.
    let mut runtime = FlowRuntime::spawn_with(dir.clone(), flow_tx, command_only_timing());
    let sender = runtime.sender();
    wait_for_flow(&flow_rx, board_with_title("Independent of the net thread"));

    // The store's sender clone reaches the driver on the runtime's own thread.
    let calls_before_refresh = door.runs_calls();
    let questions = json!([question(
        &seed.question,
        "approve",
        "Question 01",
        "# Question 01\n\nGo on?",
        "analyze",
        &["yes", "no"],
    )]);
    door.set_board(repos_with_run(
        &seed.repo,
        board_run(
            &seed.repo,
            "001-demo",
            &seed.issue,
            "Refreshed through the runtime",
            questions,
        ),
    ));
    sender.send(FlowCommand::Refresh);
    wait_for_flow(&flow_rx, board_with_title("Refreshed through the runtime"));
    assert!(
        door.runs_calls() > calls_before_refresh,
        "Refresh on the FlowSender lane is what asked the door again"
    );

    // Stopping the runtime ends the client even while the store's sender
    // clone still exists, and closes the event lane the runtime owned.
    runtime.stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !flow_rx.is_closed() {
        assert!(
            Instant::now() < deadline,
            "stopping the Flow runtime closes its event lane"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    drop(sender);
    drop(runtime);
    door.close();
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn spawning_the_agent_client_runtime_does_not_start_a_flow_client() {
    // The Flow and agent runtimes are independent: starting the GUI's agent
    // protocol-4 client against the agent door never reads or connects the
    // warp-flow door.
    let home = AgentHome::new("agent-independent");
    let agent_dir = home.home.join(".warp").join("agent");
    let mut agent_door = client_support::FakeDoor::start(&agent_dir);
    // The real Flow client reads ~/.warp/flow, so the fake Flow door must live
    // there: runs_calls staying zero then proves nothing started a Flow poll.
    let flow_dir = home.home.join(".warp").join("flow");
    let flow_door = FakeDoor::start(&flow_dir);
    let _seed = seed(&flow_door, &home.home, "Untouched");

    let (events_tx, events_rx) = async_channel::unbounded();
    let mut runtime = warp_agent::client::ClientRuntime::spawn_with(
        agent_dir,
        events_tx,
        warp_agent::client::Timing {
            connect: Duration::from_millis(500),
            call: Duration::from_secs(2),
            retry: Duration::from_millis(20),
        },
    );
    // wait for the agent attach, then give Flow's poll a chance to run if it
    // were wrongly driven by the agent runtime
    let deadline = Instant::now() + Duration::from_secs(5);
    'attach: loop {
        while let Ok(event) = events_rx.try_recv() {
            if matches!(
                event,
                warp_agent::client::ClientEvent::State(warp_agent::client::ClientState::Attached)
            ) {
                break 'attach;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the agent client runtime attaches to its door"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        flow_door.runs_calls(),
        0,
        "the agent runtime never starts the Flow client"
    );
    runtime.stop();
    agent_door.stop();
    flow_door.close();
    let _ = std::fs::remove_dir_all(&flow_dir);
}

#[test]
fn dropping_the_flow_runtime_stops_its_client() {
    let dir = scratch_dir("drop");
    let home = scratch_dir("drop-home");
    let door = FakeDoor::start(&dir);
    let _seed = seed(&door, &home, "Before the drop");
    let (flow_tx, flow_rx) = async_channel::unbounded::<FlowEvent>();

    let runtime = FlowRuntime::spawn_with(dir.clone(), flow_tx, timing());
    wait_for_flow(&flow_rx, board_with_title("Before the drop"));
    drop(runtime);

    let deadline = Instant::now() + Duration::from_secs(3);
    while !flow_rx.is_closed() {
        assert!(
            Instant::now() < deadline,
            "dropping the Flow runtime closes its event lane"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    door.close();
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(dir);
}
