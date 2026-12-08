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
use warp_agent::store::{ChatItem, SessionItem, Store};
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
