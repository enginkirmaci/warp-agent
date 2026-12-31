//! Long sidebar names trim before the row's hover actions.
//!
//! Folder and chat rows draw their plus/kebab/delete buttons in a right-hand
//! slot. The name must stop before that slot even when its hover controls are
//! hidden, so a hover never paints the actions on top of the text.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{TestAppContext, VisualTestContext, px};
use warp_agent::harness::HarnessId;
use warp_agent::store::{ChatItem, ChatLayout, SessionItem};
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[gpui_kit::gpui::test]
fn long_folder_and_chat_names_stop_before_the_hover_actions(cx: &mut TestAppContext) {
    let home = HomeGuard::new("sidebar-hover-actions");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let folder = home
        .home
        .join("a-really-long-workspace-folder-name-that-must-truncate-before-the-hover-actions");
    std::fs::create_dir_all(&folder).expect("workspace folder");
    let folder = folder.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        // A single enabled harness hides the sidebar's backend label, leaving
        // `now` as the whole meta slot exercise the min-width rule.
        for (id, entry) in store.settings.harnesses.iter_mut() {
            entry.enabled = id == "opencode";
        }
        store.settings.default_harness = HarnessId::new("opencode");
        store.sidebar_visible = true;
        store.settings.chat_layout = ChatLayout::Grid;
        store.add_workspace(&folder, cx);
        store
            .ui
            .harness_by_session
            .insert("long-chat".to_string(), HarnessId::new("opencode"));
        let key = store.seed_probe_tile(
            &folder,
            "long-chat",
            "A very long chat title that must trim before the hover actions reach it",
            vec![ChatItem::UserMessage {
                key: 0,
                text: "hello".into(),
                created_ms: now_ms(),
                attachments: Vec::new(),
            }],
            false,
            cx,
        );
        if let Some(ws) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            ws.chats.push(SessionItem {
                id: "long-chat".into(),
                title: "A very long chat title that must trim before the hover actions reach it"
                    .into(),
                updated_ms: now_ms(),
                created_ms: now_ms(),
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // The folder name ends before the plus/kebab cluster, not under it.
    let folder_name = cx
        .debug_bounds("ws-name")
        .expect("the long folder name draws");
    let folder_new = cx.debug_bounds("ws-new").expect("the folder plus draws");
    let folder_more = cx.debug_bounds("ws-kebab").expect("the folder menu draws");
    assert!(
        folder_name.size.width > px(20.),
        "the folder name keeps a readable prefix ({folder_name:?})"
    );
    assert!(
        folder_name.right() <= folder_new.left() + px(0.5),
        "the folder name stops before the plus: name {:?}, plus {:?}",
        folder_name,
        folder_new
    );
    assert!(
        folder_name.right() <= folder_more.left() + px(0.5),
        "the folder name stops before the menu: name {:?}, menu {:?}",
        folder_name,
        folder_more
    );

    // The chat title ends before its delete/kebab cluster as well.
    let chat_title = cx
        .debug_bounds("chat-title")
        .expect("the long chat title draws");
    let chat_del = cx
        .debug_bounds("chat-del")
        .expect("the chat delete button draws");
    let chat_more = cx.debug_bounds("chat-more").expect("the chat menu draws");
    assert!(
        chat_title.size.width > px(20.),
        "the chat title keeps a readable prefix ({chat_title:?})"
    );
    assert!(
        chat_title.right() <= chat_del.left() + px(0.5),
        "the chat title stops before delete: title {:?}, delete {:?}",
        chat_title,
        chat_del
    );
    assert!(
        chat_title.right() <= chat_more.left() + px(0.5),
        "the chat title stops before the menu: title {:?}, menu {:?}",
        chat_title,
        chat_more
    );
}
