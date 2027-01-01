//! GUI-side protocol-4 client adapter for the CLI-owned Warp Agent runtime.
//!
//! `run()` attaches this adapter before building the store; there is no
//! in-process runtime or embedded door behind it.
//!
//! ## Threading and ownership
//!
//! [`ClientRuntime`] owns one dedicated OS thread with its own current-thread
//! tokio runtime. All endpoint-file reads, socket I/O, timeouts and reconnects
//! happen there, never on the GPUI thread and never on the runtime's own lane.
//! The adapter only **reads** the published endpoint files; it never binds the
//! door, writes endpoint/state files, launches a GUI, or spawns a harness/CLI
//! child.
//!
//! ## Seam
//!
//! * Commands go in through [`ClientSender`]. A request helper returns a
//!   [`ClientReply`] (exactly one blocking/async result, correlated with its
//!   wire request id internally). Requests are not re-sent automatically.
//! * Unsolicited pushes, `gui-call`/`focus` control pushes and connection-state
//!   changes emerge in wire order on one [`ClientEvent`] channel. Typed control
//!   events (`GuiCall`, `Focus`, `Shutdown`) occupy their position in that
//!   stream instead of the raw `Push` arm.
//! * [`ClientState`] names connecting/attached/disconnected/old-owner/
//!   auth-refused/timeout/shutdown/attach-refused. The adapter auto-retries
//!   transient connect/auth/timeout losses with the configured backoff while
//!   re-reading `ipc.port`/`ipc.token` each attempt; an old/unknown owner, a
//!   refused exclusive attach or an explicit `subscribe-closed` shutdown stops
//!   automatic retries until [`ClientSender::reconnect`] is called.
//!
//! The adapter never creates a session for an event, never auto-answers or
//! arms an ask, never uses `harness send_prompt` for a chat, and never re-sends
//! a pending prompt after reconnect. Those decisions stay with the store and
//! the runtime's durable run/idempotency path. Subscriptions are
//! per-connection: an automatic re-attach does not replay them, so the store's
//! reconciliation explicitly re-subscribes and fetches the initial snapshots.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
pub use warp_agent_core::door::PROTOCOL;
use warp_agent_core::paths::AppPaths;
use warp_agent_core::protocol::{APP, CMD_GUI_ATTACH, CMD_GUI_REPLY, EVENT_FOCUS, EVENT_GUI_CALL};
use warpui_kit_platform::door;

/// The protocol-4 endpoint directory used by the app (`~/.warp/agent`).
pub fn endpoint_dir() -> PathBuf {
    AppPaths::config_dir()
}

/// Timing for one connection attempt and its requests. Probes pass fast
/// clocks so retries and timeouts cost milliseconds rather than seconds.
///
/// The defaults are sized for a cold Windows machine on which the runtime's
/// first harness start (and its interactive login) can take tens of seconds:
/// a slow handshake or answer must not be mistaken for a dead door.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// One absolute deadline for the whole connect/auth welcome/protocol-4
    /// ping/`gui-attach` handshake attempt (each operation gets the remaining
    /// time; pushes before the ping answer cannot extend it).
    pub connect: Duration,
    /// One request/answer. A request that exceeds it fails **only that
    /// request**; the attached connection stays up. Calls that can trigger a
    /// cold harness start override it with one of the `*_CALL_TIMEOUT`
    /// budgets below.
    pub call: Duration,
    /// Backoff before retrying a transient connect/auth/timeout loss.
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(6),
            call: Duration::from_secs(30),
            retry: Duration::from_millis(250),
        }
    }
}

/// The budget for one call that can trigger a harness cold start. A Windows
/// machine whose opencode v1 waits for an interactive browser login can spend
/// tens of seconds before the first answer, so the generic [`Timing::call`]
/// (30 s) is not enough for the calls that are the first to wake a harness.
pub const COLD_START_CALL_TIMEOUT: Duration = Duration::from_secs(90);

/// The models/agents catalogue read. It is a cold-start call too: a v1 server
/// that has not started yet is started by this request (its normal start
/// deadline is 60 s, and an interactive login step adds its own grace).
pub const CATALOG_CALL_TIMEOUT: Duration = COLD_START_CALL_TIMEOUT;

/// `run-prompt` is a cold-start call: the runtime starts the harness before it
/// can admit the turn, so a cold first message must not time out.
pub const RUN_PROMPT_CALL_TIMEOUT: Duration = COLD_START_CALL_TIMEOUT;

/// Named connection/lifecycle state of the adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientState {
    /// A connect/auth/ping/attach attempt is in flight.
    Connecting,
    /// The connection authenticated as protocol 4 and owns the GUI attachment.
    Attached,
    /// The runtime is reachable later; an unexpected connection loss or a
    /// missing host is retried after [`Timing::retry`].
    Disconnected { reason: String },
    /// `gui-attach` reached the door but was refused (for example a second
    /// GUI got `gui-already-attached`). Automatic retries stop.
    AttachRefused { reason: String },
    /// A live v3/unknown owner holds the endpoint; never replaced or retried
    /// automatically.
    OldOwner { version: Option<u32> },
    /// The door rejected the published endpoint token; retried, re-reading the
    /// endpoint files, so a token rotation can recover.
    AuthRefused,
    /// The connect/auth/ping/attach handshake (or a write to a broken socket)
    /// hit its deadline. Handshake timeouts retry; a request that exceeds its
    /// own deadline does **not** produce this state — it fails only that
    /// request with [`ClientError::Timeout`] and the connection stays
    /// attached.
    Timeout,
    /// The host sent `subscribe-closed` (graceful shutdown). Intentional:
    /// automatic retries stop until an explicit reconnect.
    Shutdown,
}

