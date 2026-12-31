//! When Settings leaves exactly one harness enabled, its name is noise in a
//! tile and in the sidebar. The composer's selector pill, its placeholder and
//! the sidebar row's backend label all drop it for chats on that harness; a
//! chat bound to a different backend keeps its label.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Entity, TestAppContext, VisualTestContext};
use warp_agent::harness::HarnessId;
use warp_agent::store::{SessionItem, Store};
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn setup(
    cx: &mut TestAppContext,
    name: &str,
    enabled: &[&str],
    harness: &str,
) -> (HomeGuard, Entity<Store>, String) {
    let home = HomeGuard::new(name);
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    let key = store.update(cx, |store, cx| {
        for (id, entry) in store.settings.harnesses.iter_mut() {
            entry.enabled = enabled.contains(&id.as_str());
        }
        store.settings.default_harness = HarnessId::new(enabled[0]);
        store.sidebar_visible = true;
        store.add_workspace(&folder, cx);
        let harness = HarnessId::new(harness);
        store
            .ui
            .harness_by_session
            .insert("probe-chat".to_string(), harness.clone());
        let key = store.seed_probe_tile(&folder, "probe-chat", "Chat", Vec::new(), false, cx);
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = harness;
        }
        if let Some(ws) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            ws.chats.push(SessionItem {
                id: "probe-chat".into(),
                title: "Chat".into(),
                updated_ms: 1,
                created_ms: 1,
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
        store.focus_tile(&key, cx);
        key
    });
    (home, store, key)
}

#[gpui_kit::gpui::test]
fn the_sole_enabled_harness_names_itself_nowhere(cx: &mut TestAppContext) {
    let (_home, store, key) = setup(cx, "harness-label-single", &["opencode-v2"], "opencode-v2");
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        cx.debug_bounds("chat-title").is_some(),
        "the sidebar row draws, so the missing harness label is not just a hidden row"
    );
    assert!(
        cx.debug_bounds("chat-harness").is_none(),
        "the sidebar omits the sole enabled harness name"
    );
    assert!(
        cx.debug_bounds("pill-harness").is_none(),
        "the composer omits the sole enabled harness selector"
    );
    let tile = _window
        .read_with(cx, |window, _| window.tile_view_for_probe(&key))
        .expect("the seeded tile has a live view");
    assert_eq!(
        tile.read_with(cx, |tile, _| tile
            .composer_placeholder_for_probe()
            .to_string()),
        "Ask…",
        "the composer placeholder stops naming the sole harness"
    );
}

#[gpui_kit::gpui::test]
fn more_than_one_enabled_harness_keeps_the_names(cx: &mut TestAppContext) {
    let (_home, store, key) = setup(
        cx,
        "harness-label-multiple",
        &["opencode-v2", "opencode"],
        "opencode-v2",
    );
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        cx.debug_bounds("chat-harness").is_some(),
        "the sidebar names the backend when more than one harness is enabled"
    );
    assert!(
        cx.debug_bounds("pill-harness").is_some(),
        "the composer keeps the selector when there is a choice"
    );
    let tile = _window
        .read_with(cx, |window, _| window.tile_view_for_probe(&key))
        .expect("the seeded tile has a live view");
    assert_eq!(
        tile.read_with(cx, |tile, _| tile
            .composer_placeholder_for_probe()
            .to_string()),
        "Ask opencode v2…",
        "the placeholder names the harness while there is a choice"
    );
}

#[gpui_kit::gpui::test]
fn a_chat_bound_to_another_backend_keeps_its_label(cx: &mut TestAppContext) {
    let (_home, store, key) = setup(cx, "harness-label-other", &["opencode-v2"], "opencode");
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        cx.debug_bounds("chat-harness").is_some(),
        "a session on another (even disabled) harness still names it in the sidebar"
    );
    assert!(
        cx.debug_bounds("pill-harness").is_some(),
        "its bound composer still shows which harness it runs on"
    );
    let tile = _window
        .read_with(cx, |window, _| window.tile_view_for_probe(&key))
        .expect("the seeded tile has a live view");
    assert_eq!(
        tile.read_with(cx, |tile, _| tile
            .composer_placeholder_for_probe()
            .to_string()),
        "Ask opencode…",
        "its placeholder keeps the backend name"
    );
}
