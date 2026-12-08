//! Concept 1's tile head and its thinking beat, in the real window.
//!
//! Two promises the concept makes that a unit test on the store cannot see:
//!
//! - the head carries **two** lines — the chat's name over the workspace it
//!   runs in — and the workspace line is drawn for a chat whose session has a
//!   workspace, never for one that has none;
//! - a busy chat's **three dots** live at the transcript's tail, under the
//!   newest row, where the reply will land; the head keeps its word, so one
//!   state is not announced twice by motion and never by a word alone.
//!
//! The probe reads laid-out bounds, so a drift back to a one-line head, a
//! missing workspace line or a dots row that lost its tail seat fails here
//! rather than only in a screenshot.

use gpui::{TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, PermissionItem, SessionItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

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

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

/// A seeded chat in `<home>/warp-station`: the workspace row exists in the
/// tree, so the head has a display name to read. `running` starts a turn.
/// The store is the one the caller opens the window with — a second
/// `Store::for_probe` would be a different store with no tile in it.
fn seed(
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    home: &HomeGuard,
    running: bool,
) -> String {
    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Review the door protocol against the token file rules.".into(),
            created_ms: 0,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Reading the token file now, then the tests.".into(),
            meta_label: "probe".into(),
            created_ms: 0,
        },
    ];
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        if let Some(ws) = store
            .workspaces
            .iter_mut()
            .find(|ws| ws.folder_path() == folder)
        {
            ws.chats.push(SessionItem {
                id: "probe-chat".into(),
                title: "Probe chat".into(),
                updated_ms: 0,
                created_ms: 0,
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, running, cx);
        store.focus_tile(&key, cx);
        key
    })
}

#[gpui_kit::gpui::test]
fn the_head_carries_the_workspace_under_the_title(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-workspace");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let store = cx.update(Store::for_probe);
    let key = seed(cx, &store, &home, false);
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let store_read = store.read_with(cx, |store, _| store.tile_workspace_name(&key));
    assert_eq!(
        store_read, "warp-station",
        "the head's second line is the workspace's display name",
    );

    let head = cx.debug_bounds("tile-head").expect("the head draws");
    let title = cx.debug_bounds("tile-title").expect("the title draws");
    let workspace = cx
        .debug_bounds("tile-workspace")
        .expect("the workspace line draws under the title");

    // Two lines, in one head: the workspace line starts below the title and
    // still fits above the head's hairline.
    assert!(
        workspace.top() >= title.bottom() - gpui::px(2.),
        "the workspace line sits under the title ({} vs {})",
        workspace.top(),
        title.bottom(),
    );
    assert!(
        workspace.bottom() <= head.bottom() + gpui::px(1.),
        "the workspace line stays inside the head",
    );
    assert!(
        title.bottom() - title.top() < head.size.height,
        "the title is one line of a two-line head",
    );
    assert!(
        workspace.size.width > gpui::px(20.),
        "the workspace name has room ({})",
        workspace.size.width,
    );
}

#[gpui_kit::gpui::test]
fn a_busy_chat_beats_at_the_tail_and_the_head_keeps_its_word(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-dots");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let store = cx.update(Store::for_probe);
    let _key = seed(cx, &store, &home, true);
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    // The beat is the transcript's own last child: below the newest row and
    // inside the transcript's box.
    let dots = cx
        .debug_bounds("tile-dots")
        .expect("a busy chat draws its three dots");
    let transcript = cx.debug_bounds("transcript").expect("the transcript draws");
    assert!(
        dots.top() > transcript.top(),
        "the dots sit inside the transcript, not in its head ({} vs {})",
        dots.top(),
        transcript.top(),
    );
    assert!(
        dots.bottom() <= transcript.bottom() + gpui::px(1.),
        "the dots are the transcript's tail row ({} vs {})",
        dots.bottom(),
        transcript.bottom(),
    );

    // The head states the same thing in words.
    let state = cx
        .debug_bounds("tile-state")
        .expect("a busy chat still says Running in its head");
    assert!(
        state.size.width > gpui::px(20.),
        "the head keeps its word ({})",
        state.size.width,
    );
    // …and it says it as a statement, not a control: nothing happens when a
    // person presses a running chat's state.
    assert!(
        cx.debug_bounds("tile-state-is-statement").is_some(),
        "a running chat's state is a status, not a button",
    );
    assert!(
        cx.debug_bounds("tile-state-is-control").is_none(),
        "only a waiting chat's state is a control",
    );
}

