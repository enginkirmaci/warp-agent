//! Typed read/query payloads and mapping helpers for `warp-agent-cli`.
//!
//! The door already emits stable protocol-4 shapes. This module turns those
//! payloads into serializable types the CLI can print as one JSON document and
//! render as human output from the same values. Read helpers never start a host
//! or mutate state; they only shape data the CLI already received from a
//! passive door connection.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum transcript messages printed by `chat show`; the newest messages win
/// and the report says how many were omitted. Documented in docs/cli.md.
pub const MAX_CHAT_SHOW_MESSAGES: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunCounts {
    pub total: u64,
    pub active: u64,
    pub queued: u64,
    pub running: u64,
    pub waiting: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub interrupted: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceSession {
    pub id: String,
    pub title: String,
    pub harness: String,
    pub running: bool,
    pub ownership: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceView {
    pub path: String,
    pub name: String,
    pub general: bool,
    pub connected: bool,
    pub running: u64,
    pub sessions: Vec<WorkspaceSession>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessRow {
    pub id: String,
    pub label: String,
    pub connection: String,
    pub enabled: bool,
    pub available: bool,
    pub state: String,
    pub executable: String,
    pub capabilities: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct DoorStatus {
    workspaces: Vec<WorkspaceView>,
    harnesses: Vec<HarnessRow>,
    gui_attached: bool,
    pid: Option<u64>,
    runs: RunCounts,
    run_summary: RunCounts,
}

/// One `status` document: the door status fields plus the protocol/endpoint
/// facts the CLI knows from its own protocol-4 connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusReport {
    pub protocol: u32,
    pub endpoint: String,
    pub gui_attached: bool,
    pub pid: Option<u64>,
    pub workspaces: Vec<WorkspaceView>,
    pub harnesses: Vec<HarnessRow>,
    pub runs: RunCounts,
    pub run_summary: RunCounts,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCatalogEntry {
    pub key: String,
    pub harness: String,
    pub variants: Vec<String>,
    pub context_limit: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessOption {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsReport {
    pub models: Vec<String>,
    pub catalog: Vec<ModelCatalogEntry>,
    pub harnesses: Vec<HarnessOption>,
}

/// One compact run summary. Prompt/transcripts/result are never present here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunSummary {
    pub run: String,
    pub state: String,
    pub owner: String,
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunsReport {
    pub runs: Vec<RunSummary>,
}

/// One durable run snapshot (`runs show`): includes the completed result/error
/// but never the prompt or transcript.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunSnapshot {
    pub run: String,
    pub state: String,
    pub owner: String,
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacesReport {
    pub workspaces: Vec<WorkspaceView>,
}

/// One runtime-owned chat/session row for `chat list`/`chat show`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatEntry {
    pub id: String,
    pub session: String,
    pub session_id: String,
    pub title: String,
    pub harness: String,
    pub workspace: Option<String>,
    pub directory: Option<String>,
    pub running: bool,
    pub ownership: String,
    pub parent: Option<String>,
    pub updated_ms: i64,
    pub created_ms: i64,
    pub origin: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatsReport {
    /// The advisory `chats` view (runtime-owned only).
    pub chats: Vec<ChatEntry>,
    /// Door-shaped alias carrying the same runtime-owned rows.
    pub sessions: Vec<ChatEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionRow {
    #[serde(default)]
    id: Value,
    session: String,
    session_id: String,
    title: String,
    harness: String,
    running: bool,
    ownership: String,
    parent: Option<String>,
    directory: Option<String>,
    updated_ms: i64,
    created_ms: i64,
    origin: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionsResponse {
    sessions: Vec<SessionRow>,
}

/// Door-shaped transcript result after the CLI's output bound is applied. The
/// bound applies after the transcript was fetched from the door; it does not
/// limit how much the connected host/harness reads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptView {
    pub messages: Vec<Value>,
    pub message_count: usize,
    pub truncated: bool,
}

/// One `chat show` document: session metadata, bounded messages and the
/// door-shaped transcript object. Explicit `chat show` is the only read command
/// that returns transcript bodies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatShowReport {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub harness: String,
    pub workspace: Option<String>,
    pub directory: Option<String>,
    pub running: bool,
    pub ownership: String,
    pub parent: Option<String>,
    pub updated_ms: i64,
    pub created_ms: i64,
    pub origin: Option<String>,
    pub session: ChatEntry,
    pub messages: Vec<Value>,
    /// Bounded transcript view with the same messages array as `messages`.
    pub transcript: TranscriptView,
    pub message_count: usize,
    pub shown_messages: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessesReport {
    pub harnesses: Vec<HarnessRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthView {
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarnessHealthView {
    pub id: String,
    pub label: String,
    pub connection: String,
    pub enabled: bool,
    pub available: bool,
    pub state: String,
    pub detail: Option<String>,
    pub executable: String,
    pub capabilities: Value,
    pub health: HealthView,
    pub metadata: HarnessRow,
}

/// Build a status report from the door `status` payload.
pub fn status_report(port: u16, door_value: Value) -> Result<StatusReport, String> {
    let status: DoorStatus =
        serde_json::from_value(door_value).map_err(|error| format!("status payload: {error}"))?;
    let run_summary = if status.run_summary.total == 0 && status.runs.total != 0 {
        status.runs.clone()
    } else {
        status.run_summary
    };
    Ok(StatusReport {
        protocol: warpui_kit_platform::door::PROTOCOL,
        endpoint: format!("127.0.0.1:{port}"),
        gui_attached: status.gui_attached,
        pid: status.pid,
        workspaces: status.workspaces,
        harnesses: status.harnesses,
        runs: status.runs,
        run_summary,
    })
}

pub fn models_report(door_value: Value) -> Result<ModelsReport, String> {
    serde_json::from_value(door_value).map_err(|error| format!("models payload: {error}"))
}

pub fn runs_report(door_value: Value) -> Result<RunsReport, String> {
    serde_json::from_value(door_value).map_err(|error| format!("runs payload: {error}"))
}

pub fn run_snapshot_report(door_value: Value) -> Result<RunSnapshot, String> {
    serde_json::from_value(door_value).map_err(|error| format!("run snapshot payload: {error}"))
}

pub fn workspaces_report(status: &StatusReport) -> WorkspacesReport {
    WorkspacesReport {
        workspaces: status.workspaces.clone(),
    }
}

fn normalize_session_row(row: SessionRow) -> ChatEntry {
    let frame_id = row.id.as_str().unwrap_or_default().to_string();
    let session_id = if !row.session.is_empty() {
        row.session.clone()
    } else if !row.session_id.is_empty() {
        row.session_id.clone()
    } else {
        frame_id
    };
    ChatEntry {
        id: session_id.clone(),
        session: session_id.clone(),
        session_id,
        title: row.title,
        harness: row.harness,
        workspace: row.directory.clone(),
        directory: row.directory,
        running: row.running,
        ownership: row.ownership,
        parent: row.parent,
        updated_ms: row.updated_ms,
        created_ms: row.created_ms,
        origin: row.origin,
    }
}

/// Map the door `harness sessions` payload to runtime-owned chats only.
/// External/unmanaged sessions are dropped; the door has already removed
/// hidden background sessions.
pub fn chats_report(door_value: Value) -> Result<ChatsReport, String> {
    let response: SessionsResponse =
        serde_json::from_value(door_value).map_err(|error| format!("sessions payload: {error}"))?;
    let chats: Vec<ChatEntry> = response
        .sessions
        .into_iter()
        .map(normalize_session_row)
        .filter(|entry| entry.ownership == "runtime")
        .collect();
    Ok(ChatsReport {
        sessions: chats.clone(),
        chats,
    })
}

/// Parse one `harness session` answer into chat metadata.
pub fn session_report(door_value: Value) -> Result<ChatEntry, String> {
    let row: SessionRow =
        serde_json::from_value(door_value).map_err(|error| format!("session payload: {error}"))?;
    Ok(normalize_session_row(row))
}

/// Build the bounded `chat show` document from session metadata and the door
/// `harness transcript` payload.
pub fn chat_show_report(session: ChatEntry, transcript: Value) -> Result<ChatShowReport, String> {
    let messages = if let Some(messages) = transcript.get("messages").and_then(Value::as_array) {
        messages.clone()
    } else if let Some(messages) = transcript.as_array() {
        messages.clone()
    } else {
        return Err("harness transcript payload is missing messages".into());
    };
    let message_count = messages.len();
    let truncated = message_count > MAX_CHAT_SHOW_MESSAGES;
    let bounded: Vec<Value> = if truncated {
        messages[message_count - MAX_CHAT_SHOW_MESSAGES..].to_vec()
    } else {
        messages
    };
    let shown_messages = bounded.len();
    let transcript = TranscriptView {
        messages: bounded.clone(),
        message_count,
        truncated,
    };
    Ok(ChatShowReport {
        id: session.id.clone(),
        session_id: session.session_id.clone(),
        title: session.title.clone(),
        harness: session.harness.clone(),
        workspace: session.workspace.clone(),
        directory: session.directory.clone(),
        running: session.running,
        ownership: session.ownership.clone(),
        parent: session.parent.clone(),
        updated_ms: session.updated_ms,
        created_ms: session.created_ms,
        origin: session.origin.clone(),
        session,
        messages: bounded,
        transcript,
        message_count,
        shown_messages,
        truncated,
    })
}

pub fn harnesses_report(door_value: Value) -> Result<HarnessesReport, String> {
    serde_json::from_value(door_value).map_err(|error| format!("harnesses payload: {error}"))
}

pub fn harness_health_report(
    id: &str,
    health_value: Value,
    metadata_value: Value,
) -> Result<HarnessHealthView, String> {
    let health: HealthView = serde_json::from_value(health_value)
        .map_err(|error| format!("harness health payload: {error}"))?;
    let harnesses = harnesses_report(metadata_value)?;
    let row = harnesses
        .harnesses
        .into_iter()
        .find(|row| row.id == id)
        .ok_or_else(|| format!("unknown: harness {id}"))?;
    Ok(HarnessHealthView {
        id: row.id.clone(),
        label: row.label.clone(),
        connection: row.connection.clone(),
        enabled: row.enabled,
        available: row.available,
        state: health.state.clone(),
        detail: health.detail.clone(),
        executable: row.executable.clone(),
        capabilities: row.capabilities.clone(),
        health,
        metadata: row,
    })
}
