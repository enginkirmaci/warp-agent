//! Closing a chat while its run is live must not revive the dead tile's
//! session mapping: a sidebar click has to reopen a fresh tile.

mod client_support;
use client_support::runtime::HomeGuard;
use gpui::TestAppContext;
use serde_json::json;

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

#[gpui_kit::gpui::test]
fn closing_a_running_tile_still_lets_the_sidebar_reopen_it(cx: &mut TestAppContext) {
    init_theme(cx);
    let home = HomeGuard::new("reopen-running");
    home.door.set_workspaces(json!([{
        "path": "/tmp/client-work",
        "name": "client-work",
        "general": false,
        "connected": true,
        "running": false,
        "sessions": [{
            "id": "s-1",
            "harness": "opencode",
            "title": "Client chat",
            "ownership": "runtime",
            "running": false
        }]
    }]));
    let store = home.attach(cx);
    home.wait_until(cx, &store, "the session is listed", |store| {
        store
            .workspaces
            .iter()
            .any(|w| w.chats.iter().any(|c| c.id == "s-1"))
    });
    store.update(cx, |store, cx| store.select_session("s-1", cx));
    home.wait_until(cx, &store, "the chat opens", |store| {
        store
            .open_tiles
            .iter()
            .any(|t| t.session_id.as_deref() == Some("s-1"))
    });
    let key = store.read_with(cx, |store, _| {
        store
            .open_tiles
            .iter()
            .find(|t| t.session_id.as_deref() == Some("s-1"))
            .expect("opened chat")
            .key
            .clone()
    });

    // The run is observed while the tile is open, so the GUI remembers which
    // tile owns this run.
    home.door.push_attached(json!({
        "event": "run-state",
        "run": "run-live-1",
        "state": "running",
        "session": "s-1",
        "workspace": "/tmp/client-work",
        "harness": "opencode",
        "background": false
    }));
    home.wait_until(cx, &store, "the running state lands", |store| {
        store.is_busy("s-1")
    });

    store.update(cx, |store, cx| store.close_tile(&key, cx));
    assert!(store.read_with(cx, |store, _| store.open_tiles.is_empty()));

    // The run keeps reporting while its tile is closed: the closed tile's key
    // must not be re-bound as the session's live tile.
    home.door.push_attached(json!({
        "event": "run-state",
        "run": "run-live-1",
        "state": "completed",
        "session": "s-1",
        "workspace": "/tmp/client-work",
        "harness": "opencode",
        "background": false,
        "result": "finished"
    }));
    home.wait_until(cx, &store, "the terminal state lands", |store| {
        !store.is_busy("s-1")
    });

    // A follow-up run keeps the chat live in the sidebar when the person
    // clicks its row again.
    home.door.push_attached(json!({
        "event": "run-state",
        "run": "run-live-1",
        "state": "running",
        "session": "s-1",
        "workspace": "/tmp/client-work",
        "harness": "opencode",
        "background": false
    }));
    home.wait_until(cx, &store, "the chat is running again", |store| {
        store.is_busy("s-1")
    });

    store.update(cx, |store, cx| store.select_session("s-1", cx));
    home.wait_until(cx, &store, "the sidebar reopens the closed chat", |store| {
        store
            .open_tiles
            .iter()
            .any(|t| t.session_id.as_deref() == Some("s-1"))
    });
}
