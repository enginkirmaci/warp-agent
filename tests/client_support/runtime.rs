//! Shared runtime probe harness: a scratch HOME, a fake protocol-4 CLI door
//! and a real `Store::new_runtime` attached through a real `ClientRuntime`.
//!
//! Each test binary gets one scratch root under the system temp directory;
//! every scenario gets its own folder under it and takes the process-wide
//! environment turn behind one lock, because `HOME` is process-global. The
//! fake door already defaults to an empty workspace list so a probe's own
//! presentations are not mixed with the client-adapter fixtures.

#![allow(dead_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_channel::Receiver;
use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};
use serde_json::json;
use warp_agent::client::{ClientEvent, ClientRuntime, ClientState, Timing};
use warp_agent::flow::FlowSender;
use warp_agent::store::Store;

use super::FakeDoor;

static HOME_LOCK: Mutex<()> = Mutex::new(());
static SCRATCH_ROOT: OnceLock<PathBuf> = OnceLock::new();

fn lock_home() -> MutexGuard<'static, ()> {
    HOME_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn scratch_root() -> &'static PathBuf {
    SCRATCH_ROOT.get_or_init(|| {
        let stem = std::env::current_exe()
            .ok()
            .and_then(|path| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "probe".to_string());
        let root =
            std::env::temp_dir().join(format!("warp-agent-runtime-{stem}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("runtime probe scratch root");
        root
    })
}

struct HomeEnv {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
}

impl HomeEnv {
    fn enter(name: &str) -> Self {
        let home = scratch_root().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("runtime probe scratch home");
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

impl Drop for HomeEnv {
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

/// The GPUI test contexts a probe may hold while it pumps runtime events.
pub trait ProbeContext: AppContext {
    fn run_until_parked(&self);
}

impl ProbeContext for TestAppContext {
    fn run_until_parked(&self) {
        TestAppContext::run_until_parked(self);
    }
}

impl ProbeContext for VisualTestContext {
    fn run_until_parked(&self) {
        VisualTestContext::run_until_parked(self);
    }
}

fn probe_timing() -> Timing {
    Timing {
        connect: Duration::from_millis(800),
        call: Duration::from_secs(3),
        retry: Duration::from_millis(20),
    }
}

fn wait_attached(events: &Receiver<ClientEvent>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        while let Ok(event) = events.try_recv() {
            match event {
                ClientEvent::State(ClientState::Attached) => return,
                ClientEvent::State(state @ ClientState::AttachRefused { .. })
                | ClientEvent::State(state @ ClientState::OldOwner { .. })
                | ClientEvent::State(state @ ClientState::Shutdown) => {
                    panic!("runtime probe client did not attach: {state}");
                }
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "runtime probe client attaches to the fake CLI door"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One scenario's scratch HOME, fake protocol-4 CLI door and runtime stores.
///
/// Holds the per-binary environment lock for its whole lifetime: keep it alive
/// as long as the store under test.
pub struct RuntimeProbe {
    pub door: FakeDoor,
    /// Extra fake doors for a probe that mounts several live stores in one
    /// scenario: each is its own CLI runtime, so the exclusive GUI attachment
    /// never makes the stores fight over the primary door.
    extra_doors: Mutex<Vec<FakeDoor>>,
    next_extra: AtomicU64,
    events: Mutex<Option<Receiver<ClientEvent>>>,
    /// This scenario's scratch `HOME`; the app's data lives under
    /// `home/.warp/agent`.
    pub home: PathBuf,
    _home: HomeEnv,
    _lock: MutexGuard<'static, ()>,
}

impl RuntimeProbe {
    /// Takes the environment turn, builds the scratch HOME and starts the fake
    /// CLI door at `~/.warp/agent`, before any store exists. Door settings,
    /// snapshots and `ui.json` may be configured between this and [`Self::attach`].
    pub fn begin(name: &str) -> Self {
        let lock = lock_home();
        let env = HomeEnv::enter(name);
        let agent = env.home.join(".warp").join("agent");
        std::fs::create_dir_all(&agent).expect("scratch agent dir");
        let door = FakeDoor::start(&agent);
        // The UI probes start from an empty workspace list; keep the same
        // baseline so each probe seeds only what it asserts on.
        door.set_workspaces(json!([]));
        // The fake CLI runtime owns settings.json, as the real host does.
        door.persist_settings(true);
        Self {
            door,
            extra_doors: Mutex::new(Vec::new()),
            next_extra: AtomicU64::new(1),
            events: Mutex::new(None),
            home: env.home.clone(),
            _home: env,
            _lock: lock,
        }
    }

    /// Compatibility constructor for the migrated UI probes: takes the
    /// per-binary environment turn, builds the scratch HOME and starts the
    /// fake protocol-4 CLI door. Call [`Self::attach`] after the probe's theme
    /// initialization to build the runtime `Store`.
    pub fn new(name: &str) -> Self {
        Self::begin(name)
    }

    /// The common path: begin and immediately attach a runtime store.
    pub fn start(cx: &mut TestAppContext, name: &str) -> (Self, Entity<Store>) {
        let probe = Self::begin(name);
        let store = probe.attach(cx);
        (probe, store)
    }

    pub fn agent_dir(&self) -> PathBuf {
        self.home.join(".warp").join("agent")
    }

    pub fn ui_path(&self) -> PathBuf {
        self.agent_dir().join("ui.json")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.agent_dir().join("settings.json")
    }

    /// Spawn a fresh `ClientRuntime`, attach it to this probe's fake door, and
    /// build the production `Store::new_runtime` over it, pumping the initial
    /// fast snapshot bundle and the independent models/agents catalogue to
    /// completion. Waiting for both makes an attach deterministic: a probe that
    /// reads a reopened tile's model/variant picker never races the catalogue.
    /// Use again after dropping an earlier store to model a GUI reopen under
    /// the same HOME.
    pub fn attach(&self, cx: &mut TestAppContext) -> Entity<Store> {
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        let store = self.attach_with_flow(cx, FlowSender(flow_tx));
        self.wait_until(cx, &store, "the runtime catalogue settles", |store| {
            store.probe_runtime_catalogs_settled()
        });
        store
    }

    /// [`Self::attach`] without waiting for the models/agents catalogue. For
    /// probes that assert the snapshot split itself (a slow or failing
    /// catalogue must not gate the fast state) and for probes that only read
    /// layout/predicates that do not depend on the catalogues.
    pub fn attach_fast(&self, cx: &mut TestAppContext) -> Entity<Store> {
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        self.attach_with_flow(cx, FlowSender(flow_tx))
    }

    /// [`Self::attach`] with the probe's Flow sender (the Flow sheet probe
    /// drives its own Flow client through the returned receiver).
    pub fn attach_with_flow(&self, cx: &mut TestAppContext, flow: FlowSender) -> Entity<Store> {
        // Production initializes the kit/theme before `Store::new_runtime`;
        // probes that only exercise store predicates did not need it before
        // the runtime snapshot started applying settings presentation.
        cx.update(|cx| {
            if cx
                .try_global::<gpui_kit::component::theme::Theme>()
                .is_none()
            {
                gpui_kit::init(cx);
                let fonts = warp_agent::theme::active_tokens();
                warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
            }
        });
        // One live store attaches to the primary door. A scenario mounting a
        // second live store (older UI probes opened sibling stores for layout
        // passes) gets its own fake CLI runtime under the same scratch HOME.
        let endpoint = if self.door.attached_connection_count() == 0 {
            self.agent_dir()
        } else {
            let index = self.next_extra.fetch_add(1, Ordering::SeqCst);
            let dir = self.home.join(".warp").join(format!("agent-extra-{index}"));
            let extra = FakeDoor::start(&dir);
            extra.set_workspaces(json!([]));
            extra.persist_settings(true);
            self.extra_doors
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(extra);
            dir
        };
        let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
        let runtime = ClientRuntime::spawn_with(endpoint, events_tx, probe_timing());
        let sender = runtime.sender();
        wait_attached(&events_rx);
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = Some(events_rx);
        let store = cx.update(|cx| Store::new_runtime(cx, sender, runtime, flow));
        // Probes use a fake door, never the real headless host: a simulated
        // disconnect must not ask the kit companion resolver for the real
        // `warp-agent-cli` beside the installed GUI.
        store.update(cx, |store, _| {
            store.set_runtime_ensure(std::sync::Arc::new(|| Ok(())));
        });
        self.wait_until(cx, &store, "the runtime snapshot bundle settles", |store| {
            store.probe_runtime_settled()
        });
        store
    }

    /// Apply every `ClientEvent` the store has not seen plus its runtime
    /// outcomes, on the UI thread, and let GPUI settle.
    pub fn pump<C: ProbeContext>(&self, cx: &mut C, store: &Entity<Store>) {
        cx.run_until_parked();
        let events: Vec<ClientEvent> = {
            let guard = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
                .unwrap_or_default()
        };
        store.update(cx, |store, cx| {
            for event in events {
                store.on_runtime_event(event, cx);
            }
            store.drain_runtime(cx);
        });
        cx.run_until_parked();
    }

    /// Pump until `done` holds, or return false after `within`.
    pub fn pump_until<C: ProbeContext>(
        &self,
        cx: &mut C,
        store: &Entity<Store>,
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
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Pump until `done` holds; fail with `label` on timeout.
    pub fn wait_until<C: ProbeContext>(
        &self,
        cx: &mut C,
        store: &Entity<Store>,
        label: &str,
        done: impl FnMut(&Store) -> bool,
    ) {
        assert!(
            self.pump_until(cx, store, Duration::from_secs(10), done),
            "runtime probe did not reach: {label}"
        );
    }

    /// Push a protocol-4 frame to the attached GUI and pump it through the
    /// store in one step.
    pub fn push<C: ProbeContext>(
        &self,
        cx: &mut C,
        store: &Entity<Store>,
        frame: serde_json::Value,
    ) {
        self.door.push_attached(frame);
        self.pump(cx, store);
    }
}

/// The shared scratch-HOME/fake-door guard used by migrated UI probes.
pub type HomeGuard = RuntimeProbe;
