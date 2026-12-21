//! Protocol-4 door payloads shared by the headless door server and its wire
//! tests. Run snapshots/summaries never contain prompts or transcripts.
//!
//! GUI control wire shapes (T13):
//! - `gui-call` push: `{"event":"gui-call","correlation":"<opaque>",
//!   "cmd":"open-workspace"|"new-chat","params":{<all original request fields
//!   except id/cmd>}, ...all original request fields except the framing `id`
//!   preserved at the top level}`. `cmd` is the trimmed/normalized command.
//!   The caller's answer id is never put on a push, so a GUI connection's own
//!   in-flight request ids cannot collide.
//! - `focus` push: `{"event":"focus","reason":"gui-already-attached"}`.
//! - `gui-reply` request: `{"id":<reply request id>,"cmd":"gui-reply",
//!   "correlation":"<opaque>","result":<payload>}` or `{"...","error":"<named
//!   error>"}`; its own answer id is acknowledged independently while the
//!   pending original caller receives exactly the result payload or error.
//!   Object results are passed through as the answer payload; a non-object
//!   `result` is wrapped as `{"result": <payload>}` so the answer frame can
//!   carry it.

use serde::Serialize;
use serde_json::{Value, json};

use crate::harness::{
    ConnectionKind, FormFieldKind, HarnessCapabilities, HarnessEvent, HarnessId, HealthState,
    MessageRole, PartPayload, SessionId, SessionOrigin, SessionState, ToolState,
};
use crate::oc::ModelInfo;
use crate::runtime::{
    HarnessAvailability, HarnessMetadata, RunRecord, RunState, SessionOwnership, SessionRecord,
    normalize_workspace_path,
};

pub const APP: &str = "warp-agent";
pub const CMD_GUI_ATTACH: &str = "gui-attach";
pub const CMD_GUI_REPLY: &str = "gui-reply";
pub const EVENT_GUI_CALL: &str = "gui-call";
pub const EVENT_FOCUS: &str = "focus";
pub const EVENT_STATUS: &str = "status";

/// Build the GUI-only push for one proxied UI command. `correlation` is the
/// unique opaque correlation id; the original caller request fields are kept
/// both at the top level and in `params` (except the framing `id`, and `cmd`
/// in `params`). The caller's answer id is deliberately not forwarded on the
/// push; the original caller's answer still carries its own id.
pub fn gui_call_frame(correlation: &str, command: &str, request: &Value) -> Value {
    let mut frame = request.clone();
    if !frame.is_object() {
        frame = json!({});
    }
    if let Some(object) = frame.as_object_mut() {
        object.remove("id");
    }
    frame["cmd"] = json!(command.trim());
    let mut params = request.as_object().cloned().unwrap_or_default();
    params.remove("id");
    params.remove("cmd");
    frame["event"] = json!(EVENT_GUI_CALL);
    frame["correlation"] = json!(correlation);
    frame["params"] = Value::Object(params);
    frame
}

/// Build the `focus` control push sent to the existing GUI when a second
/// window tries to attach.
pub fn focus_frame(reason: &str) -> Value {
    json!({"event": EVENT_FOCUS, "reason": reason})
}

/// One full durable run snapshot (`run` command). Prompt text, prompt
/// fingerprints and transcript bodies are deliberately absent.
#[derive(Clone, Debug, Serialize)]
pub struct RunSnapshot {
    pub run: String,
    pub state: &'static str,
    pub owner: &'static str,
    pub harness: String,
    pub workspace: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub session: Option<String>,
    pub background: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub result: Option<String>,
    pub error: Option<String>,
    pub recovery_attempts: u32,
    pub cancel_requested: bool,
    pub accepted: bool,
    pub sent: bool,
    pub last_progress: Option<String>,
}

