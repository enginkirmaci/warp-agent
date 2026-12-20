//! Chat defaults draws one catalog refresh beside the Harness selector.
//!
//! Model, Variant and Agent are all read from the selected harness's catalog,
//! so the page used to repeat a refresh button on each picker (and the Agent
//! button refreshed the workspace harness rather than the selected one). This
//! probe pins the single control and the two requests it sends: a re-read of
//! the model catalog and of the agent presets for the selected harness.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::harness::HarnessId;
use warp_agent::oc::{ApiRequest, NetCommand};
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

/// `WARP_AGENT_PAGE=settings-chat` for one scenario: the window reads it once
/// in `WarpWindow::new`, which is how the capture hooks raise a page.
struct ChatDefaultsPageEnv {
    old: Option<OsString>,
}

impl ChatDefaultsPageEnv {
    fn on() -> Self {
        let old = std::env::var_os("WARP_AGENT_PAGE");
        unsafe { std::env::set_var("WARP_AGENT_PAGE", "settings-chat") };
        Self { old }
    }
}

impl Drop for ChatDefaultsPageEnv {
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

/// `VisualTestContext::debug_bounds` takes a `&'static str`, and selectors are
/// named at run time. The leak is the probe's, not the app's.
fn bounds_of(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
}

#[gpui::test]
fn chat_defaults_has_one_refresh_and_it_rereads_models_and_agents(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("settings-catalog-refresh");
    init_theme(cx);
    let page = ChatDefaultsPageEnv::on();
    let (store, net) = cx.update(Store::for_probe_with_net);
    let dsh = HarnessId::new("dsh");
    store.update(cx, |store, _| {
        store.settings.default_harness = dsh.clone();
        // the harness catalog is live, so a refresh asks it directly instead
        // of starting a server whose start would send the same two requests
        store.probe_mark_server_running("dsh");
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    drop(page);

    assert!(
        bounds_of(cx, "settings-detail").is_some(),
        "the settings detail pane drew the Chat defaults section"
    );
    assert!(
        bounds_of(cx, "settings-refresh-catalog").is_some(),
        "one refresh control lives beside the Harness selector"
    );
    // The three pickers still draw their triggers, but no longer their own
    // refresh buttons: one control owns the catalog.
    for trigger in ["model-dd-toggle", "variant-dd-toggle", "agent-dd-toggle"] {
        assert!(
            bounds_of(cx, trigger).is_some(),
            "the {trigger} picker still draws"
        );
    }
    for old in [
        "picker-refresh-default",
        "picker-refresh-variant",
        "picker-refresh-agent",
    ] {
        assert!(
            bounds_of(cx, old).is_none(),
            "the picker's own refresh button ({old}) is gone"
        );
    }

    // Clicking it re-reads the selected harness's model catalog and agent
    // presets; the old Agent button asked the workspace harness instead.
    let bounds = bounds_of(cx, "settings-refresh-catalog").expect("the refresh control is drawn");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    let commands: Vec<NetCommand> = std::iter::from_fn(|| net.try_recv().ok()).collect();
    assert!(
        commands.iter().any(|command| matches!(
            command,
            NetCommand::Request {
                ws_key,
                request: ApiRequest::ListModels,
            } if ws_key == "dsh"
        )),
        "the refresh asks the selected harness for its models: {} command(s)",
        commands.len()
    );
    assert!(
        commands.iter().any(|command| matches!(
            command,
            NetCommand::Request {
                ws_key,
                request: ApiRequest::ListAgents,
            } if ws_key == "dsh"
        )),
        "the refresh also re-reads the selected harness's agent presets: {} command(s)",
        commands.len()
    );
    assert!(
        store.read_with(cx, |store, _| store.models_refreshing.as_ref()
            == Some(&dsh)),
        "the one control spins while the catalog is in flight"
    );
    let _ = window;
}
