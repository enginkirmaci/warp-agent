//! The window's banner strip: a note the store cannot place in a tile (no chat
//! is open) must reach the window instead of being dropped, and must stay put
//! until a person dismisses it.
//!
//! The regression this pins: `Store::announce` only ever wrote into a tile's
//! transcript, so on a fresh window with nothing open — the exact state of a
//! launch with no restored chats — "Folder does not exist: …" and "That folder
//! is already a workspace." were delivered to nobody.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::TestAppContext;
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut gpui::VisualTestContext) {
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

/// A window with no chat open, which is the state that used to swallow the
/// note: `announce` had nowhere to write.
#[gpui::test]
fn a_note_with_no_chat_open_reaches_the_window_strip(cx: &mut TestAppContext) {
    let _home = HomeGuard::new("window-banner");
    init_theme(cx);

    let store = _home.attach(cx);
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        window
            .read_with(cx, |window, _| window.window_banner_for_probe())
            .is_none(),
        "a fresh window draws no strip"
    );

    // The store records the note; the window's next frame takes it over.
    store.update(cx, |store, cx| {
        store.announce("Folder does not exist: /nope", true, cx);
    });
    draw(cx);

    let banner = window
        .read_with(cx, |window, _| window.window_banner_for_probe())
        .expect("the note reached the window instead of being dropped");
    assert_eq!(
        banner.0, "Folder does not exist: /nope",
        "the text survives"
    );
    assert!(banner.1, "it keeps its error tone");

    // It stays across repaints: a message that blinks out was never read.
    draw(cx);
    draw(cx);
    assert!(
        window
            .read_with(cx, |window, _| window.window_banner_for_probe())
            .is_some(),
        "a repaint does not clear the strip"
    );

    // Dismissing it clears it, and the store has nothing left to hand over.
    window.update(cx, |window, cx| window.dismiss_window_banner_for_probe(cx));
    draw(cx);
    assert!(
        window
            .read_with(cx, |window, _| window.window_banner_for_probe())
            .is_none(),
        "Dismiss removes the strip"
    );
    assert!(
        store.update(cx, |store, _| store.take_banner()).is_none(),
        "the store handed the note over exactly once"
    );
}

/// A dismissed strip makes room for the next note: the window keeps collecting
/// what the store cannot place, one line at a time.
#[gpui::test]
fn a_second_note_reaches_the_strip_after_a_dismissal(cx: &mut TestAppContext) {
    let _home = HomeGuard::new("window-banner-replace");
    init_theme(cx);

    let store = _home.attach(cx);
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    store.update(cx, |store, cx| {
        store.announce("That folder is already a workspace.", false, cx);
    });
    draw(cx);
    let first = window
        .read_with(cx, |window, _| window.window_banner_for_probe())
        .expect("the first note arrived");
    assert!(!first.1, "a plain note keeps the neutral tone");

    window.update(cx, |window, cx| window.dismiss_window_banner_for_probe(cx));
    draw(cx);

    store.update(cx, |store, cx| {
        store.announce("MCP is disabled for all workspaces in Settings.", true, cx);
    });
    draw(cx);

    let second = window
        .read_with(cx, |window, _| window.window_banner_for_probe())
        .expect("the window takes a second note after a dismissal");
    assert_eq!(second.0, "MCP is disabled for all workspaces in Settings.");
    assert!(second.1, "the error tone follows the note, not the strip");
}