impl ClientState {
    /// Stable short name for logs/diagnostics.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Attached => "attached",
            Self::Disconnected { .. } => "disconnected",
            Self::AttachRefused { .. } => "attach-refused",
            Self::OldOwner { .. } => "old-owner",
            Self::AuthRefused => "auth-refused",
            Self::Timeout => "timeout",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn is_attached(&self) -> bool {
        matches!(self, Self::Attached)
    }

    fn offline_error(&self) -> ClientError {
        match self {
            Self::Disconnected { reason } => ClientError::Disconnected(reason.clone()),
            Self::AttachRefused { .. } | Self::Connecting | Self::Attached => {
                ClientError::NotAttached
            }
            Self::OldOwner { version } => ClientError::OldOwner { version: *version },
            Self::AuthRefused => ClientError::AuthRefused,
            Self::Timeout => ClientError::Timeout,
            Self::Shutdown => ClientError::Shutdown,
        }
    }
}

impl std::fmt::Display for ClientState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Named request/connection failure returned to a caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientError {
    /// No live attached GUI connection (connecting, disconnected, refused
    /// attach, or the runtime is stopping).
    NotAttached,
    /// The endpoint token was refused.
    AuthRefused,
    /// A v3/unknown owner holds the door; never replaced.
    OldOwner { version: Option<u32> },
    /// One request (or connect attempt) exceeded its deadline.
    Timeout,
    /// The door answered `ok:false` with this named error (for example
    /// `gui-required:`, `gui-already-attached:`, `invalid:` or `not-found:`).
    Refused(String),
    /// The connection closed unexpectedly or stopped answering.
    Disconnected(String),
    /// The host sent `subscribe-closed` (intentional shutdown).
    Shutdown,
    /// A frame could not be understood.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAttached => formatter.write_str("not attached to the Warp Agent host"),
            Self::AuthRefused => {
                formatter.write_str("the Warp Agent door rejected the endpoint token")
            }
            Self::OldOwner {
                version: Some(version),
            } => write!(
                formatter,
                "an old Warp Agent window owns the door (protocol {version}); restart/update Warp Agent"
            ),
            Self::OldOwner { version: None } => formatter.write_str(
                "an old or unknown Warp Agent owner holds the door; restart/update Warp Agent",
            ),
            Self::Timeout => {
                formatter.write_str("the Warp Agent door did not answer within the deadline")
            }
            Self::Refused(error) => formatter.write_str(error),
            Self::Disconnected(reason) => write!(formatter, "Warp Agent connection lost: {reason}"),
            Self::Shutdown => formatter.write_str("the Warp Agent host shut down"),
            Self::Protocol(error) => write!(formatter, "Warp Agent protocol error: {error}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// One unsolicited/control delivery from the attached connection.
///
/// Events are emitted on one channel in wire order. `State` changes are
/// interleaved at the points they happen; typed control pushes keep their
/// position instead of being duplicated as raw `Push` frames.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientEvent {
    State(ClientState),
    /// Any other push frame (`status`, `harness-event`, `run-state`,
    /// `run-progress`, `subscribe-overflow`, ...), in wire order. `subscription`
    /// is the door-added subscription id when present.
    Push {
        subscription: Option<String>,
        frame: Value,
    },
    /// `gui-call` push for an `open-workspace`/`new-chat` request forwarded by
    /// the door. `params` is the forwarded `params` object; `frame` preserves
    /// the whole push (including top-level copies of the original fields).
    GuiCall {
        correlation: String,
        command: String,
        params: Value,
        frame: Value,
    },
    /// `focus` push (a second GUI attempted to attach).
    Focus {
        reason: Option<String>,
    },
    /// One runtime ask lifecycle push (`action` = `asked`/`updated`/
    /// `resolved`/`reply-failed`); `frame` carries the ask/resolution/failure
    /// contract payload. This is the runtime-owned ask source for the GUI.
    Ask {
        action: String,
        frame: Value,
    },
    /// `gui-attach` was refused; the adapter is not attached and will not
    /// auto-retry until [`ClientSender::reconnect`].
    AttachFailed {
        error: String,
    },
    /// Graceful host shutdown observed through `subscribe-closed`.
    Shutdown {
        reason: Option<String>,
    },
}

/// Parameters for one runtime-owned prompt submission (`run-prompt`). The
/// runtime mints the durable run id and optional `idempotency` is forwarded
/// verbatim. Omitted optional fields are not sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunPrompt {
    pub prompt: String,
    pub workspace: Option<String>,
    pub session: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub agent: Option<String>,
    pub background: bool,
    pub idempotency: Option<String>,
    pub attachments: Vec<RunPromptAttachment>,
    /// Optional harness slash command (`name`, arguments `text`) sent as a
    /// harness command instead of literal text.
    pub command: Option<(String, String)>,
    /// Optional harness skill id plus user argument text.
    pub skill: Option<(String, String)>,
}

/// One composer file sent with a runtime prompt. The bytes stay behind an
/// `Arc` until `to_params` encodes them on the client worker thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunPromptAttachment {
    pub filename: String,
    pub mime: String,
    pub data: Arc<Vec<u8>>,
}

