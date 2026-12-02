//! The window's banner strip: a note the store cannot place in a tile (no chat
//! is open) must reach the window instead of being dropped, and must stay put
//! until a person dismisses it.
//!
//! The regression this pins: `Store::announce` only ever wrote into a tile's
//! transcript, so on a fresh window with nothing open — the exact state of a
//! launch with no restored chats — "Folder does not exist: …" and "That folder
//! is already a workspace." were delivered to nobody.

use gpui::TestAppContext;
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
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("window-banner");
    init_theme(cx);

    let store = cx.update(Store::for_probe);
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
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("window-banner-replace");
    init_theme(cx);

    let store = cx.update(Store::for_probe);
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
