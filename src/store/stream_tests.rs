//! The transcript stream state machine driven through the production runtime
//! event seam: protocol-4 `harness-event` frames in, store state out.

use super::test_support::{HomeGuard, lock_home};
use super::*;
use serde_json::json;

fn runtime_store(
    cx: &mut gpui::TestAppContext,
    name: &str,
) -> (HomeGuard, String, gpui::Entity<Store>) {
    let home = HomeGuard::new();
    let _ = name;
    let folder = home.home.join("workspace");
    std::fs::create_dir_all(&folder).expect("workspace");
    let folder = folder.to_string_lossy().to_string();
    let store = super::test_support::test_store(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
    });
    (home, folder, store)
}

fn push_frame(
    store: &gpui::Entity<Store>,
    cx: &mut gpui::TestAppContext,
    frame: serde_json::Value,
) {
    store.update(cx, |store, cx| {
        store.on_runtime_event(
            crate::client::ClientEvent::Push {
                subscription: None,
                frame,
            },
            cx,
        );
    });
}

fn push_ask(
    store: &gpui::Entity<Store>,
    cx: &mut gpui::TestAppContext,
    action: &str,
    ask: serde_json::Value,
) {
    store.update(cx, |store, cx| {
        store.on_runtime_event(
            crate::client::ClientEvent::Ask {
                action: action.to_string(),
                frame: json!({"event": "ask", "action": action, "ask": ask}),
            },
            cx,
        );
    });
}

fn harness_event(
    harness: &str,
    session: &str,
    kind: &str,
    data: serde_json::Value,
) -> serde_json::Value {
    json!({
        "event": "harness-event",
        "harness": harness,
        "session": session,
        "type": kind,
        "data": data,
    })
}

fn part(payload: serde_json::Value) -> serde_json::Value {
    json!({
        "id": "part-1-1-t0",
        "message_id": "msg-1-1",
        "payload": payload,
    })
}

#[gpui_kit::gpui::test]
fn a_runtime_stream_drives_the_transcript_and_asks(cx: &mut gpui::TestAppContext) {
    let _lock = lock_home();
    let (home, folder, store) = runtime_store(cx, "stream");
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(&folder, "s1", "Probe", Vec::new(), true, cx)
        })
    });
    let _ = home;

    // session/title arrives as session-changed; the tile takes the title
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "session-changed",
            json!({"title": "Typed chat"}),
        ),
    );
    // a full part snapshot replaces the text in place
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "part",
            part(json!({"kind": "text", "text": "hello from the fake"})),
        ),
    );
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "part",
            part(json!({"kind": "text", "text": "hello from the fake, streamed"})),
        ),
    );
    // step parts drive the working note
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "part",
            part(json!({"kind": "step-start"})),
        ),
    );
    push_frame(
        &store,
        cx,
        harness_event("opencode", "s1", "part", {
            let mut value = part(json!({
                "kind": "tool",
                "name": "bash",
                "title": "bash",
                "state": {"kind": "completed", "output": "ok"},
                "input": {"command": "ls"},
                "metadata": {"filediff": {"patch": "diff --git a/x b/x", "additions": 1, "deletions": 0}},
            }));
            value["id"] = json!("tool1");
            value
        }),
    );
    push_frame(
        &store,
        cx,
        harness_event("opencode", "s1", "part", {
            let mut value = part(json!({
                "kind": "tool",
                "name": "read",
                "state": {"kind": "failed", "message": "no such file"},
                "input": {"filePath": "missing.rs"},
            }));
            value["id"] = json!("tool2");
            value
        }),
    );
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "part",
            part(json!({"kind": "step-finish"})),
        ),
    );
    push_ask(
        &store,
        cx,
        "asked",
        json!({
            "id": "q1", "kind": "question", "harness": "opencode",
            "session": "s1", "owner_session": "s1", "auto_countdown": null,
            "request": {"kind": "question", "fields": [
                {"id": "choice", "title": "Which?", "kind": "multiselect", "required": true, "options": ["a", "b"]}
            ]},
        }),
    );
    push_ask(
        &store,
        cx,
        "asked",
        json!({
            "id": "perm1", "kind": "permission", "harness": "opencode",
            "session": "s1", "owner_session": "s1", "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]},
        }),
    );
    push_ask(
        &store,
        cx,
        "asked",
        json!({
            "id": "perm2", "kind": "permission", "harness": "opencode",
            "session": "s1", "owner_session": "s1", "auto_countdown": null,
            "request": {
                "kind": "permission", "action": "edit", "resources": ["src/main.rs"],
                "message": "Allow edit?", "diff": "@@ -1 +1 @@\n-old\n+new\n",
            },
        }),
    );
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "todos",
            json!({"todos": [{"content": "ship the runtime path", "status": "in_progress", "priority": "high"}]}),
        ),
    );
    push_frame(
        &store,
        cx,
        harness_event("opencode", "s1", "session-status", json!({"state": "idle"})),
    );

    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the tile is open");
        assert_eq!(tile.title, "Typed chat");
        assert!(tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::AssistantText { text, .. } if text == "hello from the fake, streamed"
        )));
        assert!(!tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::SystemNote { text, .. } if text == super::notes::STEP_NOTE
        )));
        assert!(tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::Tool(tool) if tool.tool == "bash" && tool.title == "bash" && tool.diff.is_some()
        )));
        assert!(
            tile.items.iter().any(|item| matches!(
                item.as_ref(),
                ChatItem::Tool(tool) if tool.tool == "bash" && tool.details.output.contains("ok")
            )),
            "a completed tool shows its output"
        );
        assert!(
            tile.items.iter().any(|item| matches!(
                item.as_ref(),
                ChatItem::Tool(tool) if tool.tool == "read"
                    && tool.is_error
                    && tool.details.error.contains("no such file")
            )),
            "a failed tool shows why"
        );
        assert!(
            tile.items.iter().any(|item| matches!(
                item.as_ref(),
                ChatItem::Permission(permission) if permission.id == "perm2"
                    && permission.has_diff()
                    && permission.detail == "src/main.rs\nAllow edit?"
            )),
            "an edit ask carries the patch and the harness's sentence"
        );
        assert!(tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::Permission(permission) if permission.id == "perm1"
        )));
        assert!(tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::Question(question) if question.id == "q1"
        )));
        assert!(tile.tasks.iter().any(|task| task.content == "ship the runtime path"));
        assert!(!store.running_by_session.contains("s1"));
    });
}