/// One compact durable-run summary (`runs` command): no prompt, transcript or
/// final result body.
#[derive(Clone, Debug, Serialize)]
pub struct RunSummary {
    pub run: String,
    pub state: &'static str,
    pub owner: &'static str,
    pub harness: String,
    pub workspace: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub session: Option<String>,
    pub background: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub error: Option<String>,
    pub recovery_attempts: u32,
    pub cancel_requested: bool,
}

pub fn run_snapshot(record: &RunRecord) -> RunSnapshot {
    RunSnapshot {
        run: record.id.as_str().to_string(),
        state: record.state.as_wire(),
        owner: "runtime",
        harness: record.harness.as_str().to_string(),
        workspace: record
            .directory
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        model: record.model.clone(),
        variant: record.variant.clone(),
        session: record
            .session
            .as_ref()
            .map(|session| session.as_str().to_string()),
        background: record.background,
        created_at: record.created_ms,
        updated_at: record.updated_ms,
        result: record.result.clone(),
        error: record.error.clone(),
        recovery_attempts: record.recovery_attempts,
        cancel_requested: record.cancel_requested,
        accepted: record.accepted,
        sent: record.sent,
        last_progress: record.last_progress.clone(),
    }
}

pub fn run_summary(record: &RunRecord) -> RunSummary {
    RunSummary {
        run: record.id.as_str().to_string(),
        state: record.state.as_wire(),
        owner: "runtime",
        harness: record.harness.as_str().to_string(),
        workspace: record
            .directory
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        model: record.model.clone(),
        variant: record.variant.clone(),
        session: record
            .session
            .as_ref()
            .map(|session| session.as_str().to_string()),
        background: record.background,
        created_at: record.created_ms,
        updated_at: record.updated_ms,
        error: record.error.clone(),
        recovery_attempts: record.recovery_attempts,
        cancel_requested: record.cancel_requested,
    }
}

/// Counts for the status payload's runtime-owned run summary.
pub fn run_counts(records: &[RunRecord]) -> serde_json::Value {
    let count = |state: RunState| {
        records
            .iter()
            .filter(|record| record.state == state)
            .count()
    };
    serde_json::json!({
        "total": records.len(),
        "active": records.iter().filter(|record| !record.state.is_terminal()).count(),
        "queued": count(RunState::Queued),
        "running": count(RunState::Running),
        "waiting": count(RunState::Waiting),
        "completed": count(RunState::Completed),
        "failed": count(RunState::Failed),
        "cancelled": count(RunState::Cancelled),
        "interrupted": count(RunState::Interrupted),
    })
}

pub fn ownership_wire(ownership: SessionOwnership) -> &'static str {
    match ownership {
        SessionOwnership::Runtime => "runtime",
        SessionOwnership::External => "external",
        SessionOwnership::Unmanaged => "unmanaged",
    }
}

pub fn session_record_json(record: &SessionRecord) -> Value {
    json!({
        "id": record.id.as_str(),
        // `id` is the answer's reserved framing field (kit::door::answer_frame
        // drops it from the payload), so the session id is also exposed under
        // stable non-framing keys for callers of create/fork/session.
        "session": record.id.as_str(),
        "session_id": record.id.as_str(),
        "title": record.title,
        "harness": record.harness.as_str(),
        "running": record.running,
        "ownership": ownership_wire(record.ownership),
        "parent": record.parent.as_ref().map(SessionId::as_str),
        "directory": record
            .directory
            .as_ref()
            .map(|path| normalize_workspace_path(path)),
        "updated_ms": record.updated_ms,
        "created_ms": record.created_ms,
        "origin": match record.origin {
            Some(SessionOrigin::Subagent) => Some("subagent"),
            None => None,
        },
    })
}

