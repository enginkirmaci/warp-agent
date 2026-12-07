//! The window root's chat chords: Ctrl+W closes the focused chat,
//! Ctrl+Shift+W every open one, Ctrl+N opens a chat — and a field keeps its
//! own Ctrl+W, so typing in the composer never closes the chat behind it.
//!
//! The store owns every close (`close_tile` re-parks pending cards, re-focuses
//! and persists), so these probes assert the store's shape after a real
//! keystroke in a drawn window, never a second close path.

use gpui::{TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, SessionItem, Store};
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

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

fn one_workspace(home: &HomeGuard) -> String {
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    workspace.to_string_lossy().to_string()
}

fn chat(id: &str, title: &str) -> SessionItem {
    SessionItem {
        id: id.into(),
        title: title.into(),
        updated_ms: 0,
        created_ms: 0,
        is_pinned: false,
        is_selected: false,
        is_running: false,
        is_editing: false,
        draft_title: String::new(),
    }
}

fn items() -> Vec<ChatItem> {
    vec![ChatItem::UserMessage {
        key: 0,
        text: "probe message".into(),
        created_ms: 0,
    }]
}

#[gpui::test]
fn chords_ctrl_w_closes_only_the_focused_chat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("chords-close-focused");
    init(cx);
    let folder = one_workspace(&home);
    let store = cx.update(Store::for_probe);
    let (first, second) = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            workspace.chats.push(chat("probe-one", "Probe one"));
            workspace.chats.push(chat("probe-two", "Probe two"));
        }
        let first = store.seed_probe_tile(&folder, "probe-one", "Probe one", items(), false, cx);
        let second = store.seed_probe_tile(&folder, "probe-two", "Probe two", items(), false, cx);
        store.focus_tile(&second, cx);
        (first, second)
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        2,
        "the fixture starts with both chats open"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        Some(second.clone()),
        "the second chat starts focused"
    );

    cx.simulate_keystrokes("ctrl-w");
    draw(cx);

    let keys: Vec<String> = store.read_with(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .map(|tile| tile.key.clone())
            .collect()
    });
    assert_eq!(
        keys,
        vec![first.clone()],
        "Ctrl+W closes exactly the focused chat"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        Some(first.clone()),
        "the remaining chat takes the focus"
    );
    assert!(
        window.read_with(cx, |window, _| window
            .tile_view_for_probe(&second)
            .is_none()),
        "the closed chat's view left the grid"
    );
}

#[gpui::test]
fn chords_ctrl_shift_w_closes_every_open_chat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("chords-close-all");
    init(cx);
    let folder = one_workspace(&home);
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.seed_probe_tile(&folder, "probe-one", "Probe one", items(), false, cx);
        store.seed_probe_tile(&folder, "probe-two", "Probe two", items(), false, cx);
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    assert_eq!(store.read_with(cx, |store, _| store.open_tiles.len()), 2);

    cx.simulate_keystrokes("ctrl-shift-w");
    draw(cx);

    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        0,
        "Ctrl+Shift+W closes every open chat"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        None,
        "no chat is left focused"
    );
}

#[gpui::test]
fn chords_ctrl_w_in_the_composer_keeps_the_chat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("chords-close-in-field");
    init(cx);
    let folder = one_workspace(&home);
    let store = cx.update(Store::for_probe);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-one", "Probe one", items(), false, cx);
        store.focus_tile(&key, cx);
        key
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let tile = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&key))
        .expect("the seeded tile renders a live view");
    let composer = tile.read_with(cx, |tile, cx| tile.composer_focus_for_probe(cx));
    cx.update(|window, cx| window.focus(&composer, cx));
    draw(cx);
    assert!(
        cx.update(|window, _| composer.is_focused(window)),
        "the composer takes the keyboard"
    );

    cx.simulate_input("hello w");
    cx.simulate_keystrokes("ctrl-w");
    draw(cx);

    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        1,
        "a Ctrl+W typed in the composer must not close the chat"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        Some(key.clone()),
        "the chat keeps the focus it had"
    );
}