impl RunPrompt {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            ..Self::default()
        }
    }

    pub fn to_params(&self) -> Value {
        let mut params = Map::new();
        params.insert("prompt".into(), json!(self.prompt));
        if let Some(workspace) = &self.workspace {
            params.insert("workspace".into(), json!(workspace));
        }
        if let Some(session) = &self.session {
            params.insert("session".into(), json!(session));
        }
        if let Some(harness) = &self.harness {
            params.insert("harness".into(), json!(harness));
        }
        if let Some(model) = &self.model {
            params.insert("model".into(), json!(model));
        }
        if let Some(variant) = &self.variant {
            params.insert("variant".into(), json!(variant));
        }
        if let Some(agent) = &self.agent {
            params.insert("agent".into(), json!(agent));
        }
        if self.background {
            params.insert("background".into(), json!(true));
        }
        if let Some(idempotency) = &self.idempotency {
            params.insert("idempotency".into(), json!(idempotency));
        }
        if !self.attachments.is_empty() {
            let attachments: Vec<Value> = self
                .attachments
                .iter()
                .map(|attachment| {
                    json!({
                        "filename": attachment.filename,
                        "mime": attachment.mime,
                        "data": warp_agent_core::base64_encode(&attachment.data),
                    })
                })
                .collect();
            params.insert("attachments".into(), Value::Array(attachments));
        }
        if let Some((name, text)) = &self.command {
            params.insert("command".into(), json!({"name": name, "text": text}));
        }
        if let Some((id, text)) = &self.skill {
            params.insert("skill".into(), json!(id));
            if !text.is_empty() {
                params.insert("skill_text".into(), json!(text));
            }
        }
        Value::Object(params)
    }
}

/// Optional filters for one `subscribe` request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionFilter {
    pub harness: Option<String>,
    pub session: Option<String>,
    pub run: Option<String>,
}

/// One request's single result. The adapter sends exactly one result for a
/// request while pushes stay on the [`ClientEvent`] lane.
#[derive(Debug)]
pub struct ClientReply(async_channel::Receiver<Result<Value, ClientError>>);

impl ClientReply {
    /// Await the request result. A dropped runtime/driver is reported as a
    /// named disconnect rather than an error-free channel close.
    pub async fn recv(&self) -> Result<Value, ClientError> {
        match self.0.recv().await {
            Ok(result) => result,
            Err(_) => Err(ClientError::Disconnected(
                "the client runtime stopped before answering".into(),
            )),
        }
    }

    /// Blocking form for a background/worker thread (never the GPUI thread).
    pub fn recv_blocking(&self) -> Result<Value, ClientError> {
        match self.0.recv_blocking() {
            Ok(result) => result,
            Err(_) => Err(ClientError::Disconnected(
                "the client runtime stopped before answering".into(),
            )),
        }
    }

    pub fn try_recv(&self) -> Result<Result<Value, ClientError>, async_channel::TryRecvError> {
        self.0.try_recv()
    }
}

/// Commands sent from the store/client seam to the adapter's background thread.
pub enum ClientCommand {
    /// One protocol request; the reply is resolved by wire answer id.
    Request {
        command: String,
        params: Value,
        reply: async_channel::Sender<Result<Value, ClientError>>,
        /// Per-request override of [`Timing::call`]. Catalogue reads, harness
        /// calls and prompts use the long cold-start budgets without extending
        /// every other request.
        timeout: Option<Duration>,
    },
    /// Close the current connection and reconnect/reattach now (or retry
    /// after an old owner/attach refusal/shutdown).
    Reconnect,
}

/// The UI/store's end of the client: request helpers return one result each;
/// pushes and states arrive on the event channel the runtime was spawned with.
#[derive(Clone)]
pub struct ClientSender {
    commands: async_channel::Sender<ClientCommand>,
}

impl ClientSender {
    fn send_request(&self, command: &str, params: Value) -> ClientReply {
        self.send_request_with_timeout(command, params, None)
    }

