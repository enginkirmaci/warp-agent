//! Shared vocabulary for the harness interface.
//!
//! These are the app-level types the store, the UI and the door speak: harness
//! ids, capabilities, sessions, prompts, approvals and the typed event stream.
//! The net thread routes every managed harness through these types; only the
//! store-facing control answers still use their app-level request vocabulary.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Stable wire id of a harness (`opencode`, `opencode-v2`, `dsh`).
///
/// The registry, not a fixed enum, is the list of ids that exist; a string
/// keeps a descriptor entry the only thing a new harness needs.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HarnessId(String);

impl HarnessId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The registry's display name for this id.
    pub fn label(&self) -> &'static str {
        super::registry().label_for(self)
    }

    /// The registry's display name for this id (the picker label).
    pub fn option_label(&self) -> &'static str {
        self.label()
    }

    /// Every registered id, in registry order.
    pub fn all() -> Vec<Self> {
        super::registry()
            .iter()
            .map(|descriptor| descriptor.id.clone())
            .collect()
    }

    /// Strict wire parse: an unknown id is a client bug, not something to
    /// silently route to the default harness.
    pub fn from_wire(wire: &str) -> Option<Self> {
        super::registry()
            .resolve(wire)
            .ok()
            .map(|descriptor| descriptor.id.clone())
    }
}

impl Default for HarnessId {
    fn default() -> Self {
        super::registry().default_id()
    }
}

impl fmt::Display for HarnessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for HarnessId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for HarnessId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// A typed failure from a harness operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarnessError {
    /// The id is not in the registry.
    UnknownHarness(String),
    /// A descriptor with this id is already registered.
    DuplicateHarness(HarnessId),
    /// The host already owns an instance with this id.
    DuplicateInstance(HarnessId),
    /// The adapter does not implement this operation.
    Unsupported(&'static str),
    /// The adapter exists but cannot be reached right now.
    Unavailable(String),
    /// The harness is registered but disabled in settings.
    Disabled(HarnessId),
    /// The harness is alive but requires a human to finish an interactive
    /// login (the company opencode build's browser authentication page) before
    /// it can serve requests. Distinct from `Unavailable` so callers, status
    /// and the doctor can tell "log in" apart from "broken/not running".
    AuthRequired(String),
    /// Anything else the adapter wants to report.
    Failed(String),
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownHarness(id) => write!(f, "unknown harness: {id}"),
            Self::DuplicateHarness(id) => write!(f, "duplicate harness: {id}"),
            Self::DuplicateInstance(id) => write!(f, "duplicate harness instance: {id}"),
            Self::Unsupported(operation) => {
                write!(f, "unsupported harness operation: {operation}")
            }
            Self::Unavailable(reason) => write!(f, "harness unavailable: {reason}"),
            Self::Disabled(id) => write!(f, "harness disabled: {id}"),
            Self::AuthRequired(reason) => write!(f, "auth-required: {reason}"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for HarnessError {}

/// How the app reaches a harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionKind {
    /// The app spawns and owns the process (opencode v1, dsh).
    Managed,
    /// The app attaches to a service someone else runs (opencode v2).
    Attached,
}

/// How many instances a harness has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceScope {
    /// One instance for the whole app (dsh, opencode v2).
    App,
    /// One instance per workspace folder (opencode v1).
    Workspace,
}

/// What an adapter can do, as data.
///
/// The UI and the door render or enable from this descriptor; it is not a user
/// switch, and an adapter that lacks a feature returns [`HarnessError::Unsupported`]
/// from the corresponding method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessCapabilities {
    pub commands: bool,
    pub skills: bool,
    pub skill_activation: bool,
    /// The harness asks multi-field structured forms (opencode v2).
    pub forms: bool,
    /// The harness asks single-choice or free-text questions (opencode v1 and
    /// dsh); they travel as a one-field form and are answered through the form
    /// reply operation.
    pub questions: bool,
    pub permissions: bool,
    pub diffs: bool,
    pub subagents: bool,
    pub inbox: bool,
    pub revert: bool,
    pub shell: bool,
    pub background_sessions: bool,
    pub mcp_read: bool,
    /// The add/connect/disconnect/remove surface. opencode v1's existing
    /// per-workspace MCP toggle stays an app-level control until the contract
    /// ticket.
    pub mcp_management: bool,
    pub compaction: bool,
    pub fork: bool,
    pub multi_location: bool,
}

