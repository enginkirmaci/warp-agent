//! Protocol-4 door payloads shared by the headless door server and its wire
//! tests. Run snapshots/summaries never contain prompts or transcripts.
//!
//! GUI control wire shapes (T13):
//! - `gui-call` push: `{"event":"gui-call","correlation":"<opaque>",
//!   "cmd":"open-workspace"|"new-chat"|"open-session","params":{<all original request fields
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
    ConnectionKind, FormFieldKind, FormRequest, HarnessCapabilities, HarnessEvent, HarnessId,
    HealthState, PartPayload, PermissionDecision, PermissionRequest, SessionId, SessionOrigin,
    SessionState, ToolState,
};
use crate::oc::ModelInfo;
use crate::runtime::{
    AskEvent, AskFailure, AskOutcome, AskRecord, AskRequest, AskResolution, AskResolvedBy,
    AutoAllowPolicy, HarnessAvailability, HarnessMetadata, RunRecord, RunState, SessionOwnership,
    SessionRecord, normalize_workspace_path,
};

pub const APP: &str = "warp-agent";
pub const CMD_GUI_ATTACH: &str = "gui-attach";
pub const CMD_GUI_REPLY: &str = "gui-reply";
pub const EVENT_GUI_CALL: &str = "gui-call";
pub const EVENT_FOCUS: &str = "focus";
pub const EVENT_STATUS: &str = "status";
pub const CMD_ASKS: &str = "asks";
pub const EVENT_ASK: &str = "ask";
pub const CMD_OPEN_SESSION: &str = "open-session";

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
            HealthState::AuthRequired => "auth-required",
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
                    HealthState::AuthRequired => "auth-required",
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
        // The live frame carries the same `info` object the transcript does
        // (provider, model, variant, tokens, cost, completion time), built by
        // the same bridge: a live turn's context readout and effort then
        // match what a reopened chat reads back from its history.
        HarnessEvent::MessageSnapshot { message } => (
            "message",
            Some(message.session.as_str()),
            crate::harness::bridge::message_info_json(message),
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

/// Serialize one pending ask for protocol-4 (`asks` command, `status.asks`,
/// and ask lifecycle pushes). It contains only the ask contract: identifiers,
/// kind, directory/session owner, the approval/form fields and runtime
/// auto-allow countdown. No transcript or prompt text is included.
pub fn ask_record_json(record: &AskRecord) -> Value {
    let request = match &record.request {
        AskRequest::Permission(PermissionRequest {
            action,
            resources,
            message,
            diff,
            ..
        }) => json!({
            "kind": "permission",
            "action": action,
            "resources": resources,
            "message": message,
            "diff": diff,
        }),
        AskRequest::Question(FormRequest { title, fields, .. }) => json!({
            "kind": "question",
            "title": title,
            "fields": fields.iter().map(|field| json!({
                "id": field.id,
                "title": field.title,
                "kind": form_field_kind_wire(field.kind),
                "required": field.required,
                "options": field.options,
            })).collect::<Vec<_>>(),
        }),
    };
    json!({
        "id": record.id,
        "kind": record.kind.as_wire(),
        "harness": record.harness.as_str(),
        "directory": record.directory.as_ref().map(|path| path.to_string_lossy()),
        "session": record.session.as_str(),
        "owner_session": record.owner_session.as_ref().map(SessionId::as_str),
        "request": request,
        "auto_countdown": record.auto_countdown,
        "created_ms": record.created_ms,
    })
}

/// Serialize the runtime auto-allow policy that accompanies pending asks.
pub fn auto_allow_json(policy: &AutoAllowPolicy) -> Value {
    json!({
        "enabled": policy.enabled,
        "instant": policy.instant,
        "default_min_seconds": policy.default_min_seconds,
        "default_max_seconds": policy.default_max_seconds,
        "away_min_seconds": policy.away_min_seconds,
        "away_max_seconds": policy.away_max_seconds,
        "workday_start_hour": policy.workday_start_hour,
        "lunch_start_hour": policy.lunch_start_hour,
        "lunch_end_hour": policy.lunch_end_hour,
        "off_hours_start_hour": policy.off_hours_start_hour,
    })
}

/// Pending-ask snapshot for the `asks` command and `status.asks`.
pub fn asks_payload(asks: &[AskRecord], policy: &AutoAllowPolicy) -> Value {
    json!({
        "asks": asks.iter().map(ask_record_json).collect::<Vec<_>>(),
        "auto_allow": auto_allow_json(policy),
    })
}

/// One resolved-ask fact; no transcript content, only the decision/answer.
pub fn ask_resolution_json(resolution: &AskResolution) -> Value {
    let outcome = match &resolution.outcome {
        AskOutcome::Permission(decision) => json!({
            "kind": "permission",
            "decision": match decision {
                PermissionDecision::Once => "once",
                PermissionDecision::Always => "always",
                PermissionDecision::Reject => "reject",
            },
        }),
        AskOutcome::Question { answer, summary } => json!({
            "kind": "question",
            "answer": answer.as_ref().map(|answer| answer.values.clone()),
            "summary": summary,
        }),
        AskOutcome::Withdrawn => json!({"kind": "withdrawn"}),
    };
    json!({
        "id": resolution.id,
        "kind": resolution.kind.as_wire(),
        "harness": resolution.harness.as_str(),
        "directory": resolution.directory.as_ref().map(|path| path.to_string_lossy()),
        "session": resolution.session.as_str(),
        "owner_session": resolution.owner_session.as_ref().map(SessionId::as_str),
        "outcome": outcome,
        "resolved_by": match resolution.resolved_by {
            AskResolvedBy::Runtime => "runtime",
            AskResolvedBy::AutoAllow => "auto_allow",
            AskResolvedBy::Harness => "harness",
        },
        "auto_answered": resolution.auto_answered,
    })
}

/// One failed-ask reply fact; the ask stays pending/parked for a retry.
pub fn ask_failure_json(failure: &AskFailure) -> Value {
    json!({
        "ask": ask_record_json(&failure.ask),
        "auto_attempt": failure.auto_attempt,
        "error": failure.error,
    })
}

/// Build one ask lifecycle push. `event` is always `ask`; `action` is
/// `asked`/`updated`/`resolved`/`reply-failed`.
pub fn ask_event_frame(event: &AskEvent) -> Value {
    match event {
        AskEvent::Asked(record) => json!({
            "event": EVENT_ASK,
            "action": "asked",
            "ask": ask_record_json(record),
        }),
        AskEvent::Updated(record) => json!({
            "event": EVENT_ASK,
            "action": "updated",
            "ask": ask_record_json(record),
        }),
        AskEvent::Resolved(resolution) => json!({
            "event": EVENT_ASK,
            "action": "resolved",
            "resolution": ask_resolution_json(resolution),
        }),
        AskEvent::ReplyFailed(failure) => json!({
            "event": EVENT_ASK,
            "action": "reply-failed",
            "failure": ask_failure_json(failure),
        }),
    }
}

#[cfg(test)]
mod ask_protocol_tests {
    use super::*;
    use crate::harness::{FormAnswer, FormField, FormFieldKind, FormRequest, PermissionRequest};
    use crate::runtime::{AskKind, AskOutcome, AskRecord, AskResolution, AskResolvedBy};
    use std::collections::BTreeMap;

    fn permission_ask() -> AskRecord {
        AskRecord {
            id: "perm-1".into(),
            kind: AskKind::Permission,
            harness: HarnessId::new("opencode"),
            directory: Some("/tmp/work".into()),
            session: SessionId::new("s-1"),
            owner_session: Some(SessionId::new("root-1")),
            request: AskRequest::Permission(PermissionRequest {
                id: "perm-1".into(),
                session: SessionId::new("s-1"),
                action: "bash".into(),
                resources: vec!["ls".into()],
                message: Some("run ls".into()),
                diff: None,
            }),
            auto_countdown: Some(9),
            created_ms: 42,
        }
    }

    #[test]
    fn pending_ask_snapshot_and_lifecycle_frames_carry_auto_allow_contract_only() {
        let record = permission_ask();
        let policy = AutoAllowPolicy::default();
        let snapshot = asks_payload(std::slice::from_ref(&record), &policy);
        assert_eq!(snapshot["asks"][0]["id"], "perm-1");
        assert_eq!(snapshot["asks"][0]["kind"], "permission");
        assert_eq!(snapshot["asks"][0]["session"], "s-1");
        assert_eq!(snapshot["asks"][0]["owner_session"], "root-1");
        assert_eq!(snapshot["asks"][0]["auto_countdown"], 9);
        assert_eq!(snapshot["asks"][0]["request"]["action"], "bash");
        assert!(snapshot["auto_allow"].get("enabled").is_some());
        // The ask contract carries only the explicit allowed ask fields; no
        // prompt/transcript bodies or run-private fields leak into it.
        let text = snapshot.to_string();
        let ask = snapshot["asks"][0].as_object().expect("ask object");
        let allowed = [
            "id",
            "kind",
            "harness",
            "directory",
            "session",
            "owner_session",
            "request",
            "auto_countdown",
            "created_ms",
        ];
        for key in ask.keys() {
            assert!(
                allowed.contains(&key.as_str()),
                "unexpected ask field {key}"
            );
        }
        assert!(!text.contains("\"prompt\""));
        assert!(!text.contains("\"result\""));
        assert!(!text.contains("run_prompt"));

        let asked = ask_event_frame(&AskEvent::Asked(record.clone()));
        assert_eq!(asked["event"], "ask");
        assert_eq!(asked["action"], "asked");
        assert_eq!(asked["ask"]["auto_countdown"], 9);

        let resolution = AskResolution {
            id: "perm-1".into(),
            kind: AskKind::Permission,
            harness: HarnessId::new("opencode"),
            directory: Some("/tmp/work".into()),
            session: SessionId::new("s-1"),
            owner_session: Some(SessionId::new("root-1")),
            outcome: AskOutcome::Permission(PermissionDecision::Once),
            resolved_by: AskResolvedBy::AutoAllow,
            auto_answered: true,
        };
        let updated = ask_event_frame(&AskEvent::Updated(AskRecord {
            auto_countdown: Some(4),
            ..record.clone()
        }));
        assert_eq!(updated["action"], "updated");
        assert_eq!(updated["ask"]["auto_countdown"], 4);
        let failed = ask_event_frame(&AskEvent::ReplyFailed(AskFailure {
            ask: record.clone(),
            auto_attempt: true,
            error: "auto reply failed".into(),
        }));
        assert_eq!(failed["action"], "reply-failed");
        assert_eq!(failed["failure"]["ask"]["id"], "perm-1");
        assert_eq!(failed["failure"]["auto_attempt"], true);
        assert_eq!(failed["failure"]["error"], "auto reply failed");
        let resolved = ask_event_frame(&AskEvent::Resolved(resolution));
        assert_eq!(resolved["action"], "resolved");
        assert_eq!(resolved["resolution"]["auto_answered"], true);
        assert_eq!(resolved["resolution"]["resolved_by"], "auto_allow");
        assert_eq!(resolved["resolution"]["outcome"]["decision"], "once");
    }

    #[test]
    fn question_ask_serialization_keeps_form_fields_without_answers() {
        let request = FormRequest {
            id: "form-1".into(),
            session: SessionId::new("s-2"),
            title: "Proceed?".into(),
            fields: vec![FormField {
                id: "target".into(),
                title: "Target".into(),
                kind: FormFieldKind::Text,
                required: true,
                options: vec![],
            }],
        };
        let record = AskRecord {
            id: "form-1".into(),
            kind: AskKind::Question,
            harness: HarnessId::new("opencode"),
            directory: None,
            session: SessionId::new("s-2"),
            owner_session: None,
            request: AskRequest::Question(request),
            auto_countdown: None,
            created_ms: 1,
        };
        let value = ask_record_json(&record);
        assert_eq!(value["kind"], "question");
        assert_eq!(value["request"]["title"], "Proceed?");
        assert_eq!(value["request"]["fields"][0]["id"], "target");
        assert!(value["auto_countdown"].is_null());
        let answers: BTreeMap<String, Value> = BTreeMap::new();
        let answer = FormAnswer { values: answers };
        let outcome = ask_resolution_json(&AskResolution {
            id: "form-1".into(),
            kind: AskKind::Question,
            harness: HarnessId::new("opencode"),
            directory: None,
            session: SessionId::new("s-2"),
            owner_session: None,
            outcome: AskOutcome::Question {
                answer: Some(answer),
                summary: Some("answered".into()),
            },
            resolved_by: AskResolvedBy::Runtime,
            auto_answered: false,
        });
        assert_eq!(outcome["outcome"]["kind"], "question");
        assert_eq!(outcome["outcome"]["summary"], "answered");
        assert!(!outcome["auto_answered"].as_bool().unwrap());
    }
}

#[cfg(test)]
mod message_frame_tests {
    use super::*;
    use crate::harness::{MessageRole, MessageSnapshot, SessionId, TokenUsage};

    /// The live `message` frame and the `harness transcript` answer describe a
    /// message the same way: same `info` object, one builder (`bridge`). A
    /// live turn's provider, model, effort, tokens and cost must therefore be
    /// readable without refetching the transcript, and a frame that only
    /// carried `id`/`role` left the GUI's context readout and effort stale.
    #[test]
    fn a_live_message_frame_carries_the_full_info_object() {
        let message = MessageSnapshot {
            id: "msg-1".into(),
            session: SessionId::new("s-1"),
            role: MessageRole::Assistant,
            created_ms: 5,
            completed_ms: Some(9),
            provider: Some("openai".into()),
            model: Some("gpt-5.2".into()),
            variant: Some("high".into()),
            error: None,
            tokens: Some(TokenUsage {
                input: 120,
                output: 30,
                reasoning: 10,
                cache_read: 5,
                cache_write: 0,
            }),
            cost_micros: Some(500),
        };
        let frame = harness_event_frame(
            &HarnessId::new("opencode"),
            &HarnessEvent::MessageSnapshot {
                message: message.clone(),
            },
        );
        assert_eq!(frame["event"], "harness-event");
        assert_eq!(frame["type"], "message");
        assert_eq!(frame["session"], "s-1");
        let data = &frame["data"];
        assert_eq!(data["id"], "msg-1");
        assert_eq!(data["role"], "assistant");
        assert_eq!(data["providerID"], "openai");
        assert_eq!(data["modelID"], "gpt-5.2");
        assert_eq!(data["variant"], "high");
        assert_eq!(data["tokens"]["input"], 120);
        assert_eq!(data["tokens"]["cache"]["read"], 5);
        assert_eq!(data["time"]["created"], 5);
        assert_eq!(data["time"]["completed"], 9);
        assert_eq!(data["cost"], 0.0005);
    }

    /// A message with no effort tier or tokens omits those keys rather than
    /// inventing empty values a client would read as a real pick or a zero
    /// token count.
    #[test]
    fn an_absent_effort_and_tokens_are_omitted_from_the_frame() {
        let message = MessageSnapshot {
            id: "msg-2".into(),
            session: SessionId::new("s-1"),
            role: MessageRole::User,
            created_ms: 1,
            completed_ms: None,
            provider: None,
            model: None,
            variant: None,
            error: None,
            tokens: None,
            cost_micros: None,
        };
        let frame = harness_event_frame(
            &HarnessId::new("opencode"),
            &HarnessEvent::MessageSnapshot { message },
        );
        let data = &frame["data"];
        assert!(data.get("variant").is_none(), "no invented effort tier");
        assert!(data.get("tokens").is_none(), "no invented token count");
        assert_eq!(data["role"], "user");
    }
}
