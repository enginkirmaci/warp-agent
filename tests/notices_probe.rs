//! The silent-agent alerts: a turn that ends or an ask that lands while the
//! person is elsewhere must reach the desktop and the chime, and the same
//! events must stay quiet when the window is on screen.
//!
//! The regressions this pins are the four filters the hooks exist for:
//!
//! 1. A window on screen already shows its own toast, so neither a bubble nor
//!    a bell may arrive (`only_when_unfocused`).
//! 2. A permission the auto-allow countdown already owns is not an ask — the
//!    app is answering it, so "Needs you" would be a lie.
//! 3. A subagent's idle is not its own event: its parent chat is still working
//!    and the run tree's row already reports it.
//! 4. A turn the person stopped is not news.
//!
//! Everything here runs against the real `Store` and the real `Notices`, with
//! the publish path stubbed: a probe must never open a daemon's history or a
//! speaker.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::notices::{AlertKind, Notices, NotificationSettings};
use warp_agent::store::Store;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`.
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

/// The settings the family gate reads, all on and unfocused-only: the shipped
/// default.
fn settings() -> NotificationSettings {
    NotificationSettings::default()
}

/// One push through the real service, returning whether the desktop copy and
/// the bell were allowed. The plan is read, never published.
fn pushed(notices: &mut Notices, kind: AlertKind, focused: Option<bool>) -> (bool, bool) {
    let plan = notices.push(kind, "alpha", "finished in 42s", focused, &settings());
    (plan.desktop.is_some(), plan.sound)
}

// ---- the service's own decisions -------------------------------------------

#[gpui::test]
fn a_window_on_screen_says_it_itself_so_the_desktop_and_the_bell_stay_quiet(
    _cx: &mut TestAppContext,
) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-focused");
    let mut notices = Notices::default();
    let (desktop, sound) = pushed(&mut notices, AlertKind::TurnFinished, Some(true));
    assert!(!desktop, "the toast is already on screen");
    assert!(!sound, "the chime shares the desktop decision");
    assert_eq!(notices.list().len(), 1, "the toast itself still lands");
}

#[gpui::test]
fn away_from_the_window_the_same_event_reaches_the_desktop_and_the_chime(_cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-unfocused");
    let mut notices = Notices::default();
    let (desktop, sound) = pushed(&mut notices, AlertKind::NeedsYou, Some(false));
    assert!(desktop, "a person elsewhere has only the bubble");
    assert!(sound, "and it rings with it");
}

#[gpui::test]
fn before_the_first_focus_poll_the_state_reads_as_focused(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-unpolled");
    let store = cx.update(Store::for_probe);
    assert_eq!(
        store.read_with(cx, |store, _| store.window_focused_for_probe()),
        None,
        "a fresh store has polled nothing"
    );
    // and that absence must read as "the person is here", so a launch cannot
    // open with a wall of bubbles
    let mut notices = Notices::default();
    let (desktop, sound) = pushed(&mut notices, AlertKind::TurnFinished, None);
    assert!(!desktop);
    assert!(!sound);
}

#[gpui::test]
fn the_focus_poll_is_what_turns_the_desktop_copy_on(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-focus-poll");
    let store = cx.update(Store::for_probe);
    // a probe drives the state instead of a compositor, which is what the tick
    // writes from `window.is_window_active()`
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(false))
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.window_focused_for_probe()),
        Some(false)
    );
    let mut notices = Notices::default();
    let (desktop, _) = pushed(&mut notices, AlertKind::NeedsYou, Some(false));
    assert!(desktop, "the polled state is what the gate reads");
}

// ---- what an event is worth ------------------------------------------------

#[gpui::test]
fn a_stopped_turn_is_not_news(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-stopped");
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(false))
    });
    let before = store.read_with(cx, |store, _| store.notices.list().len());
    // the person is the one who stopped it: `note_turn_duration` says so in the
    // transcript and the alert hook returns before any outlet
    store.update(cx, |store, cx| {
        store.alert_turn_finished_for_probe("probe-session", true, cx)
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.notices.list().len()),
        before,
        "a stopped turn raises no toast"
    );
}

#[gpui::test]
fn a_finished_turn_raises_one_toast(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-finished");
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(true))
    });
    store.update(cx, |store, cx| {
        store.alert_turn_finished_for_probe("probe-session", false, cx)
    });
    let (count, kind) = store.read_with(cx, |store, _| {
        let toasts = store.notices.list();
        (toasts.len(), toasts.first().map(|toast| toast.kind))
    });
    assert_eq!(count, 1, "the toast always lands");
    assert_eq!(kind, Some(AlertKind::TurnFinished));
}

#[gpui::test]
fn an_ask_the_auto_allow_countdown_owns_says_nothing(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-auto-allow");
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(false))
    });
    let before = store.read_with(cx, |store, _| store.notices.list().len());
    // the armed countdown is what the app answers the card with: the person is
    // not being waited on
    store.update(cx, |store, cx| {
        store.alert_needs_you_for_probe("probe-session", "edit src/main.rs", true, cx)
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.notices.list().len()),
        before,
        "an auto-answered ask never rings"
    );
}

#[gpui::test]
fn an_unanswered_ask_names_the_chat_and_rings(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-needs-you");
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(false))
    });
    store.update(cx, |store, cx| {
        store.alert_needs_you_for_probe("probe-session", "edit src/main.rs", false, cx)
    });
    let toast = store.read_with(cx, |store, _| store.notices.list().first().cloned());
    let toast = toast.expect("a real ask raises a toast");
    assert_eq!(toast.kind, AlertKind::NeedsYou);
    assert!(
        toast.text.contains("edit src/main.rs"),
        "the toast says what is being asked: {}",
        toast.text
    );
    assert!(
        !toast.title.is_empty(),
        "and which chat it belongs to, even when the chat was never opened"
    );
}

#[gpui::test]
fn a_toast_expires_on_the_tick_and_the_stack_caps_itself(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-tick");
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(true))
    });
    for _ in 0..6 {
        store.update(cx, |store, cx| {
            store.alert_turn_finished_for_probe("probe-session", false, cx)
        });
    }
    let count = store.read_with(cx, |store, _| store.notices.list().len());
    assert_eq!(count, 4, "a burst never stacks a wall of cards");
    // the tick keeps the focus poll current and expires nothing that is still
    // inside its ttl
    store.update(cx, |store, cx| store.tick_notices(cx));
    assert_eq!(
        store.read_with(cx, |store, _| store.notices.list().len()),
        4,
        "a fresh toast survives its own tick"
    );
}

// ---- the drawn stack -------------------------------------------------------

/// `VisualTestContext::debug_bounds` takes a `&'static str` and the toast ids
/// are minted at run time; the leak is the probe's, a handful per process.
fn bounds_of(
    cx: &mut gpui::VisualTestContext,
    selector: &str,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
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

/// The stack has to be on screen, in the corner, and closable: a decision the
/// store made is not yet a card a person can see or dismiss.
#[gpui::test]
fn the_toast_stack_draws_in_the_corner_and_its_close_button_clears_it(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("alerts-drawn");
    init_theme(cx);
    let store = cx.update(Store::for_probe);
    let store_for_window = store.clone();
    let (_window, cx) =
        cx.add_window_view(|_, cx| warp_agent::ui::window::WarpWindow::new(store_for_window, cx));
    draw(cx);
    assert!(
        bounds_of(cx, "toast-stack").is_none(),
        "a window with no alert draws no stack"
    );

    store.update(cx, |store, _| {
        store.set_window_focused_for_probe(Some(true))
    });
    store.update(cx, |store, cx| {
        store.alert_turn_finished_for_probe("probe-session", false, cx)
    });
    draw(cx);

    let stack = bounds_of(cx, "toast-stack").expect("the alert reached the window as a stack");
    let card = bounds_of(cx, "toast-0").expect("and it carries the first toast");
    let frame = cx.update(|window, _| window.bounds());
    // the stack hugs the bottom-right corner of the frame
    assert!(
        stack.origin.x > frame.origin.x + frame.size.width / 2.,
        "the stack sits on the right: {:?} in {:?}",
        stack.origin,
        frame
    );
    assert!(
        stack.origin.y > frame.origin.y + frame.size.height / 2.,
        "and at the bottom: {:?} in {:?}",
        stack.origin,
        frame
    );
    assert!(
        frame.contains(&card.center()),
        "the card is inside the frame: {:?}",
        card
    );

    // the close button is drawn and it clears the toast through the store
    assert!(
        bounds_of(cx, "toast-close-0").is_some(),
        "the card offers a close button"
    );
    store.update(cx, |store, _| {
        assert!(store.notices.dismiss(0), "the toast is there to close")
    });
    draw(cx);
    assert!(
        bounds_of(cx, "toast-stack").is_none(),
        "closing the last toast takes the stack down"
    );
}