pub fn harness_capabilities_json(capabilities: &HarnessCapabilities) -> Value {
    json!({
        "commands": capabilities.commands,
        "skills": capabilities.skills,
        "skill_activation": capabilities.skill_activation,
        "forms": capabilities.forms,
        "questions": capabilities.questions,
        "permissions": capabilities.permissions,
        "diffs": capabilities.diffs,
        "subagents": capabilities.subagents,
        "inbox": capabilities.inbox,
        "revert": capabilities.revert,
        "shell": capabilities.shell,
        "background_sessions": capabilities.background_sessions,
        "mcp_read": capabilities.mcp_read,
        "mcp_management": capabilities.mcp_management,
        "compaction": capabilities.compaction,
        "fork": capabilities.fork,
        "multi_location": capabilities.multi_location,
    })
}

/// One harness row in the legacy `status`/`harness metadata` shape.
pub fn harness_metadata_json(metadata: &HarnessMetadata, executable: &str) -> Value {
    let state = match &metadata.availability {
        HarnessAvailability::Disabled => "disabled",
        HarnessAvailability::Unavailable(_) => "unavailable",
        HarnessAvailability::Available => match metadata.health.state {
            HealthState::Ready => "ready",
            HealthState::Starting => "starting",
            HealthState::Unavailable => "stopped",
        },
    };
    let available = state == "ready";
    let connection = match metadata.connection {
        ConnectionKind::Managed => "managed",
        ConnectionKind::Attached => "attached",
    };
    json!({
        "id": metadata.id.as_str(),
        "label": metadata.label,
        "connection": connection,
        "enabled": !matches!(metadata.availability, HarnessAvailability::Disabled),
        "available": available,
        "state": state,
        "executable": executable,
        "capabilities": harness_capabilities_json(&metadata.capabilities),
    })
}

/// The legacy models answer: flat key list, catalog with variants, and the
/// enabled harness options. Entries are filtered to the enabled harnesses and
/// optionally to one requested harness.
pub fn models_payload(
    infos: &[ModelInfo],
    requested: Option<&HarnessId>,
    harnesses: &[HarnessMetadata],
) -> Value {
    let enabled: Vec<&HarnessId> = harnesses
        .iter()
        .filter(|metadata| !matches!(metadata.availability, HarnessAvailability::Disabled))
        .map(|metadata| &metadata.id)
        .collect();
    let entries: Vec<&ModelInfo> = infos
        .iter()
        .filter(|model| enabled.contains(&&model.harness))
        .filter(|model| requested.is_none_or(|harness| &model.harness == harness))
        .collect();
    let models: Vec<&str> = entries.iter().map(|model| model.key.as_str()).collect();
    let catalog: Vec<Value> = entries
        .iter()
        .map(|model| {
            json!({
                "key": model.key,
                "harness": model.harness,
                "variants": model.variants,
                "context_limit": model.context_limit,
            })
        })
        .collect();
    let harnesses: Vec<Value> = harnesses
        .iter()
        .filter(|metadata| !matches!(metadata.availability, HarnessAvailability::Disabled))
        .map(|metadata| {
            json!({
                "id": metadata.id.as_str(),
                "label": metadata.label,
            })
        })
        .collect();
    json!({
        "models": models,
        "catalog": catalog,
        "harnesses": harnesses,
    })
}

/// The session id carried by a raw harness event, if any. The door applies the
/// runtime hidden-session predicate to this before forwarding the frame.
pub fn harness_event_session(event: &HarnessEvent) -> Option<&SessionId> {
    match event {
        HarnessEvent::SessionCreated { session, .. }
        | HarnessEvent::SessionChanged { session, .. }
        | HarnessEvent::SessionDeleted { session }
        | HarnessEvent::SessionStatus { session, .. }
        | HarnessEvent::PartRemoved { session, .. }
        | HarnessEvent::Todos { session, .. }
        | HarnessEvent::CommandOutput { session, .. } => Some(session),
        HarnessEvent::MessageSnapshot { message } => Some(&message.session),
        HarnessEvent::PartSnapshot { part } => Some(&part.session),
        HarnessEvent::PermissionAsked { request } => Some(&request.session),
        HarnessEvent::PermissionReplied { session, .. }
        | HarnessEvent::QuestionResolved { session, .. }
        | HarnessEvent::Error { session, .. } => session.as_ref(),
        HarnessEvent::QuestionAsked { request } => Some(&request.session),
        HarnessEvent::Connected
        | HarnessEvent::Reconnecting { .. }
        | HarnessEvent::Disconnected { .. }
        | HarnessEvent::Exited
        | HarnessEvent::Health(_)
        | HarnessEvent::ModelsLoaded { .. }
        | HarnessEvent::AgentsLoaded { .. }
        | HarnessEvent::CommandsLoaded { .. }
        | HarnessEvent::SkillsLoaded { .. } => None,
    }
}