impl HarnessCapabilities {
    pub const NONE: Self = Self {
        commands: false,
        skills: false,
        skill_activation: false,
        forms: false,
        questions: false,
        permissions: false,
        diffs: false,
        subagents: false,
        inbox: false,
        revert: false,
        shell: false,
        background_sessions: false,
        mcp_read: false,
        mcp_management: false,
        compaction: false,
        fork: false,
        multi_location: false,
    };

    /// opencode v1 keeps the app's existing feature set.
    pub const OPENCODE_V1: Self = Self {
        commands: true,
        skills: true,
        skill_activation: false,
        forms: false,
        questions: true,
        permissions: true,
        diffs: true,
        subagents: true,
        inbox: false,
        revert: false,
        shell: false,
        background_sessions: false,
        mcp_read: true,
        mcp_management: false,
        compaction: true,
        fork: false,
        multi_location: false,
    };

    /// opencode v2 adds forms, the shared-service lifecycle and its own surfaces.
    pub const OPENCODE_V2: Self = Self {
        commands: true,
        skills: true,
        skill_activation: true,
        forms: true,
        questions: false,
        permissions: true,
        diffs: true,
        subagents: true,
        inbox: true,
        revert: true,
        shell: true,
        background_sessions: true,
        mcp_read: true,
        mcp_management: true,
        compaction: true,
        fork: true,
        multi_location: true,
    };

    /// dsh keeps the app's existing feature set, minus opencode-only surfaces.
    pub const DSH: Self = Self {
        commands: true,
        skills: true,
        skill_activation: false,
        forms: false,
        questions: true,
        permissions: true,
        diffs: true,
        subagents: true,
        inbox: false,
        revert: false,
        shell: false,
        background_sessions: false,
        mcp_read: false,
        mcp_management: false,
        compaction: true,
        fork: false,
        multi_location: false,
    };
}

/// Per-instance construction input: the configured executable and, for a
/// per-workspace harness, the folder it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessConfig {
    pub executable: String,
    /// The folder this instance serves, when the harness is per-workspace.
    pub directory: Option<PathBuf>,
    /// When set, `start` attaches to this verified existing managed child
    /// instead of spawning a new process.
    pub reattach: Option<HarnessReattach>,
}

impl HarnessConfig {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            directory: None,
            reattach: None,
        }
    }
}

/// The verified identity of one managed harness child, captured from the
/// actual executing process (not merely the configured executable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedChildIdentity {
    pub pid: u32,
    /// OS process start time (`/proc/<pid>/stat` field 22 on Linux); a pid
    /// alone is not identity because it can be reused.
    pub start_time: u64,
    /// Exact argv including the actual runtime/script after a shell shim exec.
    pub argv: Vec<String>,
    /// Resolved executable path when the OS exposes it.
    #[serde(default)]
    pub executable: Option<String>,
    /// Resolved working directory when the OS exposes it; used to verify a
    /// workspace child's directory association.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Endpoint/auth material and identity needed to reattach an adopted managed
/// child without spawning. Debug redacts the launch credential.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessReattach {
    /// Loopback base URL of the already-running child.
    pub base_url: String,
    /// Launch credential (dsh token); None for unauthenticated v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub identity: ManagedChildIdentity,
}

impl std::fmt::Debug for HarnessReattach {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HarnessReattach")
            .field("base_url", &self.base_url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("identity", &self.identity)
            .finish()
    }
}

/// One private durable managed-child record in `runtime.json`. The endpoint
/// and launch credential are private data and are redacted from Debug.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedChildRecord {
    pub harness: HarnessId,
    /// The instance scope key (workspace folder for per-workspace harnesses,
    /// None for an app-wide harness like dsh).
    #[serde(default)]
    pub directory: Option<PathBuf>,
    pub reattach: HarnessReattach,
}

impl std::fmt::Debug for ManagedChildRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManagedChildRecord")
            .field("harness", &self.harness)
            .field("directory", &self.directory)
            .field("reattach", &self.reattach)
            .finish()
    }
}