/// A chat blocked on a person is not working, even though its run is still
/// live. The card is the next move; an animated beat beside "Needs approval"
/// would say two things about one state, and the family rule is that a state
/// is announced once.
///
/// The Stop button is the one thing that must NOT follow the beat: aborting a
/// paused turn is a real move, and a composer that hid it would strand the
/// person with a card they cannot dismiss by stopping.
#[gpui_kit::gpui::test]
fn a_chat_blocked_on_a_person_draws_no_beat_and_keeps_its_stop(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-waiting");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Push it, then tell me what landed.".into(),
            created_ms: 0,
        },
        ChatItem::Permission(PermissionItem {
            id: "ask-1".into(),
            session_id: "probe-chat".into(),
            kind: "bash".into(),
            detail: "git push origin main".into(),
            is_v2: false,
            diff: None,
            answer: None,
            was_auto_answered: false,
            auto_countdown: None,
        }),
    ];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, true, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    assert!(
        cx.debug_bounds("tile-dots").is_none(),
        "a chat blocked on a person draws no working beat",
    );
    let state = cx
        .debug_bounds("tile-state")
        .expect("the head still says what the chat waits on");
    assert!(
        state.size.width > gpui::px(20.),
        "the head keeps its word ({})",
        state.size.width,
    );
    assert!(
        cx.debug_bounds("stop").is_some(),
        "a paused turn can still be aborted from the composer",
    );
}

/// Two cards behind one word: the head says how many, and the word is the way
/// to the newest of them.
///
/// One word was not enough. A chat can hold a permission *and* a question, and
/// they are two screens of scrolling apart; "Needs approval" alone read as one
/// card. The count is the head's cheapest fact, and the press is the way to the
/// card a person has to answer — a chat with no tasks and no agents draws no
/// flyout button, so before this there was no way to jump to it at all.
#[gpui_kit::gpui::test]
fn a_chat_waiting_on_two_cards_counts_them_and_jumps_to_one(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-waiting-count");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    // Enough transcript between the two asks that the newest one is off
    // screen: a jump that lands anywhere looks like a jump when the list is
    // one screen tall.
    let mut items = vec![ChatItem::Permission(PermissionItem {
        id: "ask-1".into(),
        session_id: "probe-chat".into(),
        kind: "bash".into(),
        detail: "git push origin main".into(),
        is_v2: false,
        diff: None,
        answer: None,
        was_auto_answered: false,
        auto_countdown: None,
    })];
    for i in 0..40 {
        items.push(ChatItem::UserMessage {
            key: i,
            text: format!("filler message {i}"),
            created_ms: i as i64,
        });
        items.push(ChatItem::AssistantText {
            key: format!("a{i}"),
            text: format!("filler answer {i}"),
            meta_label: String::new(),
            created_ms: i as i64 + 1,
        });
    }
    items.push(ChatItem::Permission(PermissionItem {
        id: "ask-2".into(),
        session_id: "probe-chat".into(),
        kind: "bash".into(),
        detail: "cargo publish".into(),
        is_v2: false,
        diff: None,
        answer: None,
        was_auto_answered: false,
        auto_countdown: None,
    }));
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, true, cx);
        store.focus_tile(&key, cx);
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    // The word is the newest card's, and the count rides beside it: one card
    // is the word's own job, so the marker only appears for a second.
    assert!(
        cx.debug_bounds("tile-state-word").is_some(),
        "a waiting head still says its word",
    );
    // The other half of the role: a waiting chat's state *is* the press that
    // jumps to the card, so a screen reader must hear a button.
    assert!(
        cx.debug_bounds("tile-state-is-control").is_some(),
        "a waiting chat's state is the control that reveals the card",
    );
    let count = cx
        .debug_bounds("tile-state-count")
        .expect("a second waiting card is counted");
    assert!(
        count.size.width > gpui::px(8.),
        "the count is drawn, not a zero-width spacer ({})",
        count.size.width,
    );

    // The jump: the transcript opens at the tail (the newest row), and the
    // first ask is far above it. Pressing the state brings a card back.
    //
    // `ListState` reports its scrollbar offset as a negative y — how far the
    // content moved up — so the probe compares the positive distance scrolled.
    let scrolled = |cx: &VisualTestContext| {
        -window
            .read_with(cx, |window, _| {
                window.tile_view_for_probe("chat:probe-chat")
            })
            .map(|view| view.read_with(cx, |tile, _| tile.transcript_scroll_offset_for_probe()))
            .expect("the chat mounts")
            .as_f32()
    };
    let before = scrolled(cx);
    let state = cx.debug_bounds("tile-state").expect("the state draws");
    cx.simulate_click(state.center(), gpui::Modifiers::default());
    draw(cx);
    let after = scrolled(cx);
    assert!(
        after < before,
        "pressing the state scrolls back to the card it names ({before} → {after})",
    );
    assert!(
        cx.debug_bounds("permission-card").is_some(),
        "and the card it landed on is drawn",
    );
}