/// The legacy protocol-3 `harness-event` push frame. Existing fields and
/// event type names are unchanged; the headless door adds matching
/// subscriptions per connection.
pub fn harness_event_frame(harness: &HarnessId, event: &HarnessEvent) -> Value {
    let mut frame = json!({"event": "harness-event", "harness": harness.as_str()});
    let (kind, session, data) = match event {
        HarnessEvent::Connected => ("connected", None, json!({})),
        HarnessEvent::Reconnecting { attempt } => {
            ("reconnecting", None, json!({"attempt": attempt}))
        }
        HarnessEvent::Disconnected { reason } => ("disconnected", None, json!({"reason": reason})),
        HarnessEvent::Exited => ("exited", None, json!({})),
        HarnessEvent::Health(health) => (
            "health",
            None,
            json!({
                "state": match health.state {
                    HealthState::Starting => "starting",
                    HealthState::Ready => "ready",
                    HealthState::Unavailable => "unavailable",
                },
                "detail": health.detail,
            }),
        ),
        HarnessEvent::SessionCreated {
            session,
            title,
            parent,
            agent,
        } => (
            "session-created",
            Some(session.as_str()),
            json!({
                "title": title,
                "parent": parent.as_ref().map(SessionId::as_str),
                "agent": agent,
            }),
        ),
        HarnessEvent::SessionChanged {
            session,
            title,
            parent,
            agent,
        } => (
            "session-changed",
            Some(session.as_str()),
            json!({
                "title": title,
                "parent": parent.as_ref().map(SessionId::as_str),
                "agent": agent,
            }),
        ),
        HarnessEvent::SessionDeleted { session } => {
            ("session-deleted", Some(session.as_str()), json!({}))
        }
        HarnessEvent::SessionStatus { session, state } => (
            "session-status",
            Some(session.as_str()),
            json!({
                "state": match state {
                    SessionState::Idle => "idle",
                    SessionState::Busy => "busy",
                    SessionState::Retry => "retry",
                },
            }),
        ),
        HarnessEvent::MessageSnapshot { message } => (
            "message",
            Some(message.session.as_str()),
            json!({
                "id": message.id,
                "role": match message.role {
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                },
            }),
        ),
        HarnessEvent::PartSnapshot { part } => (
            "part",
            Some(part.session.as_str()),
            json!({
                "id": part.id,
                "message_id": part.message_id,
                "payload": part_payload_wire(&part.payload),
            }),
        ),
        HarnessEvent::PartRemoved { session, part_id } => (
            "part-removed",
            Some(session.as_str()),
            json!({"id": part_id}),
        ),
        HarnessEvent::Todos { session, todos } => (
            "todos",
            Some(session.as_str()),
            json!({
                "todos": todos
                    .iter()
                    .map(|todo| json!({
                        "content": todo.content,
                        "status": todo.status.as_wire(),
                        "priority": todo.priority,
                    }))
                    .collect::<Vec<_>>(),
            }),
        ),
        HarnessEvent::PermissionAsked { request } => (
            "permission-asked",
            Some(request.session.as_str()),
            json!({
                "id": request.id,
                "action": request.action,
                "resources": request.resources,
                "message": request.message,
                "diff": request.diff,
            }),
        ),
        HarnessEvent::PermissionReplied {
            session,
            request,
            decision,
        } => (
            "permission-replied",
            session.as_ref().map(SessionId::as_str),
            json!({
                "id": request,
                "decision": match decision {
                    crate::harness::PermissionDecision::Once => "once",
                    crate::harness::PermissionDecision::Always => "always",
                    crate::harness::PermissionDecision::Reject => "reject",
                },
            }),
        ),
        HarnessEvent::QuestionAsked { request } => (
            "question-asked",
            Some(request.session.as_str()),
            json!({
                "id": request.id,
                "title": request.title,
                "fields": request.fields.iter().map(|field| json!({
                    "id": field.id,
                    "title": field.title,
                    "kind": form_field_kind_wire(field.kind),
                    "required": field.required,
                    "options": field.options,
                })).collect::<Vec<_>>(),
            }),
        ),
        HarnessEvent::QuestionResolved {
            session,
            request,
            summary,
        } => (
            "question-resolved",
            session.as_ref().map(SessionId::as_str),
            json!({"id": request, "summary": summary}),
        ),
        HarnessEvent::CommandOutput { session, result } => (
            "command-output",
            Some(session.as_str()),
            match result {
                Ok(output) => json!({"ok": true, "text": output}),
                Err(error) => json!({"ok": false, "error": error}),
            },
        ),
        HarnessEvent::ModelsLoaded { models } => {
            ("models-loaded", None, json!({"count": models.len()}))
        }
        HarnessEvent::AgentsLoaded { agents } => {
            ("agents-loaded", None, json!({"count": agents.len()}))
        }
        HarnessEvent::CommandsLoaded {
            directory,
            commands,
        } => (
            "commands-loaded",
            None,
            json!({
                "directory": directory.as_ref().map(|path| path.to_string_lossy()),
                "count": commands.len(),
            }),
        ),
        HarnessEvent::SkillsLoaded { directory, skills } => (
            "skills-loaded",
            None,
            json!({
                "directory": directory.as_ref().map(|path| path.to_string_lossy()),
                "count": skills.len(),
            }),
        ),
        HarnessEvent::Error {
            session,
            message,
            retryable,
        } => (
            "error",
            session.as_ref().map(SessionId::as_str),
            json!({"message": message, "retryable": retryable}),
        ),
    };
    frame["type"] = json!(kind);
    if let Some(session) = session {
        frame["session"] = json!(session);
    }
    frame["data"] = data;
    frame
}

