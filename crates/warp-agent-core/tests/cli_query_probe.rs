//! Typed query mapping tests for the CLI read commands (T15). These never start
//! a host; they pin the door-payload-to-output mapping used by cli_probe.

use serde_json::{Value, json};
use warp_agent_core::query::{self, ChatEntry, MAX_CHAT_SHOW_MESSAGES};

fn session_row(id: &str, ownership: &str, title: &str, directory: &str) -> Value {
    json!({
        "id": id,
        "session": id,
        "session_id": id,
        "title": title,
        "harness": "opencode",
        "running": true,
        "ownership": ownership,
        "parent": null,
        "directory": directory,
        "updated_ms": 20,
        "created_ms": 10,
        "origin": null,
    })
}

#[test]
fn status_models_runs_and_workspace_mapping_keep_door_fields() {
    let status = query::status_report(
        4242,
        json!({
            "id": 7,
            "ok": true,
            "gui_attached": true,
            "pid": 99,
            "workspaces": [{
                "path": "/tmp/project",
                "name": "project",
                "general": false,
                "connected": true,
                "running": 1,
                "sessions": [{
                    "id": "s1", "title": "Chat", "harness": "opencode",
                    "running": true, "ownership": "runtime"
                }]
            }],
            "harnesses": [{
                "id": "opencode", "label": "OpenCode", "connection": "managed",
                "enabled": true, "available": false, "state": "stopped",
                "executable": "opencode", "capabilities": {"shell": true}
            }],
            "runs": {
                "total": 3, "active": 1, "queued": 0, "running": 1, "waiting": 0,
                "completed": 1, "failed": 1, "cancelled": 0, "interrupted": 0
            },
            "run_summary": {
                "total": 3, "active": 1, "queued": 0, "running": 1, "waiting": 0,
                "completed": 1, "failed": 1, "cancelled": 0, "interrupted": 0
            }
        }),
    )
    .expect("status maps");
    assert_eq!(status.protocol, 4);
    assert_eq!(status.endpoint, "127.0.0.1:4242");
    assert_eq!(status.pid, Some(99));
    assert!(status.gui_attached);
    assert_eq!(status.workspaces[0].sessions[0].id, "s1");
    assert_eq!(status.harnesses[0].capabilities["shell"], true);
    assert_eq!(status.runs.completed, 1);
    let workspaces = query::workspaces_report(&status);
    assert_eq!(workspaces.workspaces, status.workspaces);

    let models = query::models_report(json!({
        "models": ["model-a", "model-b"],
        "catalog": [{
            "key": "model-a", "harness": "opencode",
            "variants": ["low", "high"], "context_limit": 128000
        }],
        "harnesses": [{"id": "opencode", "label": "OpenCode"}]
    }))
    .expect("models map");
    assert_eq!(models.models, vec!["model-a", "model-b"]);
    assert_eq!(models.catalog[0].variants, vec!["low", "high"]);
    assert_eq!(models.catalog[0].context_limit, 128000);

    let runs = query::runs_report(json!({
        "runs": [{
            "run": "r-new", "state": "completed", "owner": "runtime",
            "harness": "opencode", "workspace": "/tmp/project",
            "model": "model-a", "variant": "high", "session": "s1",
            "background": false, "created_at": 300, "updated_at": 310,
            "error": null, "recovery_attempts": 0, "cancel_requested": false
        }, {
            "run": "r-old", "state": "failed", "owner": "runtime",
            "harness": "opencode", "workspace": null, "model": null,
            "variant": null, "session": null, "background": true,
            "created_at": 100, "updated_at": 150, "error": "boom",
            "recovery_attempts": 1, "cancel_requested": false
        }]
    }))
    .expect("runs map");
    assert_eq!(runs.runs.len(), 2);
    assert_eq!(runs.runs[0].run, "r-new");
    let runs_json = serde_json::to_value(&runs).expect("runs serialize");
    assert!(
        runs_json["runs"][0].get("result").is_none(),
        "summaries carry no result field"
    );
    assert!(runs.runs[1].background);
    assert_eq!(runs.runs[1].error.as_deref(), Some("boom"));

    let snapshot = query::run_snapshot_report(json!({
        "run": "r-new", "state": "completed", "owner": "runtime",
        "harness": "opencode", "workspace": "/tmp/project", "model": "model-a",
        "variant": "high", "session": "s1", "background": false,
        "created_at": 300, "updated_at": 310, "result": "final text",
        "error": null, "recovery_attempts": 0, "cancel_requested": false,
        "accepted": true, "sent": true, "last_progress": "message:m1"
    }))
    .expect("snapshot maps");
    assert_eq!(snapshot.result.as_deref(), Some("final text"));
    assert!(snapshot.accepted);
    assert_eq!(snapshot.last_progress.as_deref(), Some("message:m1"));
}

