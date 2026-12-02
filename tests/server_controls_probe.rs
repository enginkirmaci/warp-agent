//! The server's two controls: the empty state's "Start the server" button and
//! the per-harness start/stop row in Settings → Server.
//!
//! The regression this pins: a person who had a workspace folder and nothing
//! open was told to "start the server" with no control that did it, and the
//! page that lists every harness could enable one but never attach or stop it.
//!
//! Every assertion says what it can see. This platform builds no accessibility
//! tree (`title_probe` documents `debug_a11y_tree_json` returning `None`), so
//! the empty state is proven through the window's own predicate accessor, the
//! control's footprint in the drawn frame, and the click's effect on the store
//! — never through a screen-reader surface.

use gpui::{Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use warp_agent::harness::HarnessRegistry;
use warp_agent::oc::{NetCommand, UiEvent};
use warp_agent::store::Store;
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`. Tests in one binary share the process environment, so the
/// scenarios take turns behind `HOME_LOCK`.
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

/// `WARP_AGENT_PAGE=settings-server` for one scenario: the window reads it
/// once in `WarpWindow::new`, which is how the capture hooks raise a page.
struct ServerPageEnv {
    old: Option<OsString>,
}

impl ServerPageEnv {
    fn on() -> Self {
        let old = std::env::var_os("WARP_AGENT_PAGE");
        unsafe { std::env::set_var("WARP_AGENT_PAGE", "settings-server") };
        Self { old }
    }
}

impl Drop for ServerPageEnv {
    fn drop(&mut self) {
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var("WARP_AGENT_PAGE", value),
                None => std::env::remove_var("WARP_AGENT_PAGE"),
            }
        }
    }
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

/// Everything the commands on the store's dead lane say, drained once.
fn drain(net: &async_channel::Receiver<NetCommand>) -> Vec<NetCommand> {
    std::iter::from_fn(|| net.try_recv().ok()).collect()
}

/// A scratch-home folder workspace, on disk, added and selected.
fn install_workspace(home: &Path) -> String {
    let folder = home.join("workspace");
    std::fs::create_dir_all(&folder).expect("workspace folder");
    let folder = folder.to_string_lossy().into_owned();
    folder
}

/// `VisualTestContext::debug_bounds` takes a `&'static str`, and the settings
/// rows are named at run time. The leak is the probe's, not the app's: a few
/// registry labels per test process.
fn bounds_of(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
}

#[gpui::test]
fn server_empty_state_offers_a_start_control_for_the_selected_workspace(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("server-controls-empty");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    let (store, net) = cx.update(Store::for_probe_with_net);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);

    // The window's own predicate, not a copy of the frame's: with a workspace,
    // no open chat and no runtime the hint is the idle sentence, and the
    // control it draws targets the selected workspace.
    let (hint, target) = window
        .read_with(cx, |window, cx| window.empty_state_start_for_probe(cx))
        .expect("the empty state draws a hint with a workspace and no tiles");
    assert_eq!(
        hint, "Start the server to load your chats.",
        "the idle branch keeps its existing sentence"
    );
    assert_eq!(
        target.as_deref(),
        Some(folder.as_str()),
        "the start control targets the selected workspace — the folder the \
         sidebar's own folder row connects"
    );

    // The control is a laid-out node in the drawn frame, not merely a bool:
    // its selector resolves to bounds only when the element was painted.
    let bounds = bounds_of(cx, "empty-start-server")
        .expect("the Start the server control is drawn in the empty state");

    // A real click runs the real handler; what it asks the net lane for is the
    // observable trace, and the store's starting path is that request. The
    // setup's own commands (a selection asks for a chat list) are drained
    // first so the assertion below can only see the click's.
    let before = drain(&net).len();
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
    let commands = drain(&net);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            NetCommand::StartServer { ws_key, .. } if ws_key == &folder
        )),
        "the control started the selected workspace's server ({} command(s) \
         followed the click, {before} before it)",
        commands.len()
    );
    // No net thread answers a dead lane, so the frame keeps the same branch.
    assert_eq!(
        window.read_with(cx, |window, cx| window.empty_state_start_for_probe(cx)),
        Some((
            "Start the server to load your chats.".to_string(),
            Some(folder.clone())
        )),
        "an unanswered start keeps the idle branch, and its control"
    );
}