/// What "up" means for one managed child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Poll `/global/health` until it answers.
    HttpHealth,
    /// Wait for the launch credential the process prints on stdout.
    LaunchCredential,
}

/// How one managed harness's child process is launched.
///
/// This is descriptor data, not a branch: the net thread and the adapters ask
/// the registry for it, so neither has to name a harness to know how its
/// process starts. An attached harness has no launch spec at all.
#[derive(Clone, Copy, Debug)]
pub struct LaunchSpec {
    /// Program arguments for a given port.
    pub args: fn(u16) -> Vec<String>,
    /// Environment additions for the child.
    pub env: fn() -> Vec<(&'static str, &'static str)>,
    /// What "up" means for this child.
    pub readiness: Readiness,
    /// Longest wait for readiness.
    pub timeout: Duration,
    /// Extra wait allowed while the child is alive and either its endpoint
    /// reports an interactive login is pending or its output asks for one.
    /// Zero means the plain readiness `timeout` is the whole budget.
    pub auth_timeout: Duration,
    /// Parser for a launch credential printed on stdout (dsh's token).
    pub capture_line: Option<fn(&str) -> Option<String>>,
    /// Failure sentence when readiness times out.
    pub timeout_message: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthState {
    Ready,
    Starting,
    /// Alive but waiting for a human to finish an interactive login.
    AuthRequired,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessHealth {
    pub state: HealthState,
    pub detail: Option<String>,
}

impl HarnessHealth {
    pub fn ready() -> Self {
        Self {
            state: HealthState::Ready,
            detail: None,
        }
    }

    pub fn starting(detail: impl Into<String>) -> Self {
        Self {
            state: HealthState::Starting,
            detail: Some(detail.into()),
        }
    }

    pub fn auth_required(detail: impl Into<String>) -> Self {
        Self {
            state: HealthState::AuthRequired,
            detail: Some(detail.into()),
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            state: HealthState::Unavailable,
            detail: Some(detail.into()),
        }
    }
}

/// The running state of one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Busy,
    Retry,
}

/// The author of one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
}

impl MessageRole {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// Token totals one message reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: i64,
    pub output: i64,
    pub reasoning: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// A full message snapshot; adapters send the whole message, not a delta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSnapshot {
    pub id: String,
    pub session: SessionId,
    pub role: MessageRole,
    pub created_ms: i64,
    pub completed_ms: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The effort tier the backend reports for this assistant message (`high`,
    /// `max`, …). History carries it so a chat reopened from its transcript
    /// restores the effort it last ran on; absent when the model has no tiers
    /// or the backend reports none.
    pub variant: Option<String>,
    pub error: Option<String>,
    pub tokens: Option<TokenUsage>,
    /// Cost in millionths of a currency unit; `None` when unknown.
    pub cost_micros: Option<i64>,
}

/// One tool call's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolState {
    Pending,
    Running,
    Completed { output: String },
    Failed { message: String },
}

impl ToolState {
    /// This state's status word, the payload dropped.
    pub fn status(&self) -> ToolStatus {
        match self {
            Self::Pending => ToolStatus::Pending,
            Self::Running => ToolStatus::Running,
            Self::Completed { .. } => ToolStatus::Completed,
            Self::Failed { .. } => ToolStatus::Failed,
        }
    }
}

/// A tool call's status word, typed.
///
/// The wire spells four words ("pending", "running", "completed", "error"),
/// and the app's transcript used to carry the raw string: a caller comparing
/// it to `"running"` to decide the spinner silently lost that decision the day
/// a harness spelled it `"in_progress"`. The enum is the one place the
/// vocabulary lives; [`ToolStatus::as_wire`] is the single serializer and
/// [`ToolStatus::from_wire`] the single parser, so an unknown harness word has
/// exactly one landing place instead of a silent default in each consumer.
///
/// The two spellings are deliberate: [`ToolStatus::as_wire`] is a contract with
/// other apps, while [`ToolStatus::as_word`] is the word a person reads, because
/// a tool row is prose and "completed" is a wire word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
}