    fn send_request_with_timeout(
        &self,
        command: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> ClientReply {
        let (reply, rx) = async_channel::bounded::<Result<Value, ClientError>>(1);
        let command = ClientCommand::Request {
            command: command.to_string(),
            params,
            reply,
            timeout,
        };
        if let Err(error) = self.commands.try_send(command) {
            let async_channel::TrySendError::Closed(ClientCommand::Request { reply, .. }) = error
            else {
                // An unbounded command channel cannot be full.
                let (reply, rx) = async_channel::bounded::<Result<Value, ClientError>>(1);
                let _ = reply.try_send(Err(ClientError::Disconnected(
                    "the client runtime is stopped".into(),
                )));
                return ClientReply(rx);
            };
            let _ = reply.try_send(Err(ClientError::Disconnected(
                "the client runtime is stopped".into(),
            )));
        }
        ClientReply(rx)
    }

    /// Raw protocol-4 request. The returned value is the answer payload with
    /// the reserved `id`/`ok` framing fields removed.
    pub fn request(&self, command: &str, params: Value) -> ClientReply {
        self.send_request(command, params)
    }

    /// Ask the adapter to close/reconnect/reattach now. A no-op if the runtime
    /// is stopping; it never starts a host or the GUI.
    pub fn reconnect(&self) {
        let _ = self.commands.try_send(ClientCommand::Reconnect);
    }

    pub fn status(&self) -> ClientReply {
        self.request("status", json!({}))
    }

    /// Pending asks + runtime auto-allow policy; the GUI draws asks only from
    /// this/runtime ask pushes and never arms or answers them itself.
    pub fn asks(&self) -> ClientReply {
        self.request("asks", json!({}))
    }

    pub fn settings(&self) -> ClientReply {
        self.request("settings", json!({}))
    }

    /// Runtime settings write; the runtime validates and persists, and the
    /// answer carries the applied snapshot.
    pub fn settings_set(&self, settings: Value) -> ClientReply {
        self.request("settings-set", json!({"settings": settings}))
    }

    pub fn models(&self, harness: Option<&str>, refresh: bool) -> ClientReply {
        let mut params = Map::new();
        if let Some(harness) = harness {
            params.insert("harness".into(), json!(harness));
        }
        if refresh {
            params.insert("refresh".into(), json!(true));
        }
        self.send_request_with_timeout("models", Value::Object(params), Some(CATALOG_CALL_TIMEOUT))
    }

    pub fn runs(&self, limit: Option<u64>) -> ClientReply {
        let mut params = Map::new();
        if let Some(limit) = limit {
            params.insert("limit".into(), json!(limit));
        }
        self.request("runs", Value::Object(params))
    }

    pub fn run(&self, run: &str) -> ClientReply {
        self.request("run", json!({"run": run}))
    }

    /// Submit a runtime-owned prompt turn; the immediate answer carries the
    /// durable `run` id (and initial state). The adapter never retries or
    /// re-sends this request on reconnect.
    pub fn run_prompt(&self, request: RunPrompt) -> ClientReply {
        self.send_request_with_timeout(
            "run-prompt",
            request.to_params(),
            Some(RUN_PROMPT_CALL_TIMEOUT),
        )
    }

    pub fn cancel(&self, run: &str) -> ClientReply {
        self.request("cancel", json!({"run": run}))
    }

    pub fn subscribe(&self, id: &str, filter: SubscriptionFilter) -> ClientReply {
        let mut params = Map::new();
        params.insert("subscription".into(), json!(id));
        if let Some(harness) = filter.harness {
            params.insert("harness".into(), json!(harness));
        }
        if let Some(session) = filter.session {
            params.insert("session".into(), json!(session));
        }
        if let Some(run) = filter.run {
            params.insert("run".into(), json!(run));
        }
        self.request("subscribe", Value::Object(params))
    }

    pub fn unsubscribe(&self, id: &str) -> ClientReply {
        self.request("unsubscribe", json!({"subscription": id}))
    }

    /// Low-level harness-namespace call; the payload is the method's answer.
    /// This is a cold-start budget call: a harness namespace request may be
    /// the one that starts a stopped harness.
    pub fn harness_call(&self, method: &str, params: Value) -> ClientReply {
        self.send_request_with_timeout(
            "harness",
            json!({"method": method, "params": params}),
            Some(COLD_START_CALL_TIMEOUT),
        )
    }

    /// A harness call that may wait for a cold harness start, such as the
    /// agent catalog read on a new opencode v1 workspace.
    pub fn harness_call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> ClientReply {
        self.send_request_with_timeout(
            "harness",
            json!({"method": method, "params": params}),
            Some(timeout),
        )
    }

    /// One harness-namespace call on the cold-start budget
    /// ([`COLD_START_CALL_TIMEOUT`]): a session/transcript/permissions read is
    /// often the first request that wakes a stopped harness.
    pub fn sessions(&self, harness: Option<&str>) -> ClientReply {
        let mut params = Map::new();
        if let Some(harness) = harness {
            params.insert("harness".into(), json!(harness));
        }
        self.harness_call("sessions", Value::Object(params))
    }

    /// See [`Self::sessions`]: a cold-start budget harness call.
    pub fn session(&self, session: &str, harness: Option<&str>) -> ClientReply {
        let mut params = Map::new();
        if let Some(harness) = harness {
            params.insert("harness".into(), json!(harness));
        }
        params.insert("session".into(), json!(session));
        self.harness_call("session", Value::Object(params))
    }

    /// See [`Self::sessions`]: a cold-start budget harness call.
    pub fn permissions(&self, harness: &str, session: &str) -> ClientReply {
        self.harness_call(
            "permissions",
            json!({"harness": harness, "session": session}),
        )
    }

    /// See [`Self::sessions`]: a cold-start budget harness call.
    pub fn forms(&self, harness: &str, session: &str) -> ClientReply {
        self.harness_call("forms", json!({"harness": harness, "session": session}))
    }

    /// Manual permission reply through the harness namespace. The adapter
    /// never calls this on its own (no auto-answer/auto-allow/arming).
    /// A cold-start budget harness call: the harness must be awake to answer.
    pub fn reply_permission(
        &self,
        harness: &str,
        session: &str,
        request: &str,
        decision: &str,
    ) -> ClientReply {
        self.harness_call(
            "reply_permission",
            json!({
                "harness": harness,
                "session": session,
                "request": request,
                "decision": decision
            }),
        )
    }

    /// Manual question/form reply through the harness namespace.
    /// A cold-start budget harness call: the harness must be awake to answer.
    pub fn reply_form(
        &self,
        harness: &str,
        session: &str,
        form: &str,
        values: Value,
    ) -> ClientReply {
        self.harness_call(
            "reply_form",
            json!({
                "harness": harness,
                "session": session,
                "form": form,
                "values": values
            }),
        )
    }

    /// Reply to a forwarded `gui-call` by its correlation id. `Ok(result)`
    /// sends `result`; `Err(error)` sends the named `error` string.
    pub fn gui_reply(&self, correlation: &str, result: Result<Value, String>) -> ClientReply {
        match result {
            Ok(result) => self.request(
                CMD_GUI_REPLY,
                json!({"correlation": correlation, "result": result}),
            ),
            Err(error) => self.request(
                CMD_GUI_REPLY,
                json!({"correlation": correlation, "error": error}),
            ),
        }
    }
}

/// The adapter's background runtime: one dedicated OS thread and tokio runtime.
/// Dropping it (or [`Self::stop`]) detaches the socket; it never sends host
/// `shutdown` and never stops harness children.
pub struct ClientRuntime {
    commands: ClientSender,
    stop: async_channel::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ClientRuntime {
    /// Start the adapter for the app's published endpoint and default clocks.
    /// Production startup wires this before the store is built.
    pub fn spawn(events: async_channel::Sender<ClientEvent>) -> Self {
        Self::spawn_with(endpoint_dir(), events, Timing::default())
    }

    /// [`Self::spawn`] with an explicit endpoint directory and clocks, for
    /// isolated probes and future test seams.
    #[doc(hidden)]
    pub fn spawn_with(
        endpoint: PathBuf,
        events: async_channel::Sender<ClientEvent>,
        timing: Timing,
    ) -> Self {
        let (command_tx, command_rx) = async_channel::unbounded::<ClientCommand>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let handle = std::thread::Builder::new()
            .name("agent-client".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("agent client tokio runtime");
                runtime.block_on(client_main(endpoint, events, command_rx, stop_rx, timing));
            })
            .expect("agent client thread");
        Self {
            commands: ClientSender {
                commands: command_tx,
            },
            stop: stop_tx,
            handle: Some(handle),
        }
    }