fn part_payload_wire(payload: &PartPayload) -> Value {
    match payload {
        PartPayload::Text(text) => json!({"kind": "text", "text": text}),
        PartPayload::Reasoning(text) => json!({"kind": "reasoning", "text": text}),
        PartPayload::Tool(tool) => json!({
            "kind": "tool",
            "name": tool.name,
            "state": match &tool.state {
                ToolState::Pending => json!({"kind": "pending"}),
                ToolState::Running => json!({"kind": "running"}),
                ToolState::Completed { output } => json!({"kind": "completed", "output": output}),
                ToolState::Failed { message } => json!({"kind": "failed", "message": message}),
            },
            "input": tool.input,
            "title": tool.title,
            "metadata": tool.metadata,
        }),
        PartPayload::StepStart => json!({"kind": "step-start"}),
        PartPayload::StepFinish => json!({"kind": "step-finish"}),
        PartPayload::File(file) => {
            json!({"kind": "file", "url": file.url, "filename": file.filename})
        }
    }
}

fn form_field_kind_wire(kind: FormFieldKind) -> &'static str {
    match kind {
        FormFieldKind::Text => "text",
        FormFieldKind::Number => "number",
        FormFieldKind::Integer => "integer",
        FormFieldKind::Boolean => "boolean",
        FormFieldKind::Multiselect => "multiselect",
        FormFieldKind::External => "external",
    }
}