impl ToolStatus {
    /// The word the app's transcript JSON and the harness wire use.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "error",
        }
    }

    /// The word a person reads in the transcript. `as_wire` stays the machine
    /// spelling on the wire: a tool row is prose, and "completed" is a wire word.
    pub fn as_word(self) -> &'static str {
        match self {
            Self::Pending => "waiting",
            Self::Running => "running",
            Self::Completed => "done",
            Self::Failed => "failed",
        }
    }

    /// Read one status word. An unrecognized spelling is `Pending`: it is the
    /// only answer that cannot invent a spinner or an error for a tool the
    /// harness has not described yet.
    pub fn from_wire(word: &str) -> Self {
        match word {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "error" | "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

impl std::fmt::Display for ToolStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// One tool call carried by a part snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSnapshot {
    pub name: String,
    pub state: ToolState,
    pub input: Option<serde_json::Value>,
    pub title: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

/// A task list entry's status word, typed.
///
/// The carriers all speak the same vocabulary: opencode v1 and v2 emit
/// `pending`/`in_progress`/`completed`/`cancelled` (opencode's own todo
/// schema, which it spells with `cancelled`), dsh emits
/// `pending`/`in_progress`/`completed`, and the dsh bridge passes the list
/// through verbatim. The app's transcript used to carry the raw string: a
/// consumer comparing it to `"in_progress"` to decide the spinner silently
/// lost that decision the day a harness spelled it `"running"`. This enum is
/// the one place the vocabulary lives; [`TaskStatus::as_wire`] is the single
/// serializer and [`TaskStatus::from_wire`] the single parser, so an unknown
/// harness word has exactly one landing place instead of a silent default in
/// each consumer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TaskStatus {
    /// The word the app's transcript JSON and both harness wires use.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Read one status word. An unrecognized spelling is `Pending`: it is the
    /// only answer that cannot invent progress or a cancellation for a task
    /// the harness has not described.
    ///
    /// `"running"` is accepted as progress too: it is the spelling the app's
    /// own tool vocabulary uses for the same idea, and a harness that reaches
    /// for it must not lose the spinner.
    pub fn from_wire(word: &str) -> Self {
        match word {
            "in_progress" | "running" => Self::InProgress,
            "completed" => Self::Completed,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Pending,
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// One item of a harness's task list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Todo {
    pub content: String,
    pub status: TaskStatus,
    /// The harness's own priority word, passed through verbatim.
    pub priority: Option<String>,
}

/// One file/image part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSnapshot {
    pub url: String,
    pub filename: String,
}

/// A part's payload; the variant says which fields exist.
#[derive(Clone, Debug, PartialEq)]
pub enum PartPayload {
    Text(String),
    Reasoning(String),
    Tool(ToolSnapshot),
    StepStart,
    StepFinish,
    File(FileSnapshot),
}

impl PartPayload {
    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Reasoning(_) => "reasoning",
            Self::Tool(_) => "tool",
            Self::StepStart => "step-start",
            Self::StepFinish => "step-finish",
            Self::File(_) => "file",
        }
    }
}

/// A full part snapshot; the v2 adapter accumulates deltas into this shape.
#[derive(Clone, Debug, PartialEq)]
pub struct PartSnapshot {
    pub id: String,
    pub session: SessionId,
    pub message_id: String,
    pub payload: PartPayload,
}

/// One part of a stored message: its id plus its payload.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryPart {
    pub id: String,
    pub payload: PartPayload,
}

/// One stored message from a session's history, in the same typed shape the
/// live stream uses; the adapter reads it from its protocol, the store rebuilds
/// its transcript from it.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryMessage {
    pub message: MessageSnapshot,
    pub parts: Vec<HistoryPart>,
}

/// The prompt texts a turn observation should look for in a session's stored
/// transcript: the run's original prompt plus any recovery continuation text
/// the runtime may have sent for that run. The adapter matches a user message
/// against these candidates; it does not know which one is a recovery prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnObservationRequest {
    pub prompt_texts: Vec<String>,
    /// Wall-clock millisecond timestamp when the run's prompt was submitted.
    /// Adapters may use it only as a fallback when stored user text is
    /// rewritten by the server (for example an expanded slash command) and
    /// never matches `prompt_texts`, and only for user messages created at or
    /// after this time.
    pub since_ms: Option<i64>,
}