    /// Cloneable command handle for the store.
    pub fn sender(&self) -> ClientSender {
        self.commands.clone()
    }

    /// Stop the adapter without blocking the UI thread. Closing the stop lane
    /// wakes the driver, closes the socket (detaching the GUI) and closes the
    /// event lane; it never sends `shutdown` to the host.
    pub fn stop(&mut self) {
        self.stop.close();
        self.handle = None;
    }
}

impl Drop for ClientRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Background driver
// ---------------------------------------------------------------------------

async fn client_main(
    endpoint: PathBuf,
    events: async_channel::Sender<ClientEvent>,
    commands: async_channel::Receiver<ClientCommand>,
    stop: async_channel::Receiver<()>,
    timing: Timing,
) {
    let (drive_tx, drive_rx) = async_channel::unbounded::<ClientEvent>();
    let drive = tokio::spawn(drive_with(endpoint, drive_tx, commands, timing));
    let forward = async move {
        while let Ok(event) = drive_rx.recv().await {
            if events.send(event).await.is_err() {
                break;
            }
        }
    };
    tokio::pin!(forward);
    tokio::select! {
        _ = &mut forward => {}
        _ = stop.recv() => {}
    }
    drive.abort();
    let _ = drive.await;
}

enum SessionEnd {
    Stopped,
    Reconnect,
    Shutdown { reason: Option<String> },
    Disconnected { reason: String },
    TimedOut,
}

struct PendingRequest {
    reply: async_channel::Sender<Result<Value, ClientError>>,
    deadline: tokio::time::Instant,
    /// Wire command (for timeout diagnostics).
    command: String,
    /// The request's own budget, for the timeout log line.
    timeout: Duration,
}

async fn drive_with(
    endpoint: PathBuf,
    events: async_channel::Sender<ClientEvent>,
    commands: async_channel::Receiver<ClientCommand>,
    timing: Timing,
) {
    // A host that is down retries every `Timing::retry`; logging each attempt
    // would flood the shared log. A failure is logged when it changes, or at
    // most once per interval while the same failure repeats.
    let mut last_failure: Option<(String, Instant)> = None;
    let mut last_attach: Option<Instant> = None;
    loop {
        if !emit(&events, ClientEvent::State(ClientState::Connecting)).await {
            return;
        }
        match connect_and_attach(&endpoint, &timing).await {
            Ok(mut connection) => {
                if last_attach.is_none_or(|at| at.elapsed() >= FAILURE_LOG_INTERVAL) {
                    if last_failure.is_some() {
                        tracing::info!("runtime client reattached");
                    } else {
                        tracing::info!("runtime client attached");
                    }
                    last_attach = Some(Instant::now());
                }
                // The recovery is logged; the next loss starts a fresh
                // failure signature.
                last_failure = None;
                if !emit(&events, ClientEvent::State(ClientState::Attached)).await {
                    return;
                }
                let end = serve_attached(&mut connection, &events, &commands, &timing).await;
                // Release the socket and its reader task before any backoff or
                // reconnect. The door clears gui-attach when it sees this EOF;
                // keeping the old connection alive during offline_wait would let
                // the retry race into gui-already-attached.
                connection.close().await;
                match end {
                    SessionEnd::Stopped => {
                        tracing::debug!("runtime client stopped");
                        return;
                    }
                    SessionEnd::Reconnect => {
                        tokio::time::sleep(timing.retry.max(Duration::from_millis(1))).await;
                        continue;
                    }
                    SessionEnd::Shutdown { reason } => {
                        tracing::info!(
                            reason = reason.as_deref().unwrap_or("the host shut down"),
                            "runtime host shut down"
                        );
                        if !emit(&events, ClientEvent::State(ClientState::Shutdown)).await {
                            return;
                        }
                        if !emit(
                            &events,
                            ClientEvent::Shutdown {
                                reason: reason.clone(),
                            },
                        )
                        .await
                        {
                            return;
                        }
                        let state = ClientState::Shutdown;
                        if !offline_wait(&commands, &state, None).await {
                            return;
                        }
                    }
                    SessionEnd::Disconnected { reason } => {
                        let state = ClientState::Disconnected { reason };
                        log_connect_failure(&mut last_failure, &state);
                        if !emit(&events, ClientEvent::State(state.clone())).await {
                            return;
                        }
                        if !offline_wait(&commands, &state, Some(timing.retry)).await {
                            return;
                        }
                    }
                    SessionEnd::TimedOut => {
                        let state = ClientState::Timeout;
                        // The write timeout that ended the connection was
                        // logged in `serve_attached` with its command/budget.
                        if !emit(&events, ClientEvent::State(state.clone())).await {
                            return;
                        }
                        if !offline_wait(&commands, &state, Some(timing.retry)).await {
                            return;
                        }
                    }
                }
            }
            Err(state) => {
                log_connect_failure(&mut last_failure, &state);
                if !emit(&events, ClientEvent::State(state.clone())).await {
                    return;
                }
                if let ClientState::AttachRefused { reason } = &state
                    && !emit(
                        &events,
                        ClientEvent::AttachFailed {
                            error: reason.clone(),
                        },
                    )
                    .await
                {
                    return;
                }
                let retry = match state {
                    ClientState::OldOwner { .. }
                    | ClientState::AttachRefused { .. }
                    | ClientState::Shutdown => None,
                    _ => Some(timing.retry),
                };
                if !offline_wait(&commands, &state, retry).await {
                    return;
                }
            }
        }
    }
}

/// How often a repeated connect failure is re-logged.
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Log a connect/handshake failure or an unexpected disconnect once per
/// distinct failure, and at most once per [`FAILURE_LOG_INTERVAL`] while the
/// same failure repeats. Retryable failures are warnings; refusals that stop
/// the automatic retry are errors.
fn log_connect_failure(last: &mut Option<(String, Instant)>, state: &ClientState) {
    let now = Instant::now();
    let detail = state_detail(state);
    let signature = format!("{}:{detail}", state.name());
    if last.as_ref().is_some_and(|(previous, at)| {
        previous == &signature && now.duration_since(*at) < FAILURE_LOG_INTERVAL
    }) {
        return;
    }
    match state {
        ClientState::Disconnected { .. } | ClientState::Timeout | ClientState::AuthRefused => {
            tracing::warn!(
                state = state.name(),
                detail = %detail,
                "runtime client connect/attach failed; retrying"
            );
        }
        _ => {
            tracing::error!(
                state = state.name(),
                detail = %detail,
                "runtime client cannot attach"
            );
        }
    }
    *last = Some((signature, now));
}

/// The human/diagnostic detail of a state, including the reason fields that
/// `ClientState`'s short `Display` intentionally omits.
fn state_detail(state: &ClientState) -> String {
    match state {
        ClientState::Disconnected { reason } => format!("disconnected: {reason}"),
        ClientState::AttachRefused { reason } => format!("attach-refused: {reason}"),
        ClientState::OldOwner {
            version: Some(version),
        } => format!("old-owner: protocol {version}"),
        ClientState::OldOwner { version: None } => "old-owner: unknown protocol".into(),
        _ => state.name().to_string(),
    }
}

async fn emit(events: &async_channel::Sender<ClientEvent>, event: ClientEvent) -> bool {
    events.send(event).await.is_ok()
}

/// Wait while detached. Requests that arrive here fail with the state's named
/// error and are never queued/replayed; a `Reconnect` command returns true so
/// the driver tries immediately. With `retry == None` only `Reconnect` (or
/// runtime stop) ends the wait.
async fn offline_wait(
    commands: &async_channel::Receiver<ClientCommand>,
    state: &ClientState,
    retry: Option<Duration>,
) -> bool {
    let deadline =
        retry.map(|retry| tokio::time::Instant::now() + retry.max(Duration::from_millis(1)));
    loop {
        let sleep = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut sleep => return true,
            command = commands.recv() => match command {
                Err(_) => return false,
                Ok(ClientCommand::Reconnect) => return true,
                Ok(ClientCommand::Request { reply, .. }) => {
                    let _ = reply.try_send(Err(state.offline_error()));
                }
            }
        }
    }
}

