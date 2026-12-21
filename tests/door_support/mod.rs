//! A real warp-agent door over a real store, for `door_probe`: the published
//! wire contract on a loopback port, the app's own [`Store`] behind it, and a
//! scratch `HOME` so nothing touches the developer's `~/.warp/agent`.
//!
//! The door owns a tokio runtime on its own thread, exactly as the app's net
//! thread does. The probe thread owns the store and plays the net thread: it
//! drains the store's `NetCommand`s and answers them with the two `UiEvent`s a
//! real backend produces (a created session, then the turn idling), so a
//! `run-prompt` reaches real bookkeeping and answers rather than parking.
//!
//! T24b handoff: this fixture (and `door_probe` over it) still drives the
//! legacy in-process door and `Store::for_probe_with_net`; it is the single
//! remaining legacy probe seam, retired with the embedded door in T24b.

#![allow(dead_code)]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_channel::Receiver;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use warp_agent::oc::{NetCommand, SessionInfo, UiEvent};
use warp_agent::store::Store;

/// One frame's read timeout: a frame that never arrives must fail the probe,
/// not hang it.
const READ_TICK: Duration = Duration::from_millis(20);

/// A probe's total patience for one exchange.
pub const PATIENCE: Duration = Duration::from_secs(15);

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home: `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`. Tests in one binary share the process environment, so the
/// scenarios take turns behind the lock.
struct HomeGuard {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("warp-agent-probe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");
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

/// A live door, the store behind it, and the fake backend lane between them.
pub struct DoorEnv {
    pub port: u16,
    pub token: String,
    /// The door's own broadcast sender: a push is one `send` here, the way
    /// the app's `ipc_push_status` reaches subscribers.
    events: broadcast::Sender<String>,
    /// The door's `UiEvent`s, not yet handed to the store.
    ui_events: Receiver<UiEvent>,
    /// Sessions whose turn the fake backend has left running, so the probe
    /// can decide when each one idles.
    held: Mutex<Vec<String>>,
    /// What the store asked its net thread for. Filled by [`DoorEnv::store`]:
    /// `Store::for_probe_with_net` creates the lane with the store, so the
    /// receiver cannot exist before it.
    net: Mutex<Option<Receiver<NetCommand>>>,
    /// The next session id the fake backend hands out. Monotonic across
    /// pumps: a counter local to one pump batch would reuse an id and the
    /// second run would adopt the first run's chat.
    next_session: Mutex<u64>,
    /// The workspace folder the runs name; it exists on disk, so the door
    /// does not refuse the prompt for a missing folder.
    pub workspace: String,
    _home: HomeGuard,
}

impl DoorEnv {
    /// Takes the scratch-HOME turn for this scenario; held for the lifetime.
    pub fn lock_home() -> MutexGuard<'static, ()> {
        HOME_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Binds the door on a loopback port.
    pub fn start(name: &str) -> Self {
        let home = HomeGuard::new(name);
        let workspace = home.home.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace folder");
        let door_dir = home.home.join("door");
        std::fs::create_dir_all(&door_dir).expect("door dir");

        let (event_tx, ui_events) = async_channel::unbounded::<UiEvent>();
        let (events, _) = broadcast::channel::<String>(64);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let door_events = events.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("door runtime");
            let door = runtime.block_on(async move {
                warp_agent::ipc::spawn_for_probe(door_dir, event_tx, door_events).await
            });
            match door {
                Ok((door, _events)) => {
                    let _ = ready_tx.send(Ok((door.port, door.token)));
                    // the door lives as long as its runtime: park this thread
                    loop {
                        std::thread::park();
                    }
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("{err:#}")));
                }
            }
        });
        let (port, token) = ready_rx
            .recv()
            .expect("the door reports its endpoint")
            .expect("the door binds a loopback port");
        Self {
            port,
            token,
            events,
            ui_events,
            held: Mutex::new(Vec::new()),
            next_session: Mutex::new(1),
            net: Mutex::new(None),
            workspace: workspace.to_string_lossy().into_owned(),
            _home: home,
        }
    }

    /// Builds the probe's store over the same call the app makes, with a live
    /// workspace already installed at `workspace`.
    pub fn store(&self, cx: &mut gpui::TestAppContext) -> gpui::Entity<Store> {
        let (store, net) = cx.update(Store::for_probe_with_net);
        *self.net.lock().expect("the store's lane") = Some(net);
        let folder = self.workspace.clone();
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            // the door's run-prompt pipeline needs a running server for the
            // draft's send; the probe's lane is that server
            store.probe_mark_server_running(&folder);
        });
        store
    }

    /// One broadcast push, exactly as the store's `ipc_push_status` sends one.
    pub fn push(&self, frame: Value) {
        // Err means no connection is subscribed: the probe always subscribes
        // before it pushes
        let _ = self.events.send(frame.to_string());
    }

    /// Drains every door event the store has not seen yet onto the store, and
    /// answers one net command the way the app's net thread would: a session
    /// create gets its `SessionCreated`, a message send gets its idle.
    ///
    /// This is the piece that makes a `run-prompt` finish: the door's answer
    /// waits on the turn idling, and only a backend can idle a turn.
    pub fn pump(&self, cx: &mut gpui::TestAppContext, store: &gpui::Entity<Store>) {
        while let Ok(event) = self.ui_events.try_recv() {
            store.update(cx, |store, cx| store.on_net_event(event, cx));
        }
        // take the batch before touching the store: a store update may send
        // a fresh command, and that must wait for the next pump, not deadlock
        // on the lane's lock
        let batch: Vec<NetCommand> = {
            let lane = self.net.lock().expect("the store's lane");
            match lane.as_ref() {
                Some(net) => std::iter::from_fn(|| net.try_recv().ok()).collect(),
                None => Vec::new(),
            }
        };
        for command in batch {
            match command {
                NetCommand::Request {
                    ws_key,
                    request: warp_agent::oc::ApiRequest::CreateSession { .. },
                    ..
                } => {
                    // a session per draft, so two runs do not adopt one chat
                    let create = {
                        let mut next = self.next_session.lock().expect("session ids");
                        let create = *next;
                        *next += 1;
                        create
                    };
                    let info = SessionInfo {
                        id: format!("probe-session-{create}"),
                        title: "probe".into(),
                        updated_ms: create as i64,
                        created_ms: create as i64,
                        parent_id: None,
                        running: false,
                        origin: None,
                    };
                    store.update(cx, |store, cx| {
                        store.on_net_event(
                            UiEvent::SessionCreated {
                                ws_key,
                                result: Ok(info),
                            },
                            cx,
                        );
                    });
                }
                NetCommand::SendMessage { session_id, .. } => {
                    // hold the turn open: the probe asserts on the runs the
                    // door minted while they are still live, then idles them
                    // with `DoorEnv::idle`
                    self.held.lock().expect("held turns").push(session_id);
                }
                _ => {}
            }
        }
    }

    /// The sessions whose turn is open, oldest first.
    pub fn held_sessions(&self) -> Vec<String> {
        self.held.lock().expect("held turns").clone()
    }

    /// Waits until the store holds `count` live door runs, without idling
    /// anything: the probe checks the run map while the turns are still open.
    pub fn wait_for_runs(
        &self,
        cx: &mut gpui::TestAppContext,
        store: &gpui::Entity<Store>,
        count: usize,
        within: Duration,
    ) -> Vec<u64> {
        self.pump_until(cx, store, within, |store| {
            store.probe_ipc_runs().len() >= count
        });
        store.read_with(cx, |store, _| store.probe_ipc_runs())
    }

    /// Idles one held turn, the event a backend sends when its answer ends.
    pub fn idle(
        &self,
        cx: &mut gpui::TestAppContext,
        store: &gpui::Entity<Store>,
        session_id: &str,
    ) {
        let ws_key = store.read_with(cx, |store, _| {
            store
                .probe_workspace_for_session(session_id)
                .unwrap_or_default()
        });
        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::Event {
                    ws_key,
                    event: json!({
                        "type": "session.idle",
                        "properties": { "sessionID": session_id },
                    }),
                },
                cx,
            );
        });
    }

    /// Pumps until `done` holds, or gives up after `within`.
    pub fn pump_until(
        &self,
        cx: &mut gpui::TestAppContext,
        store: &gpui::Entity<Store>,
        within: Duration,
        mut done: impl FnMut(&Store) -> bool,
    ) -> bool {
        let deadline = Instant::now() + within;
        loop {
            self.pump(cx, store);
            if store.read_with(cx, |store, _| done(store)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// An authenticated connection: the token line, then its welcome. The
    /// handshake is answered by the door alone (no store round-trip), so it
    /// is read blocking with a short bound.
    pub fn connect(&self) -> Wire {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("the door's port");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout, so a lost frame fails instead of hanging");
        let mut wire = Wire {
            stream: BufReader::new(stream),
        };
        wire.say(&json!({"auth": self.token}));
        let mut line = String::new();
        wire.stream
            .read_line(&mut line)
            .expect("the door answers the auth line");
        let welcome: Value = serde_json::from_str(line.trim()).expect("NDJSON");
        assert_eq!(welcome["ok"], true, "the door accepted the token");
        wire.stream
            .get_ref()
            .set_read_timeout(Some(READ_TICK))
            .expect("the per-read tick is back in place");
        wire
    }
}

/// One client connection, spoken to as bytes on purpose: a probe that needs a
/// push between the halves of a frame must control where the frame splits.
pub struct Wire {
    stream: BufReader<TcpStream>,
}

impl Wire {
    pub fn say(&mut self, frame: &Value) {
        let raw = format!("{frame}\n");
        self.write(&raw);
    }

    /// Writes raw bytes: half a frame, its tail, or a whole frame.
    pub fn write(&mut self, raw: &str) {
        self.stream
            .get_mut()
            .write_all(raw.as_bytes())
            .expect("the connection is still up");
        self.stream
            .get_mut()
            .flush()
            .expect("the frame reaches the door");
    }

    /// The next frame, or None when one does not arrive within `within`. The
    /// probe pumps the store between reads, because a store answer is what
    /// the door is waiting on.
    pub fn read(
        &mut self,
        env: &DoorEnv,
        cx: &mut gpui::TestAppContext,
        store: &gpui::Entity<Store>,
        within: Duration,
    ) -> Option<Value> {
        let deadline = Instant::now() + within;
        loop {
            let mut line = String::new();
            match self.stream.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    return Some(
                        serde_json::from_str(line.trim()).expect("the door speaks NDJSON"),
                    );
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    env.pump(cx, store);
                }
                Err(err) => panic!("the connection broke: {err}"),
            }
        }
    }

    /// A frame the probe requires: the failure names what was expected.
    pub fn expect_frame(
        &mut self,
        env: &DoorEnv,
        cx: &mut gpui::TestAppContext,
        store: &gpui::Entity<Store>,
        within: Duration,
        what: &str,
    ) -> Value {
        self.read(env, cx, store, within)
            .unwrap_or_else(|| panic!("no frame within {within:?}: {what}"))
    }
}
