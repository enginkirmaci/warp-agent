//! The real window's OS title: the titlebar activity rule reaches
//! `VisualTestContext::window_title()` exactly as it reaches the platform.
//!
//! The title is `warpui_kit_core::activity::activity_title`: the lone
//! running chat's own name — or the running count when several run — and the
//! app name joined by the kit's em-dash separator while a chat runs, and the
//! bare app name otherwise. The titlebar chip carries the same activity line
//! as its accessible name, so the accessibility tree is checked next to the
//! OS title when this test platform builds one.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Entity, TestAppContext, VisualTestContext};
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

/// Opens the real `WarpWindow` over a workspace holding one seeded chat tile.
/// `running` decides whether that chat is in the store's running set, which is
/// the only input to both the OS title and the titlebar chip.
fn seed_and_open<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    running: bool,
) -> (Entity<WarpWindow>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let store = home.attach(cx);
    let folder = workspace.to_string_lossy().to_string();
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    store.update(cx, |store, cx| {
        store.seed_probe_tile(&folder, "probe-chat", "Probe chat", Vec::new(), running, cx);
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    (window, cx)
}

#[gpui::test]
fn a_running_chat_sets_the_counted_title(cx: &mut TestAppContext) {
    let _home = HomeGuard::new("title-running");
    let (window, cx) = seed_and_open(cx, &_home, true);

    assert_eq!(
        cx.window_title().as_deref(),
        Some("Probe chat — Warp Agent"),
        "one running chat names itself before the app name, the way \
         Store::activity names a lone job"
    );

    // The chip draws only while something runs; its label names the same job
    // the OS title does. The debug tree retains the last frame's a11y update,
    // which this headless platform may never build (accessibility activates
    // from the platform adapter, and the test adapter is a no-op).
    let a11y = cx.update(|window, _| window.debug_a11y_tree_json());
    match a11y.as_deref() {
        Some(json) => assert!(
            json.contains("Probe chat"),
            "the running chip's accessible name is in the a11y tree: {json}"
        ),
        None => eprintln!(
            "warp-agent title_probe: Window::debug_a11y_tree_json() is None on this headless \
             test platform, so the chip's accessible name is not observable here; the OS title \
             assertion above is the proof of the running state"
        ),
    }

    // several running chats fall back to the counted form, exactly the shape
    // the design doc's example shows
    window.update(cx, |window, cx| {
        let folder = &_home.home.join("workspace").to_string_lossy().to_string();
        window.store.update(cx, |store, cx| {
            store.seed_probe_tile(
                folder,
                "probe-chat-two",
                "Second chat",
                Vec::new(),
                true,
                cx,
            );
        });
    });
    draw(cx);
    assert_eq!(
        cx.window_title().as_deref(),
        Some("2 running — Warp Agent"),
        "two running chats put the count before the app name in the OS title"
    );
}

#[gpui::test]
fn a_chat_that_is_not_running_keeps_the_plain_title(cx: &mut TestAppContext) {
    let _home = HomeGuard::new("title-idle");
    let (_window, cx) = seed_and_open(cx, &_home, false);

    assert_eq!(
        cx.window_title().as_deref(),
        Some("Warp Agent"),
        "an open chat that is not running leaves the OS title plain"
    );
}