impl TurnObservationRequest {
    pub fn new(prompt_texts: Vec<String>) -> Self {
        Self {
            prompt_texts,
            since_ms: None,
        }
    }

    pub fn with_since_ms(mut self, since_ms: i64) -> Self {
        self.since_ms = Some(since_ms);
        self
    }
}

/// Adapter-neutral evidence about one session's current turn, returned by
/// [`crate::harness::Harness::observe_turn`]. The runtime owns the recovery
/// decision; adapters only report what their backend can prove. `cursor` is
/// the last transcript message id the adapter saw when it supplied one.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnObservation {
    /// A terminal assistant response for the run's prompt exists.
    Completed {
        result: String,
        cursor: Option<String>,
    },
    /// The session's turn is still running/attached and must be followed.
    Active { cursor: Option<String> },
    /// The session is blocked on pending harness asks.
    Waiting {
        permissions: Vec<PermissionRequest>,
        questions: Vec<FormRequest>,
        cursor: Option<String>,
    },
    /// The session is idle and the run's recorded prompt is in its transcript.
    IdleWithPrompt { cursor: Option<String> },
    /// The adapter can prove the prompt never reached the session.
    NeverAccepted,
    /// The session does not exist on the harness anymore.
    MissingSession,
    /// The adapter cannot establish a safe outcome or activity state.
    Indeterminate { reason: String },
}

impl TurnObservation {
    pub fn completed(result: impl Into<String>) -> Self {
        Self::Completed {
            result: result.into(),
            cursor: None,
        }
    }

    pub fn active() -> Self {
        Self::Active { cursor: None }
    }

    pub fn waiting(permissions: Vec<PermissionRequest>, questions: Vec<FormRequest>) -> Self {
        Self::Waiting {
            permissions,
            questions,
            cursor: None,
        }
    }

    pub fn idle_with_prompt() -> Self {
        Self::IdleWithPrompt { cursor: None }
    }

    pub fn never_accepted() -> Self {
        Self::NeverAccepted
    }

    pub fn missing_session() -> Self {
        Self::MissingSession
    }

    pub fn indeterminate(reason: impl Into<String>) -> Self {
        Self::Indeterminate {
            reason: reason.into(),
        }
    }

    pub fn cursor(&self) -> Option<&str> {
        match self {
            Self::Completed { cursor, .. }
            | Self::Active { cursor }
            | Self::Waiting { cursor, .. }
            | Self::IdleWithPrompt { cursor } => cursor.as_deref(),
            Self::NeverAccepted | Self::MissingSession | Self::Indeterminate { .. } => None,
        }
    }
}

