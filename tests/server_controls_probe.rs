//! The server's controls: the per-harness start/stop row in Settings → Server,
//! and the absence of a start button in the empty state.
//!
//! The empty state used to say "Start the server to load your chats" and draw a
//! button under it. It no longer does, because the window starts a server by
//! itself: opening a chat starts its workspace's server (`new_chat`'s own
//! `start_workspace`), opening a folder starts it to fill the list
//! (`connect_expanded_workspace`), and the restore banner starts it for the
//! chats it reopens. Telling a person to start one — and offering a button for a
//! step the next click already performs — was the app asking for work it does
//! itself.
//!
//! Every assertion says what it can see. This platform builds no accessibility
//! tree (`title_probe` documents `debug_a11y_tree_json` returning `None`), so
//! the empty state is proven through the window's own predicate accessor and
//! the drawn frame's selectors, and runtime work through the protocol-4 door
//! the store talks to — never through a screen-reader surface.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::Path;
use warp_agent::harness::HarnessRegistry;
use warp_agent::ui::window::WarpWindow;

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

/// A scratch-home folder workspace, on disk, added and selected.
fn install_workspace(home: &Path) -> String {
    let folder = home.join("workspace");
    std::fs::create_dir_all(&folder).expect("workspace folder");
    folder.to_string_lossy().into_owned()
}

/// `VisualTestContext::debug_bounds` takes a `&'static str`, and the settings
/// rows are named at run time. The leak is the probe's, not the app's: a few
/// registry labels per test process.
fn bounds_of(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
}

#[gpui::test]
fn server_empty_state_asks_for_a_click_it_already_offers(cx: &mut TestAppContext) {
    let home = HomeGuard::new("server-controls-empty");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);

    // A workspace, no open chat, no runtime: the empty state names the click
    // that starts the server, and draws no control of its own.
    assert_eq!(
        window.read_with(cx, |window, cx| window.empty_state_hint_for_probe(cx)),
        Some(
            "Open a chat from the sidebar, or start a new one with the + next to a workspace."
                .to_string()
        ),
        "the empty state points at the + instead of asking for a start step"
    );
    assert!(
        bounds_of(cx, "empty-start-server").is_none(),
        "no start button is drawn in the empty state"
    );

    // The + is that click, and it opens a draft in the selected workspace;
    // sending it reaches the runtime's `run-prompt` path, which starts the
    // harness on the runtime side (the GUI never owns a server start).
    store.update(cx, |store, cx| store.new_chat_for_workspace(&folder, cx));
    let key = store
        .read_with(cx, |store, _| store.focused_tile_key())
        .expect("the + opens a focused draft");
    assert!(
        store.read_with(cx, |store, _| store
            .tile_by_key(&key)
            .is_some_and(|tile| tile.session_id.is_none())),
        "the + opens an unsent draft"
    );
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).expect("draft").input = "hello runtime".into();
        store.send_from_tile(&key, cx);
    });
    home.wait_until(cx, &store, "the draft's send reaches the runtime", |_| {
        home.door.request_count("run-prompt") == 1
    });
    let requests = home.door.requests();
    let run_prompt = requests
        .iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt on the protocol-4 wire");
    assert_eq!(run_prompt["workspace"], folder);
}

#[gpui::test]
fn server_empty_state_running_branch_says_the_same_thing(cx: &mut TestAppContext) {
    let home = HomeGuard::new("server-controls-start");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);

    // The folder row's own call: it refreshes the runtime's snapshots for the
    // workspace the empty state names. The GUI starts no embedded server.
    let before_status = home.door.request_count("status");
    store.update(cx, |store, cx| {
        store.connect_expanded_workspace(&folder, cx)
    });
    home.wait_until(
        cx,
        &store,
        "expanding a workspace refreshes the runtime snapshots",
        |store| store.probe_runtime_settled() && home.door.request_count("status") > before_status,
    );
    assert!(
        home.door.request_count("status") > before_status,
        "connect_expanded_workspace re-reads status through the runtime"
    );

    // A refreshed snapshot moves the store on. The sentence does not change
    // with it: one branch, so a person reading the pane cannot be told two
    // different things about a state they cannot see.
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window.empty_state_hint_for_probe(cx)),
        Some(
            "Open a chat from the sidebar, or start a new one with the + next to a workspace."
                .to_string()
        ),
        "a running server keeps the same sentence: there is no start step to drop"
    );
    assert!(
        bounds_of(cx, "empty-start-server").is_none(),
        "and still draws no start control"
    );
    let _ = store;
}

#[gpui::test]
fn server_settings_arm_draws_a_row_for_every_registry_harness(cx: &mut TestAppContext) {
    let home = HomeGuard::new("server-controls-settings");
    init_theme(cx);
    let folder = install_workspace(&home.home);
    // the capture hook that raises Settings → Server on the first frame
    let page = ServerPageEnv::on();
    let store = home.attach(cx);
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
            store.read_with(cx, |store, _| store.harness_server(id).state == "stopped"),
            "a harness the runtime has not started reads stopped"
        );
        assert!(
            store.read_with(cx, |store, _| !store.harness_server(id).live),
            "the arm draws Start, not Stop, for a harness the runtime has not started"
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