#[gpui::test]
fn server_empty_state_start_moves_the_store_into_its_starting_path(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("server-controls-start");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    let (store, net) = cx.update(Store::for_probe_with_net);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);

    // The click's own call, through the store: `connect_expanded_workspace`
    // starts the server when the workspace has no runtime (and refreshes the
    // shared harness's folder list when it does).
    store.update(cx, |store, cx| {
        store.connect_expanded_workspace(&folder, cx)
    });
    let commands = drain(&net);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            NetCommand::StartServer { ws_key, .. } if ws_key == &folder
        )),
        "connect_expanded_workspace put a StartServer for this workspace on the \
         lane ({} command(s))",
        commands.len()
    );

    // Nothing answers a dead lane, so the store stays in the idle branch: the
    // start was requested, not completed.
    assert!(
        store.read_with(cx, |store, _| store.has_idle_workspace()),
        "a requested start is not a running server"
    );
    draw(cx);
    assert!(
        window
            .read_with(cx, |window, cx| window.empty_state_start_for_probe(cx))
            .is_some_and(|(_, target)| target.as_deref() == Some(folder.as_str())),
        "the control is still offered while the start is unanswered"
    );

    // The reply the net thread would send is what moves the store on; from
    // there the running branch owns the pane and drops the idle control.
    store.update(cx, |store, cx| {
        store.on_net_event(
            UiEvent::ServerStarted {
                ws_key: folder.clone(),
                result: Ok(()),
            },
            cx,
        );
    });
    draw(cx);
    let after = window
        .read_with(cx, |window, cx| window.empty_state_start_for_probe(cx))
        .expect("the running branch still says something");
    assert_eq!(
        after.0, "Open a chat from the sidebar, or start a new one with the + next to a workspace.",
        "ServerStarted moved the pane to the running branch"
    );
    assert_eq!(
        after.1, None,
        "the running branch offers no start control: there is nothing left to start"
    );
    assert!(
        bounds_of(cx, "empty-start-server").is_none(),
        "the start control is gone from the drawn frame once the server is up"
    );
    let _: Entity<Store> = store;
}

#[gpui::test]
fn server_settings_arm_draws_a_row_for_every_registry_harness(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("server-controls-settings");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    // the capture hook that raises Settings → Server on the first frame
    let page = ServerPageEnv::on();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    drop(page);

    // The page is drawn: its detail pane laid out, and every registry harness's
    // rows are painted nodes reached through their own row ids.
    assert!(
        bounds_of(cx, "settings-detail").is_some(),
        "the settings detail pane drew the Server section"
    );
    let mut attached = Vec::new();
    for descriptor in HarnessRegistry::builtin().iter() {
        let label = descriptor.label;
        assert!(
            bounds_of(cx, &format!("settings-row-Enable {label}")).is_some(),
            "the registry's {label} harness draws its Enable row"
        );
        assert!(
            bounds_of(cx, &format!("settings-row-{label} executable")).is_some(),
            "the registry's {label} harness draws its executable row"
        );
        if warp_agent::harness::attached(&descriptor.id) {
            attached.push(descriptor.id.clone());
        }
    }
    assert!(
        !attached.is_empty(),
        "the registry names at least one attached harness, so the start/stop row \
         has a harness to hang off"
    );

    // The attached harness's own row draws, and with no adapter it reads the
    // arm's fallback state word rather than inventing one.
    for id in &attached {
        let label = warp_agent::harness::label(id);
        assert!(
            bounds_of(cx, &format!("settings-row-{label} server")).is_some(),
            "the attached harness's server row draws for {label}"
        );
        assert!(
            store.read_with(cx, |store, _| store.attached_status(id).is_none()),
            "a harness that never attached has no status, so the row reads stopped"
        );
        assert!(
            store.read_with(cx, |store, _| store.attached(id).is_none()),
            "the arm draws Start, not Stop, for a harness with no adapter"
        );
    }

    // The Stop arm itself is the existing `harness_disable_arm`: a harness with
    // a running turn is stopped only on the second click. A headless store has
    // no live adapter, so the row cannot reach that branch; the predicate the
    // arm reads is asserted here, and the window's own arm field is private to
    // the app.
    assert!(
        !store.read_with(cx, |store, _| store
            .harness_has_running_turn(attached[0].as_str())),
        "no turn runs on a headless store, so the row shows Start"
    );
    let _ = window;
}