/// What a harness instance reports on its event stream.
#[derive(Clone, Debug, PartialEq)]
pub enum HarnessEvent {
    Connected,
    /// The event stream dropped and the adapter is retrying at this attempt.
    Reconnecting {
        attempt: u32,
    },
    Disconnected {
        reason: Option<String>,
    },
    /// The managed child process exited on its own (never a user stop).
    Exited,
    Health(HarnessHealth),
    /// A session was created; the parent establishes subagent lineage.
    SessionCreated {
        session: SessionId,
        title: Option<String>,
        parent: Option<SessionId>,
        agent: Option<String>,
    },
    /// A session's title or agent moved.
    SessionChanged {
        session: SessionId,
        title: Option<String>,
        /// The parent when the update carries it; `None` leaves the known
        /// lineage in place.
        parent: Option<SessionId>,
        agent: Option<String>,
    },
    /// A session was deleted.
    SessionDeleted {
        session: SessionId,
    },
    /// The session started, retried or went idle.
    SessionStatus {
        session: SessionId,
        state: SessionState,
    },
    /// A full message snapshot.
    MessageSnapshot {
        message: MessageSnapshot,
    },
    /// A full part snapshot (text, reasoning, tool, step or file).
    PartSnapshot {
        part: PartSnapshot,
    },
    /// A part disappeared from a message.
    PartRemoved {
        session: SessionId,
        part_id: String,
    },
    /// The session's todo list changed.
    Todos {
        session: SessionId,
        todos: Vec<Todo>,
    },
    /// An approval request.
    PermissionAsked {
        request: PermissionRequest,
    },
    /// An approval was answered, possibly elsewhere.
    PermissionReplied {
        session: Option<SessionId>,
        request: String,
        decision: PermissionDecision,
    },
    /// A structured question or form.
    QuestionAsked {
        request: FormRequest,
    },
    /// A question or form was answered, possibly elsewhere.
    QuestionResolved {
        session: Option<SessionId>,
        request: String,
        summary: Option<String>,
    },
    /// A command completed and produced a note for its chat.
    CommandOutput {
        session: SessionId,
        result: Result<String, String>,
    },
    /// The model catalog landed.
    ModelsLoaded {
        models: Vec<Model>,
    },
    /// The agent catalog landed.
    AgentsLoaded {
        agents: Vec<Agent>,
    },
    /// The command/skill catalog landed.
    CommandsLoaded {
        /// The workspace the catalog belongs to, for a per-workspace harness.
        directory: Option<PathBuf>,
        commands: Vec<Command>,
    },
    /// The skill catalog landed.
    SkillsLoaded {
        /// The workspace the catalog belongs to, for a per-workspace harness.
        directory: Option<PathBuf>,
        skills: Vec<Skill>,
    },
    /// A structured error; `session` is None for a server-level failure.
    Error {
        session: Option<SessionId>,
        message: String,
        retryable: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub key: String,
    pub provider: String,
    pub variants: Vec<String>,
    pub context_limit: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub name: String,
    pub mode: String,
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// Stable session id inside one harness.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SessionId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SessionId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub parent: Option<SessionId>,
    pub directory: Option<PathBuf>,
    pub updated_ms: i64,
    /// Creation time when the harness reports one; 0 when it does not.
    pub created_ms: i64,
    /// The Agent holds a live turn. A list row carries this so a subagent
    /// that started and finished inside one parent turn is still seen.
    pub running: bool,
    /// The harness says this session exists because a subagent owns it.
    pub origin: Option<SessionOrigin>,
}

/// Why a session exists, when the harness says so: the store's one word for
/// it, shared with the list rows it fills.
pub use crate::oc::SessionOrigin;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: Option<String>,
    pub agent: Option<String>,
    pub variant: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewSession {
    pub title: Option<String>,
    pub parent: Option<SessionId>,
    pub directory: Option<PathBuf>,
    pub choice: ModelChoice,
}

/// One file attached to a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub mime: String,
    pub bytes: std::sync::Arc<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub choice: ModelChoice,
    pub background: bool,
    /// Files sent with the prompt, in order.
    pub attachments: Vec<Attachment>,
    /// The server command/skill the text names, when the composer resolved
    /// one: the adapter sends it on the command route instead of a plain
    /// message.
    pub command: Option<CommandRun>,
    /// When set, names a harness skill by its **id** (`Skill.id` in `name`,
    /// user arguments in `text`) rather than a slash command. OpenCode v1
    /// expands it via `/session/{id}/command` (its command map already holds
    /// skill templates); OpenCode v2 attaches it on `/prompt` with
    /// `skills: [{id}]` so user arguments travel as prompt text and the turn
    /// leaves a normal user message in transcript and probes.
    pub skill: Option<CommandRun>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRun {
    pub name: String,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Once,
    Always,
    Reject,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: String,
    pub session: SessionId,
    pub action: String,
    pub resources: Vec<String>,
    pub message: Option<String>,
    pub diff: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormFieldKind {
    Text,
    Number,
    Integer,
    Boolean,
    Multiselect,
    External,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    pub id: String,
    pub title: String,
    pub kind: FormFieldKind,
    pub required: bool,
    pub options: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormRequest {
    pub id: String,
    pub session: SessionId,
    pub title: String,
    pub fields: Vec<FormField>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormAnswer {
    pub values: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub patch: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxKind {
    User,
    Synthetic,
    Compaction,
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxDelivery {
    Queue,
    Steer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxItem {
    pub id: String,
    pub session: SessionId,
    pub kind: InboxKind,
    pub delivery: InboxDelivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpStatus {
    Connected,
    Pending,
    Disabled,
    Failed,
    NeedsAuth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub status: McpStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpConfig {
    pub name: String,
    pub command: Option<String>,
    pub url: Option<String>,
    pub env: BTreeMap<String, String>,
}