/// A second workspace whose selected chat is focused: Ctrl+Shift+N must land
/// the new chat there, not in the workspace the probe first added.
#[gpui::test]
fn chords_ctrl_shift_n_opens_in_the_focused_chats_workspace(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("chords-new-in-focused-ws");
    init(cx);
    let first = one_workspace(&home);
    let second_folder = home.home.join("second");
    std::fs::create_dir_all(&second_folder).expect("second workspace folder");
    let second = second_folder.to_string_lossy().to_string();

    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&first, cx);
        store.add_workspace(&second, cx);
        // the newer chat belongs to `first`; selecting `second` afterwards is
        // what makes "the focused chat's workspace" differ from "the selected
        // workspace"
        let key = store.seed_probe_tile(&first, "probe-one", "Probe one", items(), false, cx);
        store.focus_tile(&key, cx);
        store.select_workspace(&second, cx);
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    assert_eq!(
        store.read_with(cx, |store, _| store.selected_workspace.clone()),
        Some(second.clone()),
        "the sidebar selection sits on the other workspace"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        Some("chat:probe-one".to_string()),
        "the focused chat belongs to the first workspace"
    );

    cx.simulate_keystrokes("ctrl-shift-n");
    draw(cx);

    let (keys, focus, selected) = store.read_with(cx, |store, _| {
        (
            store
                .open_tiles
                .iter()
                .map(|tile| tile.key.clone())
                .collect::<Vec<_>>(),
            store.focused_tile.clone(),
            store.selected_workspace.clone(),
        )
    });
    assert_eq!(
        keys.len(),
        2,
        "Ctrl+Shift+N opens exactly one chat: {keys:?}"
    );
    let new_key = focus.expect("the new chat is focused");
    assert_ne!(new_key, "chat:probe-one", "the new chat is the one focused");
    assert_eq!(
        selected,
        Some(first.clone()),
        "the chord moves the selection to the focused chat's workspace"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.tile_ws_key(&new_key)),
        Some(first.clone()),
        "the new chat was created in the focused chat's workspace"
    );
}

#[gpui::test]
fn chords_ctrl_n_opens_exactly_one_focused_chat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("chords-new-chat");
    init(cx);
    let folder = one_workspace(&home);
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    assert_eq!(
        store.read_with(cx, |store, _| store.open_tiles.len()),
        0,
        "the fixture starts with no open chat"
    );

    cx.simulate_keystrokes("ctrl-n");
    draw(cx);

    let keys: Vec<String> = store.read_with(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .map(|tile| tile.key.clone())
            .collect()
    });
    assert_eq!(keys.len(), 1, "Ctrl+N opens exactly one chat");
    assert_eq!(
        store.read_with(cx, |store, _| store.focused_tile.clone()),
        Some(keys[0].clone()),
        "the new chat is focused"
    );
    assert!(
        window.read_with(cx, |window, _| window
            .tile_view_for_probe(&keys[0])
            .is_some()),
        "the new chat renders a view"
    );
}

#[gpui::test]
fn chords_the_shortcut_sheet_lists_the_window_chords(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("chords-sheet");
    init(cx);

    let groups = warp_agent::shortcuts::groups();
    let window = groups
        .iter()
        .find(|group| group.title == "Window")
        .expect("the sheet has a Window group");
    let rows: Vec<(String, String)> = window
        .rows
        .iter()
        .map(|(keys, label)| (keys.to_string(), label.to_string()))
        .collect();
    for (keys, label) in [
        ("Ctrl K", "Search chats and workspaces"),
        ("Ctrl W", "Close the focused chat"),
        ("Ctrl Shift W", "Close every open chat"),
        ("Ctrl N", "New chat"),
        ("Ctrl Shift N", "New chat in this chat's workspace"),
    ] {
        assert!(
            rows.iter()
                .any(|(row_keys, row_label)| row_keys == keys && row_label == label),
            "the Window group is missing {keys:?} / {label:?}: {rows:?}"
        );
    }
}