#[test]
fn chat_list_drops_external_and_unmanaged_and_uses_session_id() {
    let report = query::chats_report(json!({
        "sessions": [
            session_row("chat-runtime", "runtime", "Runtime chat", "/tmp/w"),
            session_row("chat-external", "external", "Flow session", "/tmp/w"),
            session_row("chat-unmanaged", "unmanaged", "Unmanaged", "/tmp/w"),
            {
                "id": "chat-only-id", "title": "No session alias", "harness": "opencode",
                "running": false, "ownership": "runtime", "directory": "/tmp/x",
                "updated_ms": 1, "created_ms": 0
            }
        ]
    }))
    .expect("chats map");
    assert_eq!(report.chats.len(), 2);
    assert_eq!(report.sessions, report.chats);
    assert_eq!(report.chats[0].id, "chat-runtime");
    assert_eq!(report.chats[0].session_id, "chat-runtime");
    assert_eq!(report.chats[0].workspace.as_deref(), Some("/tmp/w"));
    assert_eq!(report.chats[0].directory.as_deref(), Some("/tmp/w"));
    assert_eq!(report.chats[1].id, "chat-only-id");

    // The answer frame's request id is not the session id.
    let entry = query::session_report(json!({
        "id": 99,
        "session": "chat-1", "session_id": "chat-1", "title": "One",
        "harness": "opencode", "running": false, "ownership": "runtime",
        "directory": "/tmp/w", "created_ms": 1, "updated_ms": 2
    }))
    .expect("session maps");
    assert_eq!(entry.id, "chat-1");
    assert_eq!(entry.session, "chat-1");
}

#[test]
fn chat_show_bounds_to_newest_messages_and_keeps_transcript_shape() {
    let session: ChatEntry =
        serde_json::from_value(session_row("chat-long", "runtime", "Long chat", "/tmp/w"))
            .expect("entry");
    let total = MAX_CHAT_SHOW_MESSAGES + 7;
    let messages: Vec<Value> = (0..total)
        .map(|index| {
            json!({
                "message": {"id": format!("m{index}"), "role": "assistant"},
                "parts": [{"payload": {"kind": "text", "text": format!("text-{index}")}}]
            })
        })
        .collect();
    let report =
        query::chat_show_report(session.clone(), json!({"messages": messages})).expect("show");
    assert!(report.truncated);
    assert_eq!(report.message_count, total);
    assert_eq!(report.shown_messages, MAX_CHAT_SHOW_MESSAGES);
    assert_eq!(report.messages.len(), MAX_CHAT_SHOW_MESSAGES);
    assert_eq!(report.messages[0]["message"]["id"], "m7");
    assert_eq!(
        report.messages[MAX_CHAT_SHOW_MESSAGES - 1]["message"]["id"],
        format!("m{}", total - 1)
    );
    assert_eq!(report.transcript.messages.len(), MAX_CHAT_SHOW_MESSAGES);
    assert_eq!(report.transcript.message_count, total);
    assert!(report.transcript.truncated);
    assert_eq!(report.session.id, "chat-long");
    assert_eq!(report.id, "chat-long");

    let small = query::chat_show_report(
        session,
        json!({"messages": [{"message": {"id": "a", "role": "user"}, "parts": []}]}),
    )
    .expect("small show");
    assert!(!small.truncated);
    assert_eq!(small.shown_messages, 1);
    assert!(query::chat_show_report(ChatEntry::default(), json!({"unexpected": []})).is_err());
}

#[test]
fn harness_list_and_health_merge_metadata_with_health() {
    let metadata = json!({
        "harnesses": [{
            "id": "opencode", "label": "OpenCode", "connection": "managed",
            "enabled": true, "available": false, "state": "stopped",
            "executable": "opencode", "capabilities": {"shell": true, "forms": false}
        }]
    });
    let report = query::harnesses_report(metadata.clone()).expect("harnesses map");
    assert_eq!(report.harnesses.len(), 1);
    assert_eq!(report.harnesses[0].connection, "managed");
    assert_eq!(report.harnesses[0].capabilities["forms"], false);

    let health = query::harness_health_report(
        "opencode",
        json!({"state": "unavailable", "detail": "harness opencode is not running"}),
        metadata,
    )
    .expect("health maps");
    assert_eq!(health.id, "opencode");
    assert_eq!(health.state, "unavailable");
    assert_eq!(health.health.state, "unavailable");
    assert_eq!(
        health.detail.as_deref(),
        Some("harness opencode is not running")
    );
    assert_eq!(health.metadata.id, "opencode");
    assert_eq!(health.capabilities["shell"], true);

    assert!(
        query::harness_health_report(
            "missing",
            json!({"state": "unavailable", "detail": null}),
            json!({"harnesses": []})
        )
        .is_err()
    );
}
