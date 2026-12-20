//! The GUI's own Flow runtime: warp-flow's door client runs on a background
//! thread/runtime of its own (not the agent net thread) and reports its events
//! on its own lane, which the app pumps into the store separately from the
//! agent `UiEvent` lane.
//!
//! The door is `tests/flow_support`: std threads speaking the published
//! contract, so the probe proves the seam without warp-flow running.

mod flow_support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use warp_agent::flow::{FlowCommand, FlowEvent, Timing};
use warp_agent::flow_runtime::FlowRuntime;
use warp_agent::oc::{self, NetCommand};

use flow_support::{FakeDoor, board_run, question, repos_with_run};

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

/// A scratch home for the net thread's own door and Flow's default endpoint.
struct HomeGuard {
    home: PathBuf,
    old_home: Option<std::ffi::OsString>,
    old_profile: Option<std::ffi::OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home = scratch_dir(name);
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
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn spawning_the_agent_net_thread_does_not_start_a_flow_client() {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("net-only");
    // Publish a fake warp-flow door exactly where the Flow client would look
    // under this scratch home.
    let door = FakeDoor::start(&home.home.join(".warp").join("flow"));
    let (net_handle, net, _ui_tx, _ui_events) = oc::spawn_net_thread();

    // Once the net thread has published its own door, a Flow client started by
    // the same thread would already have connected and asked `runs` once.
    let agent_door = home.home.join(".warp").join("agent").join("ipc.port");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !agent_door.is_file() {
        assert!(
            Instant::now() < deadline,
            "the net thread publishes its door"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        door.runs_calls(),
        0,
        "the agent net thread must not connect warp-flow's door"
    );

    let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
    net.send(NetCommand::Shutdown { ack: ack_tx });
    ack_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("the net thread acknowledges shutdown");
    let _ = net_handle.join();
    door.close();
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
