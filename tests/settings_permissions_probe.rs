//! Settings → Permissions persists every control it draws.
//!
//! The two auto-allow switches are shared with the composer's shield, so the
//! live settings own them and `commit_settings` deliberately re-reads them
//! before saving. The page used to flip only its own snapshot, so that re-read
//! put the old value back: a person could switch auto-allow off, see the switch
//! move, and find it on again after reopening the page — and the file never
//! changed. This probe clicks the drawn switches and reads the settings file,
//! because "it looked pressed" is exactly what the defect managed.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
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

    fn settings_file(&self) -> PathBuf {
        self.home.join(".warp").join("agent").join("settings.json")
    }

    fn saved(&self) -> serde_json::Value {
        let text =
            std::fs::read_to_string(self.settings_file()).expect("settings.json was written");
        serde_json::from_str(&text).expect("settings.json parses")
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
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("settings-permissions-switches");
    init_theme(cx);
    let page = PermissionsPageEnv::on();
    let store = cx.update(Store::for_probe);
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
    assert!(
        !store.read_with(cx, |store, _| store
            .settings
            .auto_allow_always
            .unwrap_or(true)),
        "the click writes the live auto-allow switch"
    );
    assert_eq!(
        home.saved()["auto_allow_always"],
        serde_json::json!(false),
        "the off click lands in settings.json"
    );
    assert!(
        bounds_of(cx, "settings-row-Allow immediately").is_none(),
        "the instant row is hidden while auto-allow is off"
    );

    // Back on, then "Allow immediately" on: the second switch owns its own key.
    click(cx, "switch-Auto-allow tool permissions");
    assert!(
        store.read_with(cx, |store, _| store
            .settings
            .auto_allow_always
            .unwrap_or(true)),
        "the on click writes the live auto-allow switch"
    );
    assert_eq!(
        home.saved()["auto_allow_always"],
        serde_json::json!(true),
        "the on click lands in settings.json"
    );
    click(cx, "switch-Allow immediately");
    assert!(
        store.read_with(cx, |store, _| store.settings.auto_allow_instant),
        "the instant click writes the live switch"
    );
    assert_eq!(
        home.saved()["auto_allow_instant"],
        serde_json::json!(true),
        "the instant click lands in settings.json"
    );

    let _ = window;
}

#[gpui::test]
fn a_permission_number_field_lands_on_disk(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("settings-permissions-field");
    init_theme(cx);
    let page = PermissionsPageEnv::on();
    let store = cx.update(Store::for_probe);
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
    assert_eq!(
        store.read_with(cx, |store, _| store.settings.auto_allow_default_min_seconds),
        7,
        "the typed value reaches the live settings"
    );
    assert_eq!(
        home.saved()["auto_allow_default_min_seconds"],
        serde_json::json!(7),
        "the typed value lands in settings.json"
    );
}