fn fail_pending(pending: &mut HashMap<u64, PendingRequest>, error: ClientError) {
    for (_, request) in pending.drain() {
        let _ = request.reply.try_send(Err(error.clone()));
    }
}

// ---------------------------------------------------------------------------
// One protocol-4 connection
// ---------------------------------------------------------------------------

struct LineConnection {
    writer: OwnedWriteHalf,
    frames: mpsc::UnboundedReceiver<Result<Value, String>>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    next_id: u64,
}

impl Drop for LineConnection {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
    }
}

enum FrameIoError {
    Timeout,
    Closed(String),
    /// The host would drop the connection over this line; nothing was written.
    TooLarge(usize),
}

impl LineConnection {
    fn from_stream(stream: TcpStream) -> Self {
        let (read_half, writer) = stream.into_split();
        let (tx, frames) = mpsc::unbounded_channel::<Result<Value, String>>();
        let reader_task = tokio::spawn(read_frames(read_half, tx));
        Self {
            writer,
            frames,
            reader_task: Some(reader_task),
            next_id: 1,
        }
    }

    /// Explicitly close the socket and fully release the reader task before a
    /// backoff wait or reconnect. Dropping parts without this leaves the old
    /// connection able to hold the door's exclusive GUI attachment while a new
    /// connection races into `gui-already-attached`.
    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        if let Some(task) = self.reader_task.take() {
            task.abort();
            let _ = task.await;
        }
    }

    async fn write_frame(&mut self, frame: &Value, timeout: Duration) -> Result<(), FrameIoError> {
        let mut line = frame.to_string();
        line.push('\n');
        if line.len() > door::MAX_LINE {
            return Err(FrameIoError::TooLarge(line.len()));
        }
        let write = async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await
        };
        match tokio::time::timeout(timeout, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(FrameIoError::Closed(format!("door write failed: {error}"))),
            Err(_) => Err(FrameIoError::Timeout),
        }
    }

    async fn read_frame_until(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<Value, FrameIoError> {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(FrameIoError::Timeout);
        }
        match tokio::time::timeout(remaining, self.frames.recv()).await {
            Ok(Some(Ok(frame))) => Ok(frame),
            Ok(Some(Err(reason))) => Err(FrameIoError::Closed(reason)),
            Ok(None) => Err(FrameIoError::Closed("connection closed".into())),
            Err(_) => Err(FrameIoError::Timeout),
        }
    }

    /// Read frames until the answer with this id arrives, without extending the
    /// one absolute handshake deadline (a stream of pushes cannot keep a
    /// pre-answer handshake alive forever).
    async fn read_answer_until(
        &mut self,
        id: u64,
        deadline: tokio::time::Instant,
    ) -> Result<Value, FrameIoError> {
        loop {
            let frame = self.read_frame_until(deadline).await?;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(frame);
            }
        }
    }
}

