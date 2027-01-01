//! Settings → Permissions persists every control it draws.
//!
//! The two auto-allow switches are shared with the composer's shield, so the
//! live settings own them and `commit_settings` deliberately re-reads them
//! before saving. The page used to flip only its own snapshot, so that re-read
//! put the old value back: a person could switch auto-allow off, see the switch
//! move, and find it on again after reopening the page — and the file never
//! changed. This probe clicks the drawn switches and reads the settings file,
//! because "it looked pressed" is exactly what the defect managed.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use warp_agent::store::Store;
use warp_agent::ui::window::WarpWindow;

/// `WARP_AGENT_PAGE=settings-permissions` for one scenario: the window reads it
/// once in `WarpWindow::new`, which is how the capture hooks raise a page.
struct PermissionsPageEnv {
    old: Option<OsString>,
}

impl PermissionsPageEnv {
    fn on() -> Self {
        let old = std::env::var_os("WARP_AGENT_PAGE");
        unsafe { std::env::set_var("WARP_AGENT_PAGE", "settings-permissions") };
        Self { old }
    }
}

impl Drop for PermissionsPageEnv {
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

fn saved(home: &HomeGuard) -> serde_json::Value {
    let path = home.settings_path();
    let text = std::fs::read_to_string(&path).expect("settings.json was written");
    serde_json::from_str(&text).expect("settings.json parses")
}

/// The runtime save is async: wait until the fake CLI runtime has persisted the
/// key the click asked to save.
fn wait_saved(
    home: &HomeGuard,
    cx: &mut VisualTestContext,
    store: &gpui::Entity<Store>,
    key: &str,
    expected: serde_json::Value,
) {
    let key = key.to_string();
    home.wait_until(cx, store, "the settings save lands on disk", move |_| {
        std::fs::read_to_string(home.settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|value| value[&key] == expected)
    });
}

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

/// `VisualTestContext::debug_bounds` takes a `&'static str`, and the settings
/// rows are named at run time. The leak is the probe's, not the app's.
fn bounds_of(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    let bounds =
        bounds_of(cx, selector).unwrap_or_else(|| panic!("{selector} draws a clickable control"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    draw(cx);
}

#[gpui::test]
fn the_two_auto_allow_switches_land_on_disk(cx: &mut TestAppContext) {
    let home = HomeGuard::new("settings-permissions-switches");
    init_theme(cx);
    let page = PermissionsPageEnv::on();
    let store = home.attach(cx);
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    drop(page);

    assert!(
        bounds_of(cx, "settings-detail").is_some(),
        "the settings detail pane drew the Permissions section"
    );
    // The page opened with defaults: auto-allow is on and waits a random beat.
    assert!(
        store.read_with(cx, |store, _| store
            .settings
            .auto_allow_always
            .unwrap_or(true)),
        "auto-allow defaults on, matching the switch the page draws"
    );

    // Clicking the drawn switch off must reach the owner and the file, not
    // just the page's snapshot.
    click(cx, "switch-Auto-allow tool permissions");
    wait_saved(
        &home,
        cx,
        &store,
        "auto_allow_always",
        serde_json::json!(false),
    );
    assert!(
        !store.read_with(cx, |store, _| store
            .settings
            .auto_allow_always
            .unwrap_or(true)),
        "the click writes the live auto-allow switch"
    );
    assert_eq!(
        saved(&home)["auto_allow_always"],
        serde_json::json!(false),
        "the off click lands in settings.json"
    );
    assert!(
        bounds_of(cx, "settings-row-Allow immediately").is_some(),
        "the instant row stays visible and dimmed while auto-allow is off"
    );
    assert!(
        bounds_of(cx, "settings-row-Working hours").is_some(),
        "the mastered time windows stay visible while auto-allow is off"
    );

    // Back on, then "Allow immediately" on: the second switch owns its own key.
    click(cx, "switch-Auto-allow tool permissions");
    wait_saved(
        &home,
        cx,
        &store,
        "auto_allow_always",
        serde_json::json!(true),
    );
    assert!(
        store.read_with(cx, |store, _| store
            .settings
            .auto_allow_always
            .unwrap_or(true)),
        "the on click writes the live auto-allow switch"
    );
    assert_eq!(
        saved(&home)["auto_allow_always"],
        serde_json::json!(true),
        "the on click lands in settings.json"
    );
    click(cx, "switch-Allow immediately");
    wait_saved(
        &home,
        cx,
        &store,
        "auto_allow_instant",
        serde_json::json!(true),
    );
    assert!(
        store.read_with(cx, |store, _| store.settings.auto_allow_instant),
        "the instant click writes the live switch"
    );
    assert_eq!(
        saved(&home)["auto_allow_instant"],
        serde_json::json!(true),
        "the instant click lands in settings.json"
    );

    let _ = window;
}

#[gpui::test]
fn a_permission_number_field_lands_on_disk(cx: &mut TestAppContext) {
    let home = HomeGuard::new("settings-permissions-field");
    init_theme(cx);
    let page = PermissionsPageEnv::on();
    let store = home.attach(cx);
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    drop(page);

    // The working-hours minimum is the shortest wait; the page draws it as a
    // plain field and commits it a beat after the last keystroke.
    assert_eq!(
        store.read_with(cx, |store, _| store.settings.auto_allow_default_min_seconds),
        1,
        "the default working-hours minimum"
    );
    // The composer, the CLI or a second window changes something else while the
    // page is open; the page must not write its older copy of it back.
    store.update(cx, |store, _| store.settings.reduce_motion = true);
    // The field is reached through its own input: the page's fields are leaves
    // whose state outlives a frame, and the probe types into that state.
    let (field, _) = window
        .read_with(cx, |window, cx| window.settings_field_for_probe("min", cx))
        .expect("the working-hours minimum field is built");
    cx.update(|window, cx| window.focus(&field, cx));
    draw(cx);
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("7");
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window
            .settings_field_for_probe("min", cx)
            .map(|(_, value)| value)),
        Some("7".to_string()),
        "the typed value reaches the field"
    );
    // The page has no Save: leaving it flushes the pending debounced commit,
    // which is the path a person's keystroke takes to the file.
    click(cx, "rail-chats");
    wait_saved(
        &home,
        cx,
        &store,
        "auto_allow_default_min_seconds",
        serde_json::json!(7),
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.settings.auto_allow_default_min_seconds),
        7,
        "the typed value reaches the live settings"
    );
    assert_eq!(
        saved(&home)["auto_allow_default_min_seconds"],
        serde_json::json!(7),
        "the typed value lands in settings.json"
    );
    assert!(
        store.read_with(cx, |store, _| store.settings.reduce_motion),
        "a value changed elsewhere survives the page's save"
    );
    assert_eq!(saved(&home)["reduce_motion"], serde_json::json!(true));
}