#[gpui_kit::gpui::test]
fn a_retracted_live_part_leaves_the_transcript(cx: &mut gpui::TestAppContext) {
    let _lock = lock_home();
    let (_home, folder, store) = runtime_store(cx, "retract");
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(&folder, "s1", "Live", Vec::new(), true, cx)
        })
    });
    let mut live = part(json!({"kind": "text", "text": "half an ans"}));
    live["id"] = json!("part-1-1-t0");
    push_frame(&store, cx, harness_event("opencode", "s1", "part", live));
    let mut grown = part(json!({"kind": "text", "text": "half an answer"}));
    grown["id"] = json!("part-1-1-t0");
    push_frame(&store, cx, harness_event("opencode", "s1", "part", grown));
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the tile is open");
        let texts: Vec<&str> = tile
            .items
            .iter()
            .filter_map(|item| match item.as_ref() {
                ChatItem::AssistantText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["half an answer"], "the part grew in place");
    });

    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "s1",
            "part-removed",
            json!({"id": "part-1-1-t0"}),
        ),
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the tile is open");
        assert!(
            !tile
                .items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::AssistantText { .. })),
            "the retracted row is gone, not left as a ghost answer"
        );
    });
}

#[gpui_kit::gpui::test]
fn a_raw_busy_turn_draws_the_working_note_once(cx: &mut gpui::TestAppContext) {
    let _lock = lock_home();
    let (_home, folder, store) = runtime_store(cx, "working");
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(&folder, "raw-1", "Raw chat", Vec::new(), true, cx)
        })
    });
    let notes = |cx: &mut gpui::TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .tile_by_key(&key)
                .map(|tile| {
                    tile.items
                        .iter()
                        .filter(|item| {
                            matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                                if text == super::notes::STEP_NOTE)
                        })
                        .count()
                })
                .unwrap_or(0)
        })
    };
    let busy = harness_event(
        "opencode",
        "raw-1",
        "session-status",
        json!({"state": "busy"}),
    );
    push_frame(&store, cx, busy.clone());
    assert_eq!(notes(cx), 1, "a busy turn says it is working");
    push_frame(&store, cx, busy);
    assert_eq!(notes(cx), 1, "a repeated status does not stack notes");
    let step = json!({
        "id": "step-1",
        "message_id": "m1",
        "payload": {"kind": "step-start"},
    });
    push_frame(&store, cx, harness_event("opencode", "raw-1", "part", step));
    assert_eq!(notes(cx), 1, "the step frame adds nothing on top");
    push_frame(
        &store,
        cx,
        harness_event(
            "opencode",
            "raw-1",
            "session-status",
            json!({"state": "idle"}),
        ),
    );
    assert_eq!(notes(cx), 0, "the note must not outlive the turn");
}

#[gpui_kit::gpui::test]
fn a_live_part_delta_grows_the_row_and_refuses_a_mismatch(cx: &mut gpui::TestAppContext) {
    let _lock = lock_home();
    let (_home, folder, store) = runtime_store(cx, "delta");
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(&folder, "delta-1", "Delta chat", Vec::new(), true, cx)
        })
    });
    let send = |cx: &mut gpui::TestAppContext, event: serde_json::Value| {
        store.update(cx, |store, cx| {
            store.on_ui_event(
                UiEvent::Event {
                    ws_key: folder.clone(),
                    event,
                },
                cx,
            );
        });
    };
    let text = |cx: &mut gpui::TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .tile_by_key(&key)
                .and_then(|tile| {
                    tile.items.iter().find_map(|item| match item.as_ref() {
                        ChatItem::AssistantText { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                })
                .unwrap_or_default()
        })
    };
    let delta = |delta: &str, length: u64| {
        json!({
            "type": "message.part.delta",
            "properties": {
                "sessionID": "delta-1",
                "part": {
                    "id": "part-1-1-t0",
                    "messageID": "msg-1-1",
                    "type": "text",
                    "delta": delta,
                    "length": length,
                },
            },
        })
    };

    // a delta is the whole text when the row does not exist yet
    send(cx, delta("half", 4));
    assert_eq!(text(cx), "half");
    send(cx, delta(" an answer", 14));
    assert_eq!(text(cx), "half an answer", "the row grew in place");
    // a delta whose length does not fit is refused; the next full snapshot heals it
    send(cx, delta(" and more", 20));
    assert_eq!(text(cx), "half an answer", "a mismatched delta is ignored");
    send(
        cx,
        json!({
            "type": "message.part.updated",
            "properties": {
                "sessionID": "delta-1",
                "part": {
                    "id": "part-1-1-t0",
                    "messageID": "msg-1-1",
                    "type": "text",
                    "text": "half an answer and more",
                },
            },
        }),
    );
    assert_eq!(
        text(cx),
        "half an answer and more",
        "the snapshot heals the row"
    );
}