async fn read_frames(read_half: OwnedReadHalf, tx: mpsc::UnboundedSender<Result<Value, String>>) {
    let mut reader = BufReader::new(read_half);
    loop {
        let mut bytes = Vec::new();
        let read = {
            let mut limited = AsyncReadExt::take(&mut reader, door::MAX_LINE as u64 + 1);
            limited.read_until(b'\n', &mut bytes).await
        };
        match read {
            Ok(0) => {
                let _ = tx.send(Err("connection closed".into()));
                break;
            }
            Ok(_) => {
                if bytes.len() > door::MAX_LINE {
                    let _ = tx.send(Err("door frame exceeds the protocol line limit".into()));
                    break;
                }
                let text = match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => {
                        let _ = tx.send(Err("door frame is not UTF-8".into()));
                        break;
                    }
                };
                match serde_json::from_str::<Value>(text.trim()) {
                    Ok(frame) => {
                        if tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Err(format!("door sent malformed JSON: {error}")));
                        break;
                    }
                }
            }
            Err(error) => {
                let _ = tx.send(Err(format!("door read failed: {error}")));
                break;
            }
        }
    }
}

fn io_state(error: FrameIoError) -> ClientState {
    match error {
        FrameIoError::Timeout => ClientState::Timeout,
        FrameIoError::Closed(reason) => ClientState::Disconnected { reason },
        FrameIoError::TooLarge(bytes) => ClientState::Disconnected {
            reason: warp_agent_core::client::oversize_request(bytes),
        },
    }
}

/// Connect, authenticate, require protocol 4 + `warp-agent` on ping, then take
/// the exclusive `gui-attach` slot. Every failure is a named state; endpoint
/// files are re-read by every attempt.
fn handshake_remaining(deadline: tokio::time::Instant) -> Result<Duration, ClientState> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(ClientState::Timeout);
    }
    Ok(remaining)
}

/// Connect, authenticate, require protocol 4 + `warp-agent` on ping, then take
/// the exclusive `gui-attach` slot. One absolute deadline (Timing::connect)
/// covers TCP connect, auth welcome, ping and attach; every operation receives
/// only the remaining time. Endpoint files are re-read by every attempt.
async fn connect_and_attach(
    endpoint: &std::path::Path,
    timing: &Timing,
) -> Result<LineConnection, ClientState> {
    let deadline = tokio::time::Instant::now() + timing.connect;
    let Some((port, token)) = door::read_endpoint_in(endpoint) else {
        return Err(ClientState::Disconnected {
            reason: "Warp Agent host is not running (no published endpoint)".into(),
        });
    };
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream =
        match tokio::time::timeout(handshake_remaining(deadline)?, TcpStream::connect(address))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                let reason = if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::AddrNotAvailable
                ) {
                    format!("Warp Agent host is not running: {error}")
                } else {
                    format!("door connect failed: {error}")
                };
                return Err(ClientState::Disconnected { reason });
            }
            Err(_) => return Err(ClientState::Timeout),
        };
    let _ = stream.set_nodelay(true);
    let mut connection = LineConnection::from_stream(stream);

    connection
        .write_frame(&json!({"auth": token}), handshake_remaining(deadline)?)
        .await
        .map_err(io_state)?;
    let welcome = connection
        .read_frame_until(deadline)
        .await
        .map_err(io_state)?;
    match welcome.get("ok").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => return Err(ClientState::AuthRefused),
        None => return Err(ClientState::OldOwner { version: None }),
    }

    let ping_id = connection.next_id;
    connection.next_id += 1;
    connection
        .write_frame(
            &door::request_frame(ping_id, "ping", json!({})),
            handshake_remaining(deadline)?,
        )
        .await
        .map_err(io_state)?;
    let ping = connection
        .read_answer_until(ping_id, deadline)
        .await
        .map_err(io_state)?;
    if ping.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(ClientState::OldOwner { version: None });
    }
    let version = ping
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let app = ping.get("app").and_then(Value::as_str);
    if version != Some(PROTOCOL) || app != Some(APP) {
        return Err(ClientState::OldOwner {
            version: if app == Some(APP) { version } else { None },
        });
    }

    let attach_id = connection.next_id;
    connection.next_id += 1;
    connection
        .write_frame(
            &door::request_frame(attach_id, CMD_GUI_ATTACH, json!({})),
            handshake_remaining(deadline)?,
        )
        .await
        .map_err(io_state)?;
    let attach = connection
        .read_answer_until(attach_id, deadline)
        .await
        .map_err(io_state)?;
    match attach.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(connection),
        Some(false) => {
            let reason = attach
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("gui-attach was refused")
                .to_string();
            connection.close().await;
            Err(ClientState::AttachRefused { reason })
        }
        None => Err(ClientState::Disconnected {
            reason: "door answer has no boolean ok".into(),
        }),
    }
}