/// A chat that landed while a person was reading another tile reads exactly
/// like one that landed an hour ago.
///
/// The transcript's own "done in 4 s" is a screen of scrolling away, and the
/// strip's age label is in the other layout. So the head carries the mark —
/// but only a *settled* chat: while a turn runs, "Running" is the fact, and an
/// age ticking against it would say the opposite of what is happening.
#[gpui_kit::gpui::test]
fn a_settled_chat_says_how_long_ago_it_moved(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-age");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    // A chat whose last message landed two hours ago: the stamp is what
    // `note_turn_duration` leaves behind, an hour-scale mark.
    let now = chrono::Local::now().timestamp_millis();
    let two_hours_ago = now - 2 * 60 * 60 * 1000;
    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Run the bump gate.".into(),
            created_ms: two_hours_ago,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Done.".into(),
            meta_label: "probe".into(),
            created_ms: two_hours_ago + 1,
        },
    ];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(
            &folder,
            "probe-chat",
            "Probe chat",
            items.clone(),
            false,
            cx,
        );
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    assert!(
        cx.debug_bounds("tile-age").is_some(),
        "a settled chat's head says how long ago it moved",
    );
}

/// The other half of the mark: a running chat must not carry it.
///
/// While a turn runs, `Running` is the fact, and an age ticking beside it
/// would say the opposite of what is happening. It is a test of its own
/// because a tile view is cached against its tile's revision entity: a
/// reseeded tile would leave the old view drawing the old snapshot, so the
/// running chat needs a window of its own.
#[gpui_kit::gpui::test]
fn a_running_chat_carries_no_age_mark(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-age-running");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let now = chrono::Local::now().timestamp_millis();
    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Run the bump gate.".into(),
            created_ms: now - 1000,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Running it.".into(),
            meta_label: "probe".into(),
            created_ms: now - 999,
        },
    ];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, true, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    assert!(
        cx.debug_bounds("tile-state").is_some(),
        "a running chat's head says Running",
    );
    assert!(
        cx.debug_bounds("tile-age").is_none(),
        "a running chat says Running, not how long ago it last moved",
    );
}

#[gpui_kit::gpui::test]
fn an_idle_chat_draws_no_beat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-head-idle");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let store = cx.update(Store::for_probe);
    let _key = seed(cx, &store, &home, false);
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    assert!(
        cx.debug_bounds("tile-dots").is_none(),
        "an idle chat beats no dots",
    );
}
