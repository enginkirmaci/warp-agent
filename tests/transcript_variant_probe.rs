//! A chat restores the effort tier it last ran on, and a live turn feeds the
//! same `info` object the transcript does.
//!
//! The host used to answer a transcript with `provider`/`model`/`tokens` and
//! push a live `message` frame with only `id`/`role`. A reopened chat therefore
//! fell back to the global `(default)` effort, and a live turn's provider,
//! model, effort and token count never reached the tile at all — the context
//! readout and the effort pill only moved after a refetch. Both paths now carry
//! one `info` object (`providerID`, `modelID`, `variant`, `tokens`, `time`,
//! `cost`), so this probe reads the restore and the live update back from the
//! real store.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::TestAppContext;
use serde_json::json;
use warp_agent::harness::HarnessId;
use warp_agent::store::{ChatItem, Store};

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

/// The composer facts this probe reads back from a tile.
struct TileFacts {
    selected_model: Option<String>,
    selected_variant: Option<String>,
    variants: Vec<String>,
    context_text: Option<String>,
}

fn tile(store: &gpui::Entity<Store>, cx: &mut TestAppContext, key: &str) -> TileFacts {
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(key).expect("the chat's tile");
        TileFacts {
            selected_model: tile.selected_model.clone(),
            selected_variant: tile.selected_variant.clone(),
            variants: tile.variants.clone(),
            context_text: tile.context_text.clone(),
        }
    })
}

fn open_session(cx: &mut TestAppContext, home: &HomeGuard) -> (gpui::Entity<Store>, String) {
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
    (store, key)
}

#[gpui_kit::gpui::test]
fn a_transcript_restores_the_effort_tier_it_ran_on(cx: &mut TestAppContext) {
    init_theme(cx);
    let home = HomeGuard::new("transcript-variant-restore");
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
    // No composer_by_session row in ui.json: the transcript is the only
    // record of what this chat last ran on.
    home.door.set_models(json!({
        "models": ["anthropic/claude-sonnet"],
        "catalog": [{
            "key": "anthropic/claude-sonnet",
            "harness": "opencode",
            "variants": ["low", "medium", "high"],
            "context_limit": 200000
        }],
        "harnesses": [{"id": "opencode", "label": "OpenCode"}]
    }));
    home.door.set_transcript(vec![
        json!({
            "message": {
                "id": "m-user", "session": "s-1", "role": "user", "created_ms": 1
            },
            "parts": [{"id": "p-user", "payload": {"kind": "text", "text": "hello"}}]
        }),
        json!({
            "message": {
                "id": "m-answer", "session": "s-1", "role": "assistant",
                "created_ms": 2, "completed_ms": 9,
                "provider": "anthropic", "model": "claude-sonnet",
                "variant": "high",
                "tokens": {"input": 100000, "output": 200, "reasoning": 0,
                           "cache_read": 0, "cache_write": 0},
                "cost_micros": 500
            },
            "parts": [{"id": "p-answer", "payload": {"kind": "text", "text": "done"}}]
        }),
    ]);

    let (store, key) = open_session(cx, &home);
    home.wait_until(cx, &store, "the transcript is applied", |store| {
        store
            .tile_by_key(&key)
            .is_some_and(|tile| !tile.items.is_empty())
    });

    let restored = tile(&store, cx, &key);
    assert_eq!(
        restored.selected_variant.as_deref(),
        Some("high"),
        "the chat reopens on the effort its last turn ran at",
    );
    assert!(
        restored.variants.iter().any(|variant| variant == "high"),
        "and that tier is one of the model's listed options: {:?}",
        restored.variants,
    );
    assert_eq!(
        restored.selected_model.as_deref(),
        Some("anthropic/claude-sonnet"),
        "the model comes from the same transcript",
    );
    let restored_ctx = restored.context_text.clone().expect("context readout");
    assert!(
        restored_ctx.starts_with("50%") && restored_ctx.contains("200.0k"),
        "the context readout reads the limit the catalogue reports: {restored_ctx:?}",
    );
}

#[gpui_kit::gpui::test]
fn a_live_message_frame_feeds_provider_model_effort_and_tokens(cx: &mut TestAppContext) {
    init_theme(cx);
    let home = HomeGuard::new("live-message-info");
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
    home.door.set_models(json!({
        "models": ["anthropic/claude-sonnet"],
        "catalog": [{
            "key": "anthropic/claude-sonnet",
            "harness": "opencode",
            "variants": ["low", "high"],
            "context_limit": 200000
        }],
        "harnesses": [{"id": "opencode", "label": "OpenCode"}]
    }));
    // Start from an empty transcript so the tiles' facts come from the push.
    home.door.set_transcript(Vec::new());
    let (store, key) = open_session(cx, &home);
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.items
                .push(std::sync::Arc::new(ChatItem::AssistantText {
                    key: "row-1".into(),
                    text: "streaming".into(),
                    meta_label: String::new(),
                    created_ms: 1,
                }));
        }
    });

    // The frame the host now pushes for a live message: one `info` object,
    // exactly like the transcript's message.
    home.push(
        cx,
        &store,
        json!({
            "event": "harness-event",
            "type": "message",
            "harness": "opencode",
            "session": "s-1",
            "data": {
                "id": "m-live", "sessionID": "s-1", "role": "assistant",
                "time": {"created": 3, "completed": 4},
                "providerID": "anthropic", "modelID": "claude-sonnet",
                "variant": "high",
                "tokens": {"input": 100000, "output": 400,
                           "reasoning": 0, "cache": {"read": 0, "write": 0}},
                "cost": 0.0005
            }
        }),
    );
    home.wait_until(cx, &store, "the live tokens land", |store| {
        store
            .tile_by_key(&key)
            .is_some_and(|tile| tile.context_text.is_some())
    });

    let live = tile(&store, cx, &key);
    // The readout can only name a percentage once the pushed message named a
    // provider and model the catalogue knows, so this one line proves both
    // facts reached the tile.
    let live_ctx = live.context_text.clone().expect("context readout");
    assert!(
        live_ctx.starts_with("50%") && live_ctx.contains("200.0k"),
        "a live turn's provider, model and tokens reach the readout without a refetch: {live_ctx:?}",
    );

    // A second push for the same message keeps the readout honest.
    home.push(
        cx,
        &store,
        json!({
            "event": "harness-event",
            "type": "message",
            "harness": "opencode",
            "session": "s-1",
            "data": {
                "id": "m-live", "sessionID": "s-1", "role": "assistant",
                "time": {"created": 3, "completed": 4},
                "providerID": "anthropic", "modelID": "claude-sonnet",
                "variant": "high",
                "tokens": {"input": 160000, "output": 400,
                           "reasoning": 0, "cache": {"read": 0, "write": 0}},
                "cost": 0.0005
            }
        }),
    );
    home.wait_until(cx, &store, "the second count lands", |store| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.context_text.clone())
            .is_some_and(|text| text.starts_with("80%"))
    });
    let _ = HarnessId::new("opencode");
}