async fn serve_attached(
    connection: &mut LineConnection,
    events: &async_channel::Sender<ClientEvent>,
    commands: &async_channel::Receiver<ClientCommand>,
    timing: &Timing,
) -> SessionEnd {
    let mut pending: HashMap<u64, PendingRequest> = HashMap::new();
    let tick = timing
        .call
        .min(Duration::from_millis(50))
        .max(Duration::from_millis(1));
    // One persistent tick rather than a fresh sleep re-created after every
    // frame: under a stream of pushes a re-created sleep could starve the
    // deadline check. The tick is polled first, so a due deadline is honoured
    // even while frames are ready.
    let mut tick_deadline = tokio::time::Instant::now() + tick;
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(tick_deadline) => {
                tick_deadline = tokio::time::Instant::now() + tick;
                let now = tokio::time::Instant::now();
                let expired: Vec<u64> = pending
                    .iter()
                    .filter(|(_, request)| now >= request.deadline)
                    .map(|(id, _)| *id)
                    .collect();
                for id in expired {
                    if let Some(request) = pending.remove(&id) {
                        tracing::warn!(
                            command = %request.command,
                            timeout_ms = request.timeout.as_millis() as u64,
                            "runtime request timed out; failing only that request"
                        );
                        let _ = request.reply.try_send(Err(ClientError::Timeout));
                    }
                }
                // A request deadline is local to its request. The attached
                // connection keeps serving every other pending request; a late
                // answer for the expired id is dropped by handle_incoming.
            }
            command = commands.recv() => {
                let Ok(command) = command else {
                    fail_pending(&mut pending, ClientError::Disconnected("client runtime stopped".into()));
                    return SessionEnd::Stopped;
                };
                match command {
                    ClientCommand::Reconnect => {
                        tracing::info!(
                            pending = pending.len(),
                            "runtime client reconnecting on request"
                        );
                        fail_pending(&mut pending, ClientError::Disconnected("client reconnecting".into()));
                        return SessionEnd::Reconnect;
                    }
                    ClientCommand::Request {
                        command,
                        params,
                        reply,
                        timeout,
                    } => {
                        let id = connection.next_id;
                        connection.next_id = connection.next_id.wrapping_add(1);
                        let frame = door::request_frame(id, &command, params);
                        let call_timeout = timeout.unwrap_or(timing.call);
                        if let Err(error) = connection.write_frame(&frame, call_timeout).await {
                            let (error, timed_out) = match error {
                                FrameIoError::TooLarge(bytes) => {
                                    // Nothing reached the socket: this request
                                    // is refused and the connection stays.
                                    let _ = reply.try_send(Err(ClientError::Refused(
                                        warp_agent_core::client::oversize_request(bytes),
                                    )));
                                    continue;
                                }
                                FrameIoError::Timeout => (ClientError::Timeout, true),
                                FrameIoError::Closed(reason) => {
                                    (ClientError::Disconnected(reason.clone()), false)
                                }
                            };
                            if timed_out {
                                // A write that cannot complete means the
                                // socket is broken: unlike a request deadline
                                // this still drops the connection.
                                tracing::warn!(
                                    command = %command,
                                    timeout_ms = call_timeout.as_millis() as u64,
                                    "runtime request write timed out; dropping the connection"
                                );
                            }
                            let _ = reply.try_send(Err(error));
                            fail_pending(
                                &mut pending,
                                ClientError::Disconnected("door write failed".into()),
                            );
                            return if timed_out {
                                SessionEnd::TimedOut
                            } else {
                                SessionEnd::Disconnected {
                                    reason: "door write failed".into(),
                                }
                            };
                        }
                        pending.insert(id, PendingRequest {
                            reply,
                            deadline: tokio::time::Instant::now() + call_timeout,
                            command,
                            timeout: call_timeout,
                        });
                    }
                }
            }
            frame = connection.frames.recv() => {
                let reason = match frame {
                    Some(Ok(value)) => {
                        if let Some(end) = handle_incoming(value, events, &mut pending).await {
                            return end;
                        }
                        continue;
                    }
                    Some(Err(reason)) => reason,
                    None => "connection closed".into(),
                };
                fail_pending(&mut pending, ClientError::Disconnected(reason.clone()));
                return SessionEnd::Disconnected { reason };
            }
        }
    }
}

async fn handle_incoming(
    value: Value,
    events: &async_channel::Sender<ClientEvent>,
    pending: &mut HashMap<u64, PendingRequest>,
) -> Option<SessionEnd> {
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        if let Some(request) = pending.remove(&id) {
            let result = match value.get("ok").and_then(Value::as_bool) {
                Some(true) => Ok(answer_payload(value)),
                Some(false) => Err(ClientError::Refused(
                    value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("request failed")
                        .to_string(),
                )),
                None => Err(ClientError::Protocol(
                    "answer frame has no boolean ok".into(),
                )),
            };
            let _ = request.reply.try_send(result);
        }
        // The id is unknown (typically a late answer to a request whose own
        // deadline already expired). It is not a push: drop it silently so it
        // can never desynchronize the event stream.
        return None;
    }
    value.get("event")?;
    match value.get("event").and_then(Value::as_str).unwrap_or("") {
        "subscribe-closed" => {
            fail_pending(pending, ClientError::Shutdown);
            Some(SessionEnd::Shutdown {
                reason: value
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        }
        EVENT_FOCUS => {
            let reason = value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string);
            if emit(events, ClientEvent::Focus { reason }).await {
                None
            } else {
                Some(SessionEnd::Stopped)
            }
        }
        "ask" => {
            let action = value
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if emit(
                events,
                ClientEvent::Ask {
                    action,
                    frame: value,
                },
            )
            .await
            {
                None
            } else {
                Some(SessionEnd::Stopped)
            }
        }
        EVENT_GUI_CALL => {
            let correlation = value
                .get("correlation")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let command = value
                .get("cmd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = value.get("params").cloned().unwrap_or_else(|| json!({}));
            if emit(
                events,
                ClientEvent::GuiCall {
                    correlation,
                    command,
                    params,
                    frame: value,
                },
            )
            .await
            {
                None
            } else {
                Some(SessionEnd::Stopped)
            }
        }
        _ => {
            let subscription = value
                .get("subscription")
                .and_then(Value::as_str)
                .map(str::to_string);
            if emit(
                events,
                ClientEvent::Push {
                    subscription,
                    frame: value,
                },
            )
            .await
            {
                None
            } else {
                Some(SessionEnd::Stopped)
            }
        }
    }
}

fn answer_payload(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
        object.remove("ok");
    }
    value
}
