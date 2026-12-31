//! Chat defaults draws one catalog refresh beside the Harness selector.
//!
//! Model, Variant and Agent are all read from the selected harness's catalog,
//! so the page used to repeat a refresh button on each picker (and the Agent
//! button refreshed the workspace harness rather than the selected one). This
//! probe pins the single control and the two requests it sends: a re-read of
//! the model catalog and of the agent presets for the selected harness.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::time::Duration;
use warp_agent::harness::HarnessId;
use warp_agent::ui::window::WarpWindow;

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
    let home = HomeGuard::new("settings-catalog-refresh");
    init_theme(cx);
    let page = ChatDefaultsPageEnv::on();
    let store = home.attach(cx);
    let opencode = HarnessId::new("opencode");
    store.update(cx, |store, _| {
        store.settings.default_harness = opencode.clone();
    });
    // Hold the answer open so the in-flight spinner is observable.
    home.door
        .delay_command("models", Duration::from_millis(250));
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
    assert!(
        store.read_with(cx, |store, _| store.models_refreshing.as_ref()
            == Some(&opencode)),
        "the one control spins while the catalog is in flight"
    );
    home.wait_until(
        cx,
        &store,
        "the selected harness catalog and agent presets refresh through the runtime",
        |store| {
            store.models_refreshing.is_none() && store.agents.iter().any(|agent| agent == "build")
        },
    );
    let requests = home.door.requests();
    assert!(
        requests.iter().any(|frame| {
            frame["cmd"] == "models" && frame["harness"] == "opencode" && frame["refresh"] == true
        }),
        "the refresh asks the selected harness for its models through the runtime: {requests:?}"
    );
    assert!(
        requests.iter().any(|frame| {
            frame["cmd"] == "harness"
                && frame["method"] == "agents"
                && frame["params"]["harness"] == "opencode"
        }),
        "the refresh also re-reads the selected harness's agent presets: {requests:?}"
    );
    let _ = window;
}
