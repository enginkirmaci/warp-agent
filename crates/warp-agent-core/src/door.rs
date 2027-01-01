//! Protocol-4 headless door server.
//!
//! The server is owned by the CLI host: it binds loopback TCP, publishes the
//! shared `warpui_kit_platform::door` endpoint files, authenticates one line
//! per connection and then speaks NDJSON requests/answers plus unsolicited
//! pushes. It has no UI or legacy door/net-thread dependency; every command
//! routes through [`RuntimeService`]. T13 adds the exclusive GUI control
//! connection (`gui-attach`, `gui-reply`) and proxies `open-workspace`/
//! `new-chat`/`open-session` to it (`gui-call`), with `focus` on a second attach.
//!
//! Wire shapes:
//! - `gui-attach`: normal request; success `{"attached":true,"gui_attached":true}`.
//! - second attach: `gui-already-attached: another Warp Agent window is attached`;
//!   the existing GUI receives `{"event":"focus","reason":"gui-already-attached"}`.
//! - `gui-call` push: `{"event":"gui-call","correlation":"<opaque>",
//!   "cmd":<original cmd>,"params":{<all original fields except id/cmd>},
//!   ...all original fields except the framing `id` preserved}`. The caller's
//!   answer id is never on a push; it only appears on the proxied answer.
//! - `gui-reply` request: its own normal request id; `correlation` is required;
//!   success carries `result`, failure carries `error` (a named error). The ack
//!   is `{"correlation":"<opaque>","acknowledged":true}`; the original caller's
//!   answer keeps its own id and receives the result payload/error.
//! - GUI disconnect mid-call: exact `gui-disconnected: the Warp Agent window
//!   closed before answering`; timeout: `unavailable: gui call timed out`.
//! - `gui-reply` unknown/duplicate correlation: safe `not-found: gui call ...`
//!   ack error; the caller is never resolved a second time.
//!
//! Hidden background sessions (protocol-4 cross-app ask contract):
//! - Raw harness event pushes for a hidden session are suppressed, except
//!   `permission-asked`, `permission-replied`, `question-asked` and
//!   `question-resolved`, which are forwarded so an attached client (Warp
//!   Station) can display and resolve approval/question cards.
//! - The harness namespace permits `permissions`, `forms`, `reply_permission`
//!   and `reply_form` for a hidden session so those cards can be answered.
//!   `send_prompt`, `transcript`, session introspection and every other hidden
//!   session call still return `not-found: session ...`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::Receiver as EventReceiver;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use warpui_kit_platform::door::{self, MAX_LINE, cmd, token_matches};

use crate::harness::call::{self, Call};
use crate::harness::{HarnessEvent, HarnessId, ModelChoice, Prompt, SessionId};
use crate::paths::AppPaths;
use crate::protocol;
use crate::runtime::{
    HarnessAvailability, HarnessMetadata, LifecycleEvent, RunEvent, RunId, RunState, RuntimeEvent,
    RuntimeService, ServiceError, SessionOwnership, SessionRecord, normalize_workspace_path,
};
use crate::settings::AppSettings;

pub use crate::protocol::{CMD_GUI_ATTACH, CMD_GUI_REPLY, EVENT_FOCUS, EVENT_GUI_CALL};
pub use warpui_kit_platform::door::PROTOCOL;

pub const GUI_REQUIRED: &str = "gui-required: no Warp Agent window is attached";
pub const GUI_DISCONNECTED: &str =
    "gui-disconnected: the Warp Agent window closed before answering";
pub const GUI_ALREADY_ATTACHED: &str =
    "gui-already-attached: another Warp Agent window is attached";
pub const GUI_TIMEOUT: &str = "unavailable: gui call timed out";

const CMD_SETTINGS: &str = "settings";
const CMD_SETTINGS_SET: &str = "settings-set";
const CMD_SHUTDOWN: &str = "shutdown";
const DEFAULT_RUNS_LIMIT: usize = 20;

/// One connection's filtered stream subscription.
#[derive(Clone, Debug)]
struct Subscription {
    id: String,
    harness: Option<String>,
    session: Option<String>,
    run: Option<String>,
}

/// Launch options for the headless door. `ui_timeout` bounds proxied UI
/// command waits; production uses the shared `ANSWER_TIMEOUT` and tests may
/// inject a shorter bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorOptions {
    pub ui_timeout: Duration,
}

impl Default for DoorOptions {
    fn default() -> Self {
        Self {
            ui_timeout: door::ANSWER_TIMEOUT,
        }
    }
}

struct GuiAttachment {
    connection_id: u64,
    lines: mpsc::Sender<String>,
    alive: Arc<AtomicBool>,
}

struct PendingUiCall {
    reply: oneshot::Sender<Result<Value, String>>,
}

#[derive(Default)]
struct GuiState {
    attached: Option<GuiAttachment>,
    pending: std::collections::HashMap<String, PendingUiCall>,
    next_call: u64,
}

impl GuiState {
    fn fail_pending(&mut self, error: &str) {
        let pending = std::mem::take(&mut self.pending);
        for (_, call) in pending {
            let _ = call.reply.send(Err(error.to_string()));
        }
    }
}

/// Clears the attachment when the owning connection task exits. Dropping the
/// guard never signals the host manager: a GUI close detaches without stopping
/// the runtime.
struct ConnectionGuard {
    shared: Arc<DoorShared>,
    connection_id: u64,
    alive: Arc<AtomicBool>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        detach_gui(&self.shared, self.connection_id);
    }
}

struct DoorShared {
    runtime: RuntimeService,
    endpoint_dir: PathBuf,
    port: u16,
    token: String,
    /// Set by the shutdown command or `DoorServer::shutdown`; stops accepting
    /// and starts the one graceful-stop manager.
    shutdown_tx: watch::Sender<bool>,
    /// Set after the runtime stopped, before client connections are asked to
    /// send `subscribe-closed`; drives connection close deterministically.
    closing_tx: watch::Sender<bool>,
    closed_tx: watch::Sender<bool>,
    shutdown_error: Mutex<Option<String>>,
    push_tx: broadcast::Sender<String>,
    connections: Mutex<Vec<JoinHandle<()>>>,
    /// Detached request handlers. Connection close never aborts these (a
    /// dropped client must not cancel a durable mutation); finished handles
    /// are pruned at request/connection boundaries and active ones are
    /// aborted only by the graceful host-shutdown manager.
    handlers: Mutex<Vec<JoinHandle<()>>>,
    /// Coalescing signal for status pushes; the status task rebuilds the
    /// snapshot off the runtime-event loop so slow harness health reads never
    /// delay run-state/progress frames.
    status_tx: watch::Sender<u64>,
    /// Exclusive GUI control connection and its pending proxied UI calls.
    gui: Mutex<GuiState>,
    ui_timeout: Duration,
    next_connection: AtomicU64,
}

/// A running headless door. `start` binds/publishes and returns this handle;
/// `wait` resolves after graceful shutdown has closed clients and unpublished
/// the endpoint.
#[derive(Clone)]
pub struct DoorServer {
    shared: Arc<DoorShared>,
    pub port: u16,
    pub token: String,
    pub endpoint_dir: PathBuf,
}

/// Handle alias for host lifecycle code that treats the server as a handle.
pub type DoorHandle = DoorServer;

/// Module-level convenience: start the door and return its handle.
pub async fn start(
    runtime: RuntimeService,
    endpoint_dir: impl Into<PathBuf>,
) -> anyhow::Result<DoorServer> {
    DoorServer::start(runtime, endpoint_dir).await
}

/// Module-level convenience with an injectable UI-call timeout.
pub async fn start_with_ui_timeout(
    runtime: RuntimeService,
    endpoint_dir: impl Into<PathBuf>,
    ui_timeout: Duration,
) -> anyhow::Result<DoorServer> {
    DoorServer::start_with_ui_timeout(runtime, endpoint_dir, ui_timeout).await
}

impl DoorServer {
    /// Bind a loopback listener, generate a fresh token, publish the endpoint
    /// (token then port, both private) and start serving immediately. Endpoint
    /// admission/single-owner rules belong to the host (T14).
    pub async fn start(
        runtime: RuntimeService,
        endpoint_dir: impl Into<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::start_with_options(runtime, endpoint_dir, DoorOptions::default()).await
    }

    /// Start with an injectable UI-call timeout (tests use a short bound).
    pub async fn start_with_ui_timeout(
        runtime: RuntimeService,
        endpoint_dir: impl Into<PathBuf>,
        ui_timeout: Duration,
    ) -> anyhow::Result<Self> {
        Self::start_with_options(runtime, endpoint_dir, DoorOptions { ui_timeout }).await
    }

    /// Start only after the caller admits this publication. `admit` receives
    /// the newly bound loopback port and runs immediately before the endpoint
    /// files are written (after the listener is bound and a token generated);
    /// an `Err` refuses the publication and writes nothing, leaving a foreign
    /// owner untouched. The host uses this for the final admission re-probe at
    /// publish time; knowing the bound port lets it distinguish stale endpoint
    /// files naming a port this host now owns from a live foreign owner.
    pub async fn start_admitted<F>(
        runtime: RuntimeService,
        endpoint_dir: impl Into<PathBuf>,
        admit: F,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(u16) -> Result<(), String>,
    {
        Self::start_with_options_admitted(runtime, endpoint_dir, DoorOptions::default(), admit)
            .await
    }

    pub async fn start_with_options(
        runtime: RuntimeService,
        endpoint_dir: impl Into<PathBuf>,
        options: DoorOptions,
    ) -> anyhow::Result<Self> {
        Self::start_with_options_admitted(runtime, endpoint_dir, options, |_| Ok(())).await
    }

    async fn start_with_options_admitted<F>(
        runtime: RuntimeService,
        endpoint_dir: impl Into<PathBuf>,
        options: DoorOptions,
        admit: F,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(u16) -> Result<(), String>,
    {
        let endpoint_dir = endpoint_dir.into();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let token = door::random_token();
        std::fs::create_dir_all(&endpoint_dir)?;
        admit(port).map_err(anyhow::Error::msg)?;
        publish_endpoint(&endpoint_dir, &token, port)?;
        let (shutdown_tx, _) = watch::channel(false);
        let (closing_tx, _) = watch::channel(false);
        let (closed_tx, _) = watch::channel(false);
        let (push_tx, _) = broadcast::channel::<String>(16);
        let (status_tx, _) = watch::channel(0u64);
        let shared = Arc::new(DoorShared {
            runtime: runtime.clone(),
            endpoint_dir: endpoint_dir.clone(),
            port,
            token: token.clone(),
            shutdown_tx,
            closing_tx,
            closed_tx,
            shutdown_error: Mutex::new(None),
            push_tx,
            connections: Mutex::new(Vec::new()),
            handlers: Mutex::new(Vec::new()),
            status_tx,
            gui: Mutex::new(GuiState::default()),
            ui_timeout: options.ui_timeout,
            next_connection: AtomicU64::new(1),
        });
        let events = runtime.subscribe();
        let status_handle = tokio::spawn(status_loop(Arc::clone(&shared)));
        let event_handle = tokio::spawn(event_loop(Arc::clone(&shared), events));
        let accept_handle = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        tokio::spawn(manager_loop(
            Arc::clone(&shared),
            accept_handle,
            event_handle,
            status_handle,
        ));
        Ok(Self {
            shared,
            port,
            token,
            endpoint_dir,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn endpoint_dir(&self) -> &Path {
        &self.endpoint_dir
    }

    /// Alias for [`Self::endpoint_dir`].
    pub fn dir(&self) -> &Path {
        &self.endpoint_dir
    }

    /// Ask the host to stop gracefully and wait until clients are closed, the
    /// runtime stopped and the endpoint was unpublished. Returns the runtime
    /// shutdown error, if one occurred.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.shared.shutdown_tx.send_replace(true);
        self.wait().await
    }

    /// Wait for the graceful shutdown started by the `shutdown` command (or
    /// [`Self::shutdown`]) to complete.
    pub async fn wait(&self) -> anyhow::Result<()> {
        let mut closed = self.shared.closed_tx.subscribe();
        wait_true(&mut closed).await;
        self.shared
            .shutdown_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .map_or(Ok(()), |error| Err(anyhow::anyhow!(error)))
    }
}

/// Start the door and wait until it shuts down. T14's `serve` calls this after
/// it has acquired host ownership and started/recovered the runtime.
pub async fn serve(
    runtime: RuntimeService,
    endpoint_dir: impl Into<PathBuf>,
) -> anyhow::Result<()> {
    let server = DoorServer::start(runtime, endpoint_dir).await?;
    server.wait().await
}

/// Publish the token first, then the port, both private. On a port-write
/// failure remove only the token we just wrote.
fn publish_endpoint(dir: &Path, token: &str, port: u16) -> std::io::Result<()> {
    let token_path = door::token_file_in(dir);
    let port_path = door::port_file_in(dir);
    door::write_private(&token_path, token)?;
    door::restrict_perms(&token_path);
    if let Err(error) = door::write_private(&port_path, &format!("{port}\n")) {
        let _ = std::fs::remove_file(&token_path);
        return Err(error);
    }
    door::restrict_perms(&port_path);
    Ok(())
}

/// Remove only files whose contents still name this host's port/token; a
/// foreign publication is left untouched.
fn unpublish_endpoint(dir: &Path, token: &str, port: u16) {
    let ours = |path: &Path, expected: &str| {
        std::fs::read_to_string(path).is_ok_and(|current| current.trim() == expected)
    };
    let port_path = door::port_file_in(dir);
    if ours(&port_path, &port.to_string()) {
        let _ = std::fs::remove_file(port_path);
    }
    let token_path = door::token_file_in(dir);
    if ours(&token_path, token) {
        let _ = std::fs::remove_file(token_path);
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) -> bool {
    loop {
        if *rx.borrow() {
            return true;
        }
        if rx.changed().await.is_err() {
            return false;
        }
    }
}

/// Pause after a failed accept before listening again.
const ACCEPT_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

async fn accept_loop(listener: TcpListener, shared: Arc<DoorShared>) {
    let mut shutdown = shared.shutdown_tx.subscribe();
    loop {
        tokio::select! {
            biased;
            _ = wait_true(&mut shutdown) => break,
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        // A failed accept (an aborted connection, no free file
                        // descriptor) is about that connection, not the
                        // listener: ending the loop would leave a live host
                        // nobody can reach. The pause keeps a lasting shortage
                        // from spinning.
                        tracing::warn!("door accept failed, still listening: {error}");
                        tokio::time::sleep(ACCEPT_RETRY_PAUSE).await;
                        continue;
                    }
                };
                let push_rx = shared.push_tx.subscribe();
                let closing_rx = shared.closing_tx.subscribe();
                let task_shared = Arc::clone(&shared);
                let handle = tokio::spawn(connection_loop(stream, task_shared, push_rx, closing_rx));
                if let Ok(mut connections) = shared.connections.lock() {
                    connections.push(handle);
                }
            }
        }
    }
    drop(listener);
}

/// The one graceful-stop manager: stop accepting, let the runtime persist runs
/// and stop children, then close clients with `subscribe-closed`, unpublish
/// only our endpoint and mark the door closed.
async fn manager_loop(
    shared: Arc<DoorShared>,
    accept_task: JoinHandle<()>,
    event_task: JoinHandle<()>,
    status_task: JoinHandle<()>,
) {
    let mut shutdown = shared.shutdown_tx.subscribe();
    wait_true(&mut shutdown).await;
    let _ = accept_task.await;
    let result = shared.runtime.shutdown().await;
    event_task.abort();
    let _ = event_task.await;
    status_task.abort();
    let _ = status_task.await;
    shared.closing_tx.send_replace(true);
    abort_handlers(&shared).await;
    let handles = {
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *connections)
    };
    // One overall deadline for all connections, not a fresh timeout per
    // client: a hostile/broken peer must not stretch shutdown linearly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for mut handle in handles {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() || timeout(remaining, &mut handle).await.is_err() {
            handle.abort();
            let _ = handle.await;
        }
    }
    unpublish_endpoint(&shared.endpoint_dir, &shared.token, shared.port);
    if let Err(error) = result {
        *shared
            .shutdown_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
    }
    shared.closed_tx.send_replace(true);
}

/// Hidden background sessions suppress raw harness content, but approval and
/// question asks/resolutions are the protocol-4 ask contract Station needs.
fn hidden_background_ask_event(event: &HarnessEvent) -> bool {
    matches!(
        event,
        HarnessEvent::PermissionAsked { .. }
            | HarnessEvent::PermissionReplied { .. }
            | HarnessEvent::QuestionAsked { .. }
            | HarnessEvent::QuestionResolved { .. }
    )
}

/// The hidden-session harness methods Station may call to show or answer ask
/// cards. Everything else stays hidden (`not-found: session ...`).
fn hidden_session_ask_method(method: &str) -> bool {
    matches!(
        method,
        "reply_permission" | "reply_form" | "permissions" | "forms"
    )
}

/// Turn runtime events into protocol push frames. Status pushes are rebuilt
/// from the runtime snapshot so the door never maintains a second projection.
async fn event_loop(shared: Arc<DoorShared>, events: EventReceiver<RuntimeEvent>) {
    let mut progress_seen: HashMap<String, Option<String>> = HashMap::new();
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(_) => {
                shared.shutdown_tx.send_replace(true);
                break;
            }
        };
        match event {
            RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped) => {
                shared.shutdown_tx.send_replace(true);
                break;
            }
            RuntimeEvent::Harness { harness, event, .. } => {
                if !hidden_background_ask_event(&event)
                    && protocol::harness_event_session(&event)
                        .is_some_and(|session| shared.runtime.is_session_hidden(&harness, session))
                {
                    // Hidden background sessions are internal to their run:
                    // transcript/message/part/status content never reaches the
                    // door, while run-state/progress still does. Ask lifecycle
                    // events are allowed through so an attached client can
                    // show and resolve approval/question cards (protocol-4
                    // cross-app ask contract).
                    continue;
                }
                let frame = protocol::harness_event_frame(&harness, &event);
                let _ = shared.push_tx.send(frame.to_string());
                if harness_status_changes(&event) {
                    notify_status(&shared);
                }
            }
            RuntimeEvent::Session(_) | RuntimeEvent::Lifecycle(_) => {
                notify_status(&shared);
            }
            RuntimeEvent::Run(run_event) => {
                let (record, submitted) = match run_event {
                    RunEvent::Submitted(record) => (record, true),
                    RunEvent::Updated(record) => (record, false),
                };
                let run = record.id.as_str().to_string();
                let previous = progress_seen.insert(run.clone(), record.last_progress.clone());
                let mut state = serde_json::to_value(protocol::run_snapshot(&record))
                    .unwrap_or_else(|_| json!({}));
                state["event"] = json!("run-state");
                let _ = shared.push_tx.send(state.to_string());
                if !submitted || previous.is_none() {
                    let progress = json!({
                        "event": "run-progress",
                        "run": run,
                        "state": record.state.as_wire(),
                        "harness": record.harness.as_str(),
                        "session": record.session.as_ref().map(SessionId::as_str),
                        "background": record.background,
                        "accepted": record.accepted,
                        "sent": record.sent,
                        "progress": record.last_progress,
                        "updated_at": record.updated_ms,
                    });
                    let _ = shared.push_tx.send(progress.to_string());
                }
                notify_status(&shared);
            }
            RuntimeEvent::Ask(event) => {
                let _ = shared
                    .push_tx
                    .send(protocol::ask_event_frame(&event).to_string());
                notify_status(&shared);
            }
        }
    }
}

fn harness_status_changes(event: &crate::harness::HarnessEvent) -> bool {
    matches!(
        event,
        crate::harness::HarnessEvent::Connected
            | crate::harness::HarnessEvent::Disconnected { .. }
            | crate::harness::HarnessEvent::Exited
            | crate::harness::HarnessEvent::Health(_)
            | crate::harness::HarnessEvent::SessionCreated { .. }
            | crate::harness::HarnessEvent::SessionChanged { .. }
            | crate::harness::HarnessEvent::SessionDeleted { .. }
            | crate::harness::HarnessEvent::SessionStatus { .. }
    )
}

fn notify_status(shared: &DoorShared) {
    shared.status_tx.send_modify(|generation| {
        *generation = generation.wrapping_add(1);
    });
}

/// Rebuild and broadcast status off the runtime-event loop. The watch carries
/// only the latest generation, so a burst of events coalesces naturally, and a
/// slow harness health read cannot delay run terminal pushes.
async fn status_loop(shared: Arc<DoorShared>) {
    let mut status_rx = shared.status_tx.subscribe();
    loop {
        if status_rx.changed().await.is_err() {
            break;
        }
        if let Ok(status) = build_status(&shared).await {
            let frame = json!({"event": "status", "data": status});
            let _ = shared.push_tx.send(frame.to_string());
        }
    }
}

async fn abort_handlers(shared: &DoorShared) {
    let handles = {
        let mut handlers = shared
            .handlers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *handlers)
    };
    for handle in &handles {
        handle.abort();
    }
    for handle in handles {
        let _ = handle.await;
    }
}

fn spawn_line_reader(
    mut reader: BufReader<OwnedReadHalf>,
) -> (mpsc::Receiver<String>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<String>(64);
    let handle = tokio::spawn(async move {
        while let Some(line) = read_line(&mut reader).await {
            if tx.send(line).await.is_err() {
                return;
            }
        }
    });
    (rx, handle)
}

/// One NDJSON line; `None` drops the connection (EOF, error or over the cap).
async fn read_line(reader: &mut BufReader<OwnedReadHalf>) -> Option<String> {
    let mut limited = reader.take(MAX_LINE as u64 + 1);
    let mut line = String::new();
    match limited.read_line(&mut line).await {
        Ok(0) => None,
        Ok(_) if line.len() > MAX_LINE => None,
        Ok(_) => Some(line),
        Err(_) => None,
    }
}

async fn write_pump(mut write: OwnedWriteHalf, mut lines: mpsc::Receiver<String>) {
    while let Some(line) = lines.recv().await {
        // The client drops the whole connection over a longer line; losing one
        // push is the smaller loss. Answers were bounded before they got here.
        if line.len() >= MAX_LINE {
            tracing::warn!(
                bytes = line.len(),
                "a door push over the line limit was not sent"
            );
            continue;
        }
        let broken = write.write_all(line.as_bytes()).await.is_err()
            || write.write_all(b"\n").await.is_err()
            || write.flush().await.is_err();
        if broken {
            return;
        }
    }
}

async fn close_connection(
    lines_tx: mpsc::Sender<String>,
    reader: JoinHandle<()>,
    mut writer: JoinHandle<()>,
    shared: &DoorShared,
    flush_writer: bool,
) {
    reader.abort();
    prune_handlers(shared);
    drop(lines_tx);
    if flush_writer {
        if timeout(Duration::from_secs(5), &mut writer).await.is_err() {
            writer.abort();
            let _ = writer.await;
        }
    } else {
        // The client is gone; do not keep its connection task alive waiting
        // for detached request handlers that still hold a lines sender.
        writer.abort();
        let _ = writer.await;
    }
}

fn prune_handlers(shared: &DoorShared) {
    let mut handlers = shared
        .handlers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    handlers.retain(|handle| !handle.is_finished());
}

async fn connection_loop(
    stream: TcpStream,
    shared: Arc<DoorShared>,
    mut push_rx: broadcast::Receiver<String>,
    mut closing_rx: watch::Receiver<bool>,
) {
    let _ = stream.set_nodelay(true);
    let (read, write) = stream.into_split();
    let (lines_tx, lines_rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(write_pump(write, lines_rx));
    let (mut lines_in, reader) = spawn_line_reader(BufReader::new(read));
    let connection_id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
    let alive = Arc::new(AtomicBool::new(true));
    let _guard = ConnectionGuard {
        shared: Arc::clone(&shared),
        connection_id,
        alive: Arc::clone(&alive),
    };

    // Auth handshake: exactly one auth line, then NDJSON forever. An auth
    // failure answers `{"ok":false,"error":"auth"}` and closes.
    let first = tokio::select! {
        biased;
        _ = wait_true(&mut closing_rx) => None,
        line = lines_in.recv() => line,
    };
    let Some(line) = first else {
        close_connection(lines_tx, reader, writer, &shared, true).await;
        return;
    };
    let authed = serde_json::from_str::<Value>(&line)
        .ok()
        .and_then(|value| {
            value
                .get("auth")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|provided| token_matches(&provided, &shared.token));
    if !authed {
        let _ = lines_tx
            .send(json!({"ok": false, "error": "auth"}).to_string())
            .await;
        close_connection(lines_tx, reader, writer, &shared, true).await;
        return;
    }
    if lines_tx
        .send(json!({"ok": true}).to_string())
        .await
        .is_err()
    {
        close_connection(lines_tx, reader, writer, &shared, false).await;
        return;
    }

    let subscriptions = Arc::new(Mutex::new(Vec::<Subscription>::new()));
    loop {
        tokio::select! {
            biased;
            _ = wait_true(&mut closing_rx) => {
                let closed = json!({
                    "event": "subscribe-closed",
                    "reason": "app shutting down",
                });
                let _ = lines_tx.send(closed.to_string()).await;
                break;
            }
            pushed = push_rx.recv() => {
                match pushed {
                    Ok(text) => {
                        if forward_push(&text, &subscriptions, &lines_tx).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if *closing_rx.borrow() {
                            continue;
                        }
                        let overflow = json!({
                            "event": "subscribe-overflow",
                            "error": "event stream lagged; resubscribe",
                        });
                        if lines_tx.send(overflow.to_string()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = lines_in.recv() => {
                let Some(line) = incoming else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let parsed = match serde_json::from_str::<Value>(&line) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        let frame = door::answer_frame(0, Err(format!("invalid: bad frame: {error}")));
                        if lines_tx.send(frame.to_string()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let Some(object) = parsed.as_object() else {
                    let frame = door::answer_frame(0, Err("invalid: frame must be an object".into()));
                    if lines_tx.send(frame.to_string()).await.is_err() {
                        break;
                    }
                    continue;
                };
                let Some(id) = object.get("id").and_then(Value::as_u64) else {
                    let frame = door::answer_frame(0, Err("invalid: missing or invalid id".into()));
                    if lines_tx.send(frame.to_string()).await.is_err() {
                        break;
                    }
                    continue;
                };
                if object.contains_key("ok") {
                    let frame = door::answer_frame(id, Err("invalid: reserved field ok".into()));
                    if lines_tx.send(frame.to_string()).await.is_err() {
                        break;
                    }
                    continue;
                }
                let Some(command) = object
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|command| !command.is_empty()) else {
                    let frame = door::answer_frame(id, Err("invalid: cmd is required".into()));
                    if lines_tx.send(frame.to_string()).await.is_err() {
                        break;
                    }
                    continue;
                };
                let command = command.to_string();
                let task_shared = Arc::clone(&shared);
                let task_lines = lines_tx.clone();
                let task_subscriptions = Arc::clone(&subscriptions);
                let task_connection_id = connection_id;
                let task_alive = Arc::clone(&alive);
                {
                    let mut handlers = shared
                        .handlers
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    handlers.retain(|handle| !handle.is_finished());
                    handlers.push(tokio::spawn(async move {
                        handle_request(
                            id,
                            command,
                            parsed,
                            task_shared,
                            task_lines,
                            task_subscriptions,
                            task_connection_id,
                            task_alive,
                        )
                        .await;
                    }));
                }
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    // Release the GUI attachment's writer sender and fail pending UI calls
    // before a host-shutdown writer flush: the attachment state itself holds
    // a lines sender, so waiting for the writer first would deadlock until the
    // shutdown deadline.
    detach_gui(&shared, connection_id);
    let host_closing = *closing_rx.borrow();
    close_connection(lines_tx, reader, writer, &shared, host_closing).await;
}

/// Returns Err when the connection writer is gone.
async fn forward_push(
    text: &str,
    subscriptions: &Mutex<Vec<Subscription>>,
    lines_tx: &mpsc::Sender<String>,
) -> Result<(), ()> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        lines_tx.send(text.to_string()).await.map_err(|_| ())?;
        return Ok(());
    };
    let event = value.get("event").and_then(Value::as_str).unwrap_or("");
    if event == "status" || event == "subscribe-closed" || event == "subscribe-overflow" {
        lines_tx.send(text.to_string()).await.map_err(|_| ())?;
        return Ok(());
    }
    let subscriptions = subscriptions
        .lock()
        .map(|subscriptions| subscriptions.clone())
        .unwrap_or_default();
    let harness_event = event == "harness-event";
    let run_event = event == "run-state" || event == "run-progress";
    if !harness_event && !run_event {
        lines_tx.send(text.to_string()).await.map_err(|_| ())?;
        return Ok(());
    }
    for subscription in subscriptions {
        if frame_matches(&subscription, &value, harness_event, run_event) {
            let mut frame = value.clone();
            frame["subscription"] = json!(subscription.id);
            lines_tx.send(frame.to_string()).await.map_err(|_| ())?;
        }
    }
    Ok(())
}

fn frame_matches(
    subscription: &Subscription,
    frame: &Value,
    harness_event: bool,
    run_event: bool,
) -> bool {
    if let Some(harness) = &subscription.harness
        && frame.get("harness").and_then(Value::as_str) != Some(harness.as_str())
    {
        return false;
    }
    if let Some(session) = &subscription.session
        && frame.get("session").and_then(Value::as_str) != Some(session.as_str())
    {
        return false;
    }
    if let Some(run) = &subscription.run {
        if harness_event {
            return false;
        }
        if frame.get("run").and_then(Value::as_str) != Some(run.as_str()) {
            return false;
        }
    }
    harness_event || run_event
}

async fn handle_request(
    id: u64,
    command: String,
    request: Value,
    shared: Arc<DoorShared>,
    lines: mpsc::Sender<String>,
    subscriptions: Arc<Mutex<Vec<Subscription>>>,
    connection_id: u64,
    connection_alive: Arc<AtomicBool>,
) {
    let is_shutdown = command == CMD_SHUTDOWN;
    let result = dispatch_command(
        &command,
        id,
        &request,
        &shared,
        &subscriptions,
        connection_id,
        connection_alive,
        &lines,
    )
    .await;
    let _ = lines.send(bounded_answer(id, result)).await;
    if is_shutdown {
        // The answer is queued on this connection's writer before the manager
        // starts runtime shutdown and closes connections.
        shared.shutdown_tx.send_replace(true);
    }
}

/// The answer line, never longer than the client accepts. Stored attachments
/// ride a transcript as data URLs, so a few screenshots can outgrow the line:
/// the oldest ones give up their bytes first and keep their names. Anything
/// still too long becomes a named error, which leaves the connection up.
fn bounded_answer(id: u64, result: Result<Value, String>) -> String {
    let mut answer = door::answer_frame(id, result);
    let mut line = answer.to_string();
    if line.len() < MAX_LINE {
        return line;
    }
    let mut excess = line.len() - (MAX_LINE - 1);
    let mut emptied = 0usize;
    'trim: for message in answer
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        for part in message
            .get_mut("parts")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(url) = part.pointer_mut("/payload/url") else {
                continue;
            };
            let Some(bytes) = url
                .as_str()
                .filter(|url| url.starts_with("data:"))
                .map(str::len)
            else {
                continue;
            };
            *url = json!("");
            emptied += 1;
            excess = excess.saturating_sub(bytes);
            if excess == 0 {
                break 'trim;
            }
        }
    }
    if emptied > 0 {
        line = answer.to_string();
        if line.len() < MAX_LINE {
            tracing::info!(emptied, "a long transcript answer left out attachment data");
            return line;
        }
    }
    tracing::warn!(
        bytes = line.len(),
        "a door answer over the line limit was refused"
    );
    door::answer_frame(
        id,
        Err(format!(
            "unavailable: the answer is larger than the door's {} MB limit",
            MAX_LINE / (1024 * 1024)
        )),
    )
    .to_string()
}

async fn dispatch_command(
    command: &str,
    id: u64,
    request: &Value,
    shared: &Arc<DoorShared>,
    subscriptions: &Arc<Mutex<Vec<Subscription>>>,
    connection_id: u64,
    connection_alive: Arc<AtomicBool>,
    lines: &mpsc::Sender<String>,
) -> Result<Value, String> {
    match command {
        cmd::PING => Ok(json!({"version": PROTOCOL, "app": protocol::APP})),
        cmd::STATUS => build_status(shared).await,
        cmd::MODELS => {
            let harness = optional_harness(request)?;
            let refresh = optional_bool(request, "refresh")?.unwrap_or(false);
            models_for(shared, harness, refresh, request).await
        }
        cmd::RUN_PROMPT => run_prompt(shared, request).await,
        cmd::RUN => run_snapshot_command(shared, request).await,
        cmd::RUNS => runs_command(shared, request).await,
        cmd::CANCEL => cancel_command(shared, request, connection_id).await,
        cmd::HARNESS => harness_command(shared, request).await,
        cmd::SUBSCRIBE => subscribe_command(id, request, subscriptions),
        cmd::UNSUBSCRIBE => unsubscribe_command(id, request, subscriptions),
        CMD_SETTINGS => {
            let settings = shared.runtime.settings().await.map_err(door_error)?;
            Ok(json!({"settings": settings}))
        }
        CMD_SETTINGS_SET => settings_set(shared, request).await,
        protocol::CMD_ASKS => asks_command(shared).await,
        CMD_SHUTDOWN => Ok(json!({"shutting_down": true})),
        CMD_GUI_ATTACH => gui_attach_command(shared, connection_id, connection_alive, lines).await,
        CMD_GUI_REPLY => gui_reply_command(shared, connection_id, request),
        cmd::OPEN_WORKSPACE | cmd::NEW_CHAT => proxy_ui_command(shared, id, command, request).await,
        protocol::CMD_OPEN_SESSION => open_session_command(shared, id, request).await,
        other => Err(format!("invalid: unknown command: {other}")),
    }
}

fn prune_stale_gui(gui: &mut GuiState) -> bool {
    if gui
        .attached
        .as_ref()
        .is_some_and(|attachment| !attachment.alive.load(Ordering::SeqCst))
    {
        gui.attached = None;
        gui.fail_pending(GUI_DISCONNECTED);
        true
    } else {
        false
    }
}

fn gui_attached(shared: &DoorShared) -> bool {
    let (attached, cleared) = {
        let mut gui = shared
            .gui
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cleared = prune_stale_gui(&mut gui);
        (gui.attached.is_some(), cleared)
    };
    if cleared {
        notify_status(shared);
    }
    attached
}

/// Clear the GUI attachment owned by `connection_id` and fail every pending
/// UI call with `GUI_DISCONNECTED`. Closing the GUI never signals shutdown.
fn detach_gui(shared: &DoorShared, connection_id: u64) {
    let detached = {
        let mut gui = shared
            .gui
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if gui
            .attached
            .as_ref()
            .is_some_and(|attachment| attachment.connection_id == connection_id)
        {
            gui.attached = None;
            gui.fail_pending(GUI_DISCONNECTED);
            true
        } else {
            false
        }
    };
    if detached {
        notify_status(shared);
    }
}

async fn gui_attach_command(
    shared: &Arc<DoorShared>,
    connection_id: u64,
    alive: Arc<AtomicBool>,
    lines: &mpsc::Sender<String>,
) -> Result<Value, String> {
    let cleared_stale;
    let focus_target = {
        let mut gui = shared
            .gui
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cleared_stale = prune_stale_gui(&mut gui);
        // Liveness is checked under the gui lock immediately before any
        // install/return: if the connection task already set alive=false and
        // detached, this handler cannot resurrect it; if it sets alive=false
        // after this point, its detach waits on this lock and clears us.
        if !alive.load(Ordering::SeqCst) {
            drop(gui);
            if cleared_stale {
                notify_status(shared);
            }
            return Err(GUI_REQUIRED.to_string());
        }
        match gui
            .attached
            .as_ref()
            .map(|attachment| attachment.connection_id)
        {
            Some(id) if id == connection_id => {
                return Ok(json!({"attached": true, "gui_attached": true}));
            }
            Some(old_id) => {
                let old_lines = gui
                    .attached
                    .as_ref()
                    .expect("checked attached")
                    .lines
                    .clone();
                Some((old_id, old_lines))
            }
            None => {
                gui.attached = Some(GuiAttachment {
                    connection_id,
                    lines: lines.clone(),
                    alive,
                });
                None
            }
        }
    };
    if let Some((old_id, old_lines)) = focus_target {
        let focus = protocol::focus_frame("gui-already-attached").to_string();
        match timeout(shared.ui_timeout, old_lines.send(focus)).await {
            Ok(Ok(())) => {
                // Focus was delivered to the live existing GUI.
            }
            Ok(Err(_)) => {
                // Only a closed receiver proves the old GUI's writer is gone.
                detach_gui(shared, old_id);
            }
            Err(_) => {
                // Slow/full writer: keep the live attachment. A dropped send
                // future delivers nothing, and the second attach still gets
                // the named already-attached error.
            }
        }
        return Err(GUI_ALREADY_ATTACHED.to_string());
    }
    notify_status(shared);
    if let Err(error) = shared.runtime.heal_orphaned_running_sessions().await {
        tracing::warn!("could not heal orphaned running sessions after GUI attach: {error}");
    }
    Ok(json!({"attached": true, "gui_attached": true}))
}

fn gui_reply_correlation(request: &Value) -> Result<String, String> {
    match request.get("correlation") {
        Some(Value::String(correlation)) if !correlation.trim().is_empty() => {
            Ok(correlation.trim().to_string())
        }
        Some(Value::Number(number)) if number.is_u64() => Ok(number.to_string()),
        _ => Err(invalid("correlation is required")),
    }
}

fn gui_reply_command(
    shared: &DoorShared,
    connection_id: u64,
    request: &Value,
) -> Result<Value, String> {
    let correlation = gui_reply_correlation(request)?;
    let mut gui = shared
        .gui
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if prune_stale_gui(&mut gui) {
        drop(gui);
        notify_status(shared);
        return Err(GUI_REQUIRED.to_string());
    }
    match gui.attached.as_ref() {
        None => return Err(GUI_REQUIRED.to_string()),
        Some(attachment) if attachment.connection_id != connection_id => {
            return Err(invalid(
                "gui-reply must come from the attached Warp Agent window",
            ));
        }
        Some(attachment) if !attachment.alive.load(Ordering::SeqCst) => {
            gui.attached = None;
            gui.fail_pending(GUI_DISCONNECTED);
            drop(gui);
            notify_status(shared);
            return Err(GUI_REQUIRED.to_string());
        }
        Some(_) => {}
    }
    let outcome: Result<Value, String> = match request.get("error") {
        Some(Value::String(error)) if !error.trim().is_empty() => Err(error.clone()),
        Some(Value::String(_)) | Some(Value::Null) | None => match request.get("result") {
            Some(result) => Ok(result.clone()),
            None => return Err(invalid("gui-reply requires result or error")),
        },
        Some(_) => return Err(invalid("error must be a string")),
    };
    let resolved = outcome.map(|value| {
        if value.is_object() || value.is_null() {
            value
        } else {
            json!({"result": value})
        }
    });
    let Some(pending) = gui.pending.remove(&correlation) else {
        return Err(format!("not-found: gui call {correlation}"));
    };
    drop(gui);
    let _ = pending.reply.send(resolved);
    Ok(json!({"correlation": correlation, "acknowledged": true}))
}

fn remove_pending_ui_call(shared: &DoorShared, correlation: &str) {
    let mut gui = shared
        .gui
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gui.pending.remove(correlation);
}

async fn open_session_command(
    shared: &Arc<DoorShared>,
    caller_id: u64,
    request: &Value,
) -> Result<Value, String> {
    let session = SessionId::new(required_string(request, "session")?);
    let harness = optional_string(request, "harness")?.map(HarnessId::new);
    // The window could only answer "ok" and then fail to read it.
    let known = shared
        .runtime
        .list_sessions()
        .await
        .map_err(door_error)?
        .iter()
        .any(|record| {
            record.id == session
                && harness
                    .as_ref()
                    .is_none_or(|harness| record.harness == *harness)
                && !shared
                    .runtime
                    .is_session_hidden(&record.harness, &record.id)
        });
    if !known && gui_attached(shared) {
        return Err(format!("not-found: session {session}"));
    }
    proxy_ui_command(shared, caller_id, protocol::CMD_OPEN_SESSION, request).await
}

async fn proxy_ui_command(
    shared: &Arc<DoorShared>,
    _caller_id: u64,
    command: &str,
    request: &Value,
) -> Result<Value, String> {
    let (correlation, connection_id, gui_lines, reply_rx) = {
        let mut gui = shared
            .gui
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cleared_stale = prune_stale_gui(&mut gui);
        let Some(attachment) = gui.attached.as_ref() else {
            drop(gui);
            if cleared_stale {
                notify_status(shared);
            }
            return Err(GUI_REQUIRED.to_string());
        };
        if !attachment.alive.load(Ordering::SeqCst) {
            gui.attached = None;
            gui.fail_pending(GUI_DISCONNECTED);
            drop(gui);
            notify_status(shared);
            return Err(GUI_REQUIRED.to_string());
        }
        let connection_id = attachment.connection_id;
        let lines = attachment.lines.clone();
        gui.next_call = gui.next_call.wrapping_add(1);
        let correlation = format!("gui-call-{}", gui.next_call);
        let (reply_tx, reply_rx) = oneshot::channel();
        gui.pending
            .insert(correlation.clone(), PendingUiCall { reply: reply_tx });
        (correlation, connection_id, lines, reply_rx)
    };
    let frame = protocol::gui_call_frame(&correlation, command, request);
    let outcome = timeout(shared.ui_timeout, async {
        if gui_lines.send(frame.to_string()).await.is_err() {
            remove_pending_ui_call(shared, &correlation);
            // Writer-side failure means the attached connection is unusable:
            // clear attachment so later UI commands are gui-required.
            detach_gui(shared, connection_id);
            return Err(GUI_DISCONNECTED.to_string());
        }
        match reply_rx.await {
            Ok(result) => result,
            Err(_) => {
                remove_pending_ui_call(shared, &correlation);
                Err(GUI_DISCONNECTED.to_string())
            }
        }
    })
    .await;
    match outcome {
        Ok(result) => result,
        Err(_) => {
            remove_pending_ui_call(shared, &correlation);
            Err(GUI_TIMEOUT.to_string())
        }
    }
}

fn door_error(error: ServiceError) -> String {
    match error {
        ServiceError::UnknownRun(run) => format!("not-found: run {run}"),
        ServiceError::UnknownSession { session, .. } => format!("not-found: session {session}"),
        ServiceError::UnknownAsk(ask) => format!("not-found: ask {ask}"),
        other => other.to_string(),
    }
}

fn invalid(message: impl Into<String>) -> String {
    format!("invalid: {}", message.into())
}

fn optional_string(request: &Value, key: &str) -> Result<Option<String>, String> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

fn optional_bool(request: &Value, key: &str) -> Result<Option<bool>, String> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("{key} must be a boolean"))),
    }
}

fn required_string(request: &Value, key: &str) -> Result<String, String> {
    optional_string(request, key)?.ok_or_else(|| invalid(format!("{key} is required")))
}

fn optional_harness(request: &Value) -> Result<Option<HarnessId>, String> {
    Ok(optional_string(request, "harness")?.map(HarnessId::new))
}

fn required_harness(params: &Value) -> Result<HarnessId, String> {
    Ok(HarnessId::new(required_string(params, "harness")?))
}

fn general_workspace() -> PathBuf {
    AppPaths::general_workspace_path()
}

fn normalized_workspace(path: &Path) -> PathBuf {
    if path == general_workspace().as_path() {
        general_workspace()
    } else {
        PathBuf::from(normalize_workspace_path(path))
    }
}

fn resolve_workspace(value: Option<&str>, require_exists: bool) -> Result<PathBuf, String> {
    match value.map(str::trim) {
        None | Some("") | Some("general") => Ok(general_workspace()),
        Some(path) => {
            let path = PathBuf::from(path);
            if require_exists && !path.exists() {
                return Err(invalid(format!(
                    "folder does not exist: {}",
                    path.display()
                )));
            }
            Ok(normalized_workspace(&path))
        }
    }
}

/// Resolve the instance/session directory for harness/model/status calls:
/// explicit `workspace`, then explicit `directory`, then the named session's
/// directory, then the first known workspace, then General.
async fn command_directory(
    shared: &DoorShared,
    harness: &HarnessId,
    params: &Value,
) -> Result<Option<PathBuf>, String> {
    if let Some(workspace) = params.get("workspace") {
        if !workspace.is_null() {
            let workspace = workspace
                .as_str()
                .ok_or_else(|| invalid("workspace must be a string"))?;
            return resolve_workspace(Some(workspace), false).map(Some);
        }
    }
    if let Some(directory) = params.get("directory") {
        if !directory.is_null() {
            let directory = directory
                .as_str()
                .ok_or_else(|| invalid("directory must be a string"))?;
            if !directory.trim().is_empty() {
                return Ok(Some(normalized_workspace(Path::new(directory.trim()))));
            }
        }
    }
    if let Some(session) = optional_string(params, "session")? {
        let session = SessionId::new(session);
        if let Ok(record) = shared.runtime.get_session(harness, &session).await
            && let Some(directory) = record.directory
        {
            return Ok(Some(normalized_workspace(&directory)));
        }
    }
    if let Ok(workspaces) = shared.runtime.workspaces().await
        && let Some(first) = workspaces.first()
    {
        return Ok(Some(normalized_workspace(Path::new(&first.path))));
    }
    Ok(Some(general_workspace()))
}

async fn harness_metadata_list(
    shared: &DoorShared,
) -> Result<(Vec<HarnessMetadata>, AppSettings), String> {
    let metadata = shared.runtime.harnesses().await.map_err(door_error)?;
    let settings = shared.runtime.settings().await.map_err(door_error)?;
    Ok((metadata, settings))
}

async fn harness_json_list(shared: &DoorShared) -> Result<Vec<Value>, String> {
    let (metadata, settings) = harness_metadata_list(shared).await?;
    Ok(metadata
        .iter()
        .filter(|metadata| !matches!(metadata.availability, HarnessAvailability::Disabled))
        .map(|metadata| {
            protocol::harness_metadata_json(
                metadata,
                &settings.harness_executable(metadata.id.as_str()),
            )
        })
        .collect())
}

async fn ensure_harness(
    shared: &DoorShared,
    harness: &HarnessId,
) -> Result<(HarnessMetadata, Vec<HarnessMetadata>), String> {
    let (metadata, _) = harness_metadata_list(shared).await?;
    let found = metadata
        .iter()
        .find(|metadata| &metadata.id == harness)
        .cloned()
        .ok_or_else(|| format!("unknown: harness {harness}"))?;
    if matches!(found.availability, HarnessAvailability::Disabled) {
        return Err(format!("disabled: harness {harness} is disabled"));
    }
    Ok((found, metadata))
}

async fn hidden_session_set(
    shared: &DoorShared,
) -> Result<BTreeSet<(HarnessId, SessionId)>, String> {
    Ok(shared
        .runtime
        .hidden_sessions()
        .await
        .map_err(door_error)?
        .into_iter()
        .collect())
}

async fn models_for(
    shared: &DoorShared,
    requested: Option<HarnessId>,
    refresh: bool,
    request: &Value,
) -> Result<Value, String> {
    if refresh && requested.is_none() {
        return Err(invalid("refresh requires a harness"));
    }
    let (metadata, _) = harness_metadata_list(shared).await?;
    if let Some(harness) = &requested {
        let found = metadata.iter().find(|metadata| &metadata.id == harness);
        match found {
            None => return Err(format!("unknown: harness {harness}")),
            Some(metadata) if matches!(metadata.availability, HarnessAvailability::Disabled) => {
                return Err(format!("disabled: harness {harness} is disabled"));
            }
            Some(_) => {}
        }
        let directory = command_directory(shared, harness, request).await?;
        let cache = shared.runtime.model_cache().await.map_err(door_error)?;
        if refresh || !cache.iter().any(|model| &model.harness == harness) {
            shared
                .runtime
                .refresh_models(harness, directory.as_deref())
                .await
                .map_err(door_error)?;
        }
    } else {
        let cache = shared.runtime.model_cache().await.map_err(door_error)?;
        if cache.is_empty() {
            // A no-harness request is a cache lookup; when the cache is empty,
            // try the runtime default once, but keep the answer useful (empty
            // catalog + enabled harnesses) if that backend is unavailable.
            let default = shared.runtime.runtime_defaults().harness;
            let directory = command_directory(shared, &default, request).await?;
            let _ = shared
                .runtime
                .refresh_models(&default, directory.as_deref())
                .await;
        }
    }
    let cache = shared.runtime.model_cache().await.map_err(door_error)?;
    let (metadata, _) = harness_metadata_list(shared).await?;
    Ok(protocol::models_payload(
        &cache,
        requested.as_ref(),
        &metadata,
    ))
}

async fn run_prompt(shared: &DoorShared, request: &Value) -> Result<Value, String> {
    let attachments = call::attachments(request).map_err(invalid)?;
    let prompt_text = match request.get("prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => (!text.trim().is_empty()).then(|| text.to_string()),
        Some(_) => return Err(invalid("prompt must be a string")),
    };
    // Optional composer slash routing: a command object `{name, text}` (or a
    // command name string with optional `command_text`), or a skill id string
    // with optional `skill_text`. Both stay additive on protocol-4.
    let skill = match request.get("skill") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.trim().is_empty() => {
            let text = match request.get("skill_text") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(_) => return Err(invalid("skill_text must be a string")),
            };
            Some(crate::harness::CommandRun {
                name: id.trim().to_string(),
                text,
            })
        }
        Some(_) => return Err(invalid("skill must be a non-empty string")),
    };
    let command = call::optional_command(request).map_err(invalid)?;
    if command.is_some() && skill.is_some() {
        return Err(invalid("specify either command or skill, not both"));
    }
    let prompt_text = match prompt_text {
        Some(text) => text,
        None if !attachments.is_empty() || command.is_some() || skill.is_some() => String::new(),
        None => return Err(invalid("prompt is required")),
    };
    let session = optional_string(request, "session")?.map(SessionId::new);
    let mut harness = optional_string(request, "harness")?.map(HarnessId::new);
    if harness.is_none() {
        if let Some(session) = &session {
            let sessions = shared.runtime.list_sessions().await.map_err(door_error)?;
            let Some(record) = sessions.iter().find(|record| {
                &record.id == session
                    && !shared
                        .runtime
                        .is_session_hidden(&record.harness, &record.id)
            }) else {
                return Err(format!("not-found: session {session}"));
            };
            harness = Some(record.harness.clone());
        } else {
            harness = Some(shared.runtime.runtime_defaults().harness);
        }
    }
    let harness = harness.expect("harness resolved above");
    let session_record = if let Some(session) = &session {
        let record = shared
            .runtime
            .get_session(&harness, session)
            .await
            .map_err(door_error)?;
        if shared.runtime.is_session_hidden(&harness, session) {
            return Err(format!("not-found: session {session}"));
        }
        Some(record)
    } else {
        None
    };
    let defaults = shared.runtime.runtime_defaults();
    let model = optional_string(request, "model")?.or(defaults.model.clone());
    let mut variant = optional_string(request, "variant")?;
    if variant.is_none() && defaults.variant_highest {
        if let Some(model_key) = model.as_deref()
            && let Ok(cache) = shared.runtime.model_cache().await
            && let Some(entry) = cache
                .iter()
                .find(|entry| entry.harness == harness && entry.key == model_key)
            && let Some(highest) = entry
                .variants
                .iter()
                .max_by_key(|variant| crate::variant_rank(variant))
        {
            variant = Some(highest.clone());
        }
    }
    let variant = variant.or(defaults.variant.clone());
    let agent = optional_string(request, "agent")?.or(defaults.agent.clone());
    let background = optional_bool(request, "background")?.unwrap_or(false);
    let idempotency = match request.get("idempotency") {
        None | Some(Value::Null) => None,
        Some(Value::String(key)) => Some(key.clone()),
        Some(_) => return Err(invalid("idempotency must be a string")),
    };
    let explicit_workspace = match request.get("workspace") {
        None | Some(Value::Null) => None,
        Some(Value::String(workspace)) => Some(resolve_workspace(Some(workspace), true)?),
        Some(_) => return Err(invalid("workspace must be a string")),
    };
    let session_directory = session_record
        .as_ref()
        .and_then(|record| record.directory.as_deref())
        .map(normalized_workspace);
    let workspace = if let Some(session_directory) = session_directory {
        if let Some(explicit_workspace) = &explicit_workspace
            && explicit_workspace != &session_directory
        {
            return Err(invalid(format!(
                "workspace does not match the session directory {}",
                session_directory.display()
            )));
        }
        Some(session_directory)
    } else if explicit_workspace.is_some() {
        explicit_workspace
    } else if session.is_some() {
        // App-scoped session without a folder: let the runtime keep its
        // app-scoped key rather than inventing a workspace.
        None
    } else {
        Some(general_workspace())
    };
    let choice = ModelChoice {
        model: model.clone(),
        agent: agent.clone(),
        variant: variant.clone(),
    };
    let prompt = Prompt {
        text: prompt_text,
        choice,
        background,
        attachments,
        command,
        skill,
    };
    let mut submit = match session {
        Some(session) => {
            crate::runtime::RunPromptRequest::follow_up(harness.clone(), workspace, session, prompt)
        }
        None => crate::runtime::RunPromptRequest::new(harness.clone(), workspace, prompt),
    };
    submit = submit.with_background(background);
    if let Some(key) = idempotency {
        submit = submit.with_idempotency_key(key);
    }
    let record = shared
        .runtime
        .submit_prompt(submit)
        .await
        .map_err(door_error)?;
    Ok(json!({
        "run": record.id.as_str(),
        "state": record.state.as_wire(),
    }))
}

async fn run_snapshot_command(shared: &DoorShared, request: &Value) -> Result<Value, String> {
    let run = required_string(request, "run")?;
    let record = shared
        .runtime
        .get_run(&RunId::new(run))
        .await
        .map_err(door_error)?;
    serde_json::to_value(protocol::run_snapshot(&record))
        .map_err(|error| invalid(format!("run snapshot: {error}")))
}

async fn runs_command(shared: &DoorShared, request: &Value) -> Result<Value, String> {
    let limit = match request.get("limit") {
        None | Some(Value::Null) => DEFAULT_RUNS_LIMIT,
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or_else(|| invalid("limit must be a non-negative integer"))?
            as usize,
        Some(_) => return Err(invalid("limit must be a non-negative integer")),
    };
    let mut runs = shared.runtime.list_runs().await.map_err(door_error)?;
    if limit != 0 && runs.len() > limit {
        runs.truncate(limit);
    }
    let summaries: Vec<protocol::RunSummary> = runs.iter().map(protocol::run_summary).collect();
    Ok(json!({"runs": summaries}))
}

async fn cancel_command(
    shared: &DoorShared,
    request: &Value,
    connection_id: u64,
) -> Result<Value, String> {
    let run = required_string(request, "run")?;
    let client_kind = {
        let gui = shared.gui.lock().unwrap_or_else(|p| p.into_inner());
        if gui
            .attached
            .as_ref()
            .is_some_and(|g| g.connection_id == connection_id)
        {
            "attached-gui"
        } else {
            "non-gui-door-client"
        }
    };
    tracing::info!(run = %run, connection_id, client_kind, "door cancel command received");
    let record = shared
        .runtime
        .cancel_run(&RunId::new(run))
        .await
        .map_err(door_error)?;
    let cancelled = record.cancel_requested || record.state == RunState::Cancelled;
    Ok(json!({
        "run": record.id.as_str(),
        "cancelled": cancelled,
        "state": record.state.as_wire(),
    }))
}

async fn harness_command(shared: &DoorShared, request: &Value) -> Result<Value, String> {
    let raw_method = request
        .get("method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|method| !method.is_empty())
        .ok_or_else(|| invalid("method is required"))?
        .to_string();
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err(invalid("params must be an object"));
    }
    let method = raw_method.replace('-', "_");
    let special = matches!(
        method.as_str(),
        "metadata"
            | "list_harnesses"
            | "status"
            | "models"
            | "sessions"
            | "session"
            | "health"
            | "start"
            | "stop"
            | "mcp_set"
            | "create"
            | "fork"
            | "rename"
            | "delete"
    );
    if !special && !call::known(&method) {
        return Err(format!("unsupported: harness method {raw_method}"));
    }
    match method.as_str() {
        "metadata" | "list_harnesses" | "status" => {
            Ok(json!({"harnesses": harness_json_list(shared).await?}))
        }
        "models" => {
            let harness = required_harness(&params)?;
            let refresh = optional_bool(&params, "refresh")?.unwrap_or(false);
            models_for(shared, Some(harness), refresh, &params).await
        }
        "sessions" => {
            let filter = optional_string(&params, "harness")?.map(HarnessId::new);
            let hidden = hidden_session_set(shared).await?;
            let sessions = shared.runtime.list_sessions().await.map_err(door_error)?;
            let sessions: Vec<Value> = sessions
                .iter()
                .filter(|record| {
                    !hidden.contains(&(record.harness.clone(), record.id.clone()))
                        && filter
                            .as_ref()
                            .is_none_or(|harness| &record.harness == harness)
                })
                .map(protocol::session_record_json)
                .collect();
            Ok(json!({"sessions": sessions}))
        }
        "session" => {
            let session = SessionId::new(required_string(&params, "session")?);
            let harness = optional_string(&params, "harness")?.map(HarnessId::new);
            let hidden = hidden_session_set(shared).await?;
            let record = if let Some(harness) = harness {
                let record = shared
                    .runtime
                    .get_session(&harness, &session)
                    .await
                    .map_err(door_error)?;
                if hidden.contains(&(record.harness.clone(), record.id.clone())) {
                    return Err(format!("not-found: session {session}"));
                }
                record
            } else {
                let sessions = shared.runtime.list_sessions().await.map_err(door_error)?;
                sessions
                    .into_iter()
                    .find(|record| {
                        record.id == session
                            && !hidden.contains(&(record.harness.clone(), record.id.clone()))
                    })
                    .ok_or_else(|| format!("not-found: session {session}"))?
            };
            Ok(protocol::session_record_json(&record))
        }
        "health" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let health = shared
                .runtime
                .health(&harness, directory.as_deref())
                .await
                .map_err(door_error)?;
            Ok(call::health_json(&health))
        }
        "start" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            shared
                .runtime
                .start_harness(&harness, directory.as_deref())
                .await
                .map_err(door_error)?;
            Ok(json!({"ok": true}))
        }
        "stop" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            shared
                .runtime
                .stop_harness(&harness, directory.as_deref())
                .await
                .map_err(door_error)?;
            Ok(json!({"ok": true}))
        }
        "mcp_set" => {
            let harness = required_harness(&params)?;
            let enabled = optional_bool(&params, "enabled")?
                .ok_or_else(|| invalid("enabled is required for mcp_set"))?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let report = shared
                .runtime
                .set_mcp_enabled(&harness, directory.as_deref(), enabled)
                .await
                .map_err(door_error)?;
            Ok(json!({
                "ok": true,
                "servers": report.servers,
                "changed": report.changed,
            }))
        }
        "create" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let parsed = Call::parse("create", &params, directory.as_deref())
                .map_err(|error| invalid(error))?;
            let Call::Create { mut spec } = parsed else {
                return Err(invalid("create parameters"));
            };
            spec.directory = spec.directory.map(|path| normalized_workspace(&path));
            // `create` is external by default (Flow and other cross-app
            // clients). A GUI that opens a draft session for a slash command
            // passes `"ownership": "runtime"` so the runtime keeps that
            // session promptable and visible to the GUI's run-prompt path.
            let ownership = match params.get("ownership") {
                None | Some(Value::Null) => SessionOwnership::External,
                Some(Value::String(value)) if value == "external" => SessionOwnership::External,
                Some(Value::String(value)) if value == "runtime" => SessionOwnership::Runtime,
                Some(_) => return Err(invalid("ownership must be \"external\" or \"runtime\"")),
            };
            let record = shared
                .runtime
                .create_session_with_ownership(&harness, directory.as_deref(), spec, ownership)
                .await
                .map_err(door_error)?;
            Ok(protocol::session_record_json(&record))
        }
        "fork" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let parsed = Call::parse("fork", &params, directory.as_deref())
                .map_err(|error| invalid(error))?;
            let Call::Fork { session, before } = parsed else {
                return Err(invalid("fork parameters"));
            };
            if shared.runtime.is_session_hidden(&harness, &session) {
                return Err(format!("not-found: session {session}"));
            }
            let parent = shared
                .runtime
                .get_session(&harness, &session)
                .await
                .map_err(door_error)?;
            let record = shared
                .runtime
                .fork_session_with_ownership(
                    &harness,
                    directory.as_deref(),
                    &session,
                    before.as_deref(),
                    parent.ownership,
                )
                .await
                .map_err(door_error)?;
            Ok(protocol::session_record_json(&record))
        }
        "rename" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let parsed = Call::parse("rename", &params, directory.as_deref())
                .map_err(|error| invalid(error))?;
            let Call::Rename { session, title } = parsed else {
                return Err(invalid("rename parameters"));
            };
            if shared.runtime.is_session_hidden(&harness, &session) {
                return Err(format!("not-found: session {session}"));
            }
            shared
                .runtime
                .rename_session(&harness, directory.as_deref(), &session, &title)
                .await
                .map_err(door_error)?;
            Ok(json!({"ok": true}))
        }
        "delete" => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            let parsed = Call::parse("delete", &params, directory.as_deref())
                .map_err(|error| invalid(error))?;
            let Call::Delete { session } = parsed else {
                return Err(invalid("delete parameters"));
            };
            if shared.runtime.is_session_hidden(&harness, &session) {
                return Err(format!("not-found: session {session}"));
            }
            shared
                .runtime
                .delete_session(&harness, directory.as_deref(), &session)
                .await
                .map_err(door_error)?;
            Ok(json!({"ok": true}))
        }
        _ => {
            let harness = required_harness(&params)?;
            ensure_harness(shared, &harness).await?;
            let directory = command_directory(shared, &harness, &params).await?;
            if let Some(session) = optional_string(&params, "session")? {
                let hidden = shared
                    .runtime
                    .is_session_hidden(&harness, &SessionId::new(session.clone()));
                if hidden && !hidden_session_ask_method(&method) {
                    return Err(format!("not-found: session {session}"));
                }
            }
            shared
                .runtime
                .call(&harness, directory.as_deref(), &method, &params)
                .await
                .map_err(door_error)
        }
    }
}

async fn settings_set(shared: &DoorShared, request: &Value) -> Result<Value, String> {
    let raw = if let Some(settings) = request.get("settings") {
        if !settings.is_object() {
            return Err(invalid("settings must be an object"));
        }
        settings.clone()
    } else {
        let mut object = request.as_object().cloned().unwrap_or_default();
        object.remove("id");
        object.remove("cmd");
        if object.is_empty() {
            return Err(invalid("settings is required"));
        }
        Value::Object(object)
    };
    let default_shape = serde_json::to_value(AppSettings::default())
        .map_err(|error| invalid(format!("settings shape: {error}")))?;
    let default_shape = default_shape
        .as_object()
        .ok_or_else(|| invalid("settings shape is not an object"))?;
    let raw_object = raw
        .as_object()
        .ok_or_else(|| invalid("settings must be an object"))?;
    for key in default_shape.keys() {
        if !raw_object.contains_key(key) {
            return Err(invalid(format!("settings is incomplete: missing {key}")));
        }
    }
    let candidate: AppSettings =
        serde_json::from_value(raw).map_err(|error| invalid(format!("settings: {error}")))?;
    let saved = shared
        .runtime
        .set_settings(candidate)
        .await
        .map_err(door_error)?;
    Ok(json!({"settings": saved}))
}

fn subscribe_command(
    request_id: u64,
    request: &Value,
    subscriptions: &Arc<Mutex<Vec<Subscription>>>,
) -> Result<Value, String> {
    let id = match request.get("subscription") {
        None | Some(Value::Null) => request_id.to_string(),
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim().to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(_) => return Err(invalid("subscription must be a string")),
    };
    let harness = optional_string(request, "harness")?;
    let session = optional_string(request, "session")?;
    let run = match request.get("run") {
        None | Some(Value::Null) => None,
        Some(Value::String(run)) if !run.trim().is_empty() => Some(run.trim().to_string()),
        Some(_) => return Err(invalid("run filter must be a string")),
    };
    let subscription = Subscription {
        id: id.clone(),
        harness,
        session,
        run,
    };
    let mut guard = subscriptions
        .lock()
        .map_err(|_| "invalid: subscription state unavailable".to_string())?;
    guard.retain(|existing| existing.id != id);
    guard.push(subscription);
    Ok(json!({"subscription": id}))
}

fn unsubscribe_command(
    request_id: u64,
    request: &Value,
    subscriptions: &Arc<Mutex<Vec<Subscription>>>,
) -> Result<Value, String> {
    let id = match request.get("subscription") {
        None | Some(Value::Null) => request_id.to_string(),
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim().to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(_) => return Err(invalid("subscription must be a string")),
    };
    let mut guard = subscriptions
        .lock()
        .map_err(|_| "invalid: subscription state unavailable".to_string())?;
    guard.retain(|existing| existing.id != id);
    Ok(json!({"subscription": id, "unsubscribed": true}))
}

async fn asks_command(shared: &Arc<DoorShared>) -> Result<Value, String> {
    let asks = shared.runtime.pending_asks().await.map_err(door_error)?;
    let policy = shared.runtime.auto_allow_policy();
    Ok(protocol::asks_payload(&asks, &policy))
}

async fn build_status(shared: &DoorShared) -> Result<Value, String> {
    let workspaces = shared.runtime.workspaces().await.map_err(door_error)?;
    let sessions = shared.runtime.list_sessions().await.map_err(door_error)?;
    let hidden = hidden_session_set(shared).await?;
    let sessions: Vec<SessionRecord> = sessions
        .into_iter()
        .filter(|session| !hidden.contains(&(session.harness.clone(), session.id.clone())))
        .collect();
    let running = shared
        .runtime
        .running_harnesses()
        .await
        .map_err(door_error)?;
    let runs = shared.runtime.list_runs().await.map_err(door_error)?;
    let harnesses = harness_json_list(shared).await?;
    let general = general_workspace();
    let general_text = general.to_string_lossy().into_owned();
    let general_normalized = normalized_workspace(&general)
        .to_string_lossy()
        .into_owned();
    let workspaces: Vec<Value> = workspaces
        .iter()
        .map(|workspace| {
            let is_general = workspace.path == general_text || workspace.path == general_normalized;
            let name = if is_general {
                "General".to_string()
            } else {
                Path::new(&workspace.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| workspace.path.clone())
            };
            let workspace_sessions: Vec<&SessionRecord> = sessions
                .iter()
                .filter(|session| {
                    session.directory.as_ref().is_some_and(|directory| {
                        normalize_workspace_path(directory) == workspace.path
                    })
                })
                .collect();
            let connected = running.iter().any(|metadata| {
                metadata
                    .directory
                    .as_ref()
                    .is_some_and(|directory| normalize_workspace_path(directory) == workspace.path)
            });
            let running_sessions = workspace_sessions
                .iter()
                .filter(|session| session.running)
                .count();
            let sessions: Vec<Value> = workspace_sessions
                .iter()
                .map(|session| {
                    json!({
                        "id": session.id.as_str(),
                        "title": session.title,
                        "harness": session.harness.as_str(),
                        "running": session.running,
                        "ownership": protocol::ownership_wire(session.ownership),
                        // Lineage and timestamps are additive fields: a
                        // subagent session must stay out of the sidebar while
                        // still reachable from its parent's Agents section.
                        "parent": session.parent.as_ref().map(SessionId::as_str),
                        "origin": match session.origin {
                            Some(crate::oc::SessionOrigin::Subagent) => Some("subagent"),
                            None => None,
                        },
                        "updated_ms": session.updated_ms,
                        "created_ms": session.created_ms,
                    })
                })
                .collect();
            json!({
                "path": workspace.path,
                "name": name,
                "general": is_general,
                "connected": connected,
                "running": running_sessions,
                "sessions": sessions,
            })
        })
        .collect();
    let runs_summary = protocol::run_counts(&runs);
    let asks = shared.runtime.pending_asks().await.map_err(door_error)?;
    let auto_allow = shared.runtime.auto_allow_policy();
    Ok(json!({
        "workspaces": workspaces,
        "harnesses": harnesses,
        "gui_attached": gui_attached(shared),
        "pid": std::process::id(),
        "runs": runs_summary.clone(),
        // Additive alias for clients that prefer the explicit summary name;
        // `runs` stays the compact counts object (never a prompt/transcript).
        "run_summary": runs_summary,
        // Pending ask snapshot + runtime auto-allow policy, for attached GUIs
        // and cross-app ask clients. Only the ask contract, never transcripts.
        "asks": protocol::asks_payload(&asks, &auto_allow),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessRegistry;
    use crate::runtime::{RuntimePaths, RuntimeService};
    use std::collections::HashMap;
    use std::time::Duration;

    fn test_shared(tag: &str, ui_timeout: Duration, gui: GuiState) -> Arc<DoorShared> {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-door-unit-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("unit scratch root");
        let runtime = RuntimeService::with_paths(
            HarnessRegistry::new(),
            RuntimePaths::under(root.join("state")),
        );
        test_shared_from_runtime(root, runtime, ui_timeout, gui)
    }

    fn test_shared_from_runtime(
        root: PathBuf,
        runtime: RuntimeService,
        ui_timeout: Duration,
        gui: GuiState,
    ) -> Arc<DoorShared> {
        let (shutdown_tx, _) = watch::channel(false);
        let (closing_tx, _) = watch::channel(false);
        let (closed_tx, _) = watch::channel(false);
        let (push_tx, _) = broadcast::channel::<String>(16);
        let (status_tx, _) = watch::channel(0u64);
        Arc::new(DoorShared {
            runtime,
            endpoint_dir: root,
            port: 0,
            token: "unit-token".into(),
            shutdown_tx,
            closing_tx,
            closed_tx,
            shutdown_error: Mutex::new(None),
            push_tx,
            connections: Mutex::new(Vec::new()),
            handlers: Mutex::new(Vec::new()),
            status_tx,
            gui: Mutex::new(gui),
            ui_timeout,
            next_connection: AtomicU64::new(1),
        })
    }

    #[tokio::test]
    async fn gui_attach_heals_an_orphaned_running_session() {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-door-heal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let state_root = root.join("state");
        std::fs::create_dir_all(state_root.join("runs")).expect("scratch runs dir");
        std::fs::write(
            state_root.join("runtime.json"),
            json!({
                "schema_version": 1,
                "workspaces": [],
                "sessions": [{
                    "id": "s-stale",
                    "harness": "fake",
                    "workspace": null,
                    "title": "Stale chat",
                    "running": true,
                    "ownership": "runtime",
                    "created_ms": 1,
                    "updated_ms": 2
                }],
                "runs": [{
                    "run": "run-stale",
                    "owner": "runtime",
                    "harness": "fake",
                    "workspace": null,
                    "session": "s-stale",
                    "state": "failed",
                    "background": false,
                    "cancel_requested": false,
                    "created_ms": 1,
                    "updated_ms": 2
                }],
                "idempotency": {}
            })
            .to_string(),
        )
        .expect("runtime fixture");
        std::fs::write(
            state_root.join("runs").join("run-stale.json"),
            json!({
                "schema_version": 1,
                "run": "run-stale",
                "owner": "runtime",
                "harness": "fake",
                "prompt": {
                    "text": "",
                    "choice": {},
                    "background": false,
                    "attachments": [],
                    "command": null
                },
                "state": "failed",
                "session": "s-stale",
                "new_session": {
                    "title": null,
                    "parent": null,
                    "directory": null,
                    "choice": {}
                },
                "created_ms": 1,
                "updated_ms": 2,
                "error": "send timeout"
            })
            .to_string(),
        )
        .expect("run fixture");

        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-stale");
        let runtime =
            RuntimeService::with_paths(HarnessRegistry::new(), RuntimePaths::under(state_root));
        assert!(
            runtime
                .get_session(&harness, &session)
                .await
                .expect("loaded session")
                .running,
            "the fixture starts with a stale running row"
        );
        let shared = test_shared_from_runtime(
            root,
            runtime,
            Duration::from_millis(40),
            GuiState::default(),
        );
        let alive = Arc::new(AtomicBool::new(true));
        let (lines, _rx) = mpsc::channel(1);
        gui_attach_command(&shared, 1, alive, &lines)
            .await
            .expect("attach succeeds");
        assert!(
            !shared
                .runtime
                .get_session(&harness, &session)
                .await
                .expect("session after attach")
                .running,
            "a successful attach heals a row referenced only by terminal runs"
        );
    }

    #[test]
    fn status_clears_a_stale_attachment_without_a_ui_command() {
        let alive = Arc::new(AtomicBool::new(false));
        let (lines, _rx) = mpsc::channel(4);
        let shared = test_shared(
            "stale",
            Duration::from_millis(50),
            GuiState {
                attached: Some(GuiAttachment {
                    connection_id: 1,
                    lines,
                    alive,
                }),
                pending: HashMap::new(),
                next_call: 0,
            },
        );
        assert!(!gui_attached(&shared), "a dead attachment is not attached");
        assert!(
            shared.gui.lock().unwrap().attached.is_none(),
            "the stale attachment is cleared under the gui lock"
        );
    }

    #[tokio::test]
    async fn focus_timeout_keeps_a_live_attachment() {
        let old_alive = Arc::new(AtomicBool::new(true));
        let (old_lines, _old_rx) = mpsc::channel::<String>(1);
        old_lines
            .try_send("fill-writer-channel".into())
            .expect("channel has one slot");
        let shared = test_shared(
            "focus-timeout",
            Duration::from_millis(40),
            GuiState {
                attached: Some(GuiAttachment {
                    connection_id: 1,
                    lines: old_lines,
                    alive: old_alive,
                }),
                pending: HashMap::new(),
                next_call: 0,
            },
        );
        let new_alive = Arc::new(AtomicBool::new(true));
        let (new_lines, _new_rx) = mpsc::channel(1);
        let result = gui_attach_command(&shared, 2, new_alive, &new_lines).await;
        assert_eq!(result.unwrap_err(), GUI_ALREADY_ATTACHED);
        let gui = shared.gui.lock().unwrap();
        assert_eq!(
            gui.attached
                .as_ref()
                .map(|attachment| attachment.connection_id),
            Some(1),
            "a slow/full live writer is not detached"
        );
        drop(gui);
        assert!(gui_attached(&shared));
    }

    #[tokio::test]
    async fn focus_send_error_clears_only_the_closed_old_attachment() {
        let old_alive = Arc::new(AtomicBool::new(true));
        let (old_lines, old_rx) = mpsc::channel::<String>(1);
        drop(old_rx);
        let shared = test_shared(
            "focus-closed",
            Duration::from_millis(40),
            GuiState {
                attached: Some(GuiAttachment {
                    connection_id: 1,
                    lines: old_lines,
                    alive: old_alive,
                }),
                pending: HashMap::new(),
                next_call: 0,
            },
        );
        let new_alive = Arc::new(AtomicBool::new(true));
        let (new_lines, _new_rx) = mpsc::channel(1);
        let result = gui_attach_command(&shared, 2, new_alive, &new_lines).await;
        assert_eq!(result.unwrap_err(), GUI_ALREADY_ATTACHED);
        assert!(shared.gui.lock().unwrap().attached.is_none());
    }

    #[tokio::test]
    async fn proxied_ui_send_failure_detaches_the_gui() {
        let alive = Arc::new(AtomicBool::new(true));
        let (lines, rx) = mpsc::channel::<String>(1);
        drop(rx);
        let shared = test_shared(
            "send-failure",
            Duration::from_millis(40),
            GuiState {
                attached: Some(GuiAttachment {
                    connection_id: 1,
                    lines,
                    alive,
                }),
                pending: HashMap::new(),
                next_call: 0,
            },
        );
        let request = json!({"id": 7, "cmd": "open-workspace", "path": "/tmp/work"});
        let result = proxy_ui_command(&shared, 7, "open-workspace", &request).await;
        assert_eq!(result.unwrap_err(), GUI_DISCONNECTED);
        assert!(
            shared.gui.lock().unwrap().attached.is_none(),
            "a writer-side send failure detaches the GUI"
        );
        assert!(!gui_attached(&shared));
        let again = proxy_ui_command(&shared, 8, "new-chat", &request).await;
        assert_eq!(again.unwrap_err(), GUI_REQUIRED);
    }

    #[tokio::test]
    async fn attach_never_installs_a_dead_connection() {
        let shared = test_shared(
            "dead-attach",
            Duration::from_millis(40),
            GuiState::default(),
        );
        let alive = Arc::new(AtomicBool::new(false));
        let (lines, _rx) = mpsc::channel(1);
        assert!(gui_attach_command(&shared, 1, alive, &lines).await.is_err());
        assert!(shared.gui.lock().unwrap().attached.is_none());
    }

    #[tokio::test]
    async fn mcp_set_requires_enabled_before_ensuring_a_harness_and_accepts_hyphen_alias() {
        let shared = test_shared(
            "mcp-set-invalid",
            Duration::from_millis(40),
            GuiState::default(),
        );
        for method in ["mcp_set", "mcp-set"] {
            let error = harness_command(
                &shared,
                &json!({"method": method, "params": {"harness": "missing"}}),
            )
            .await
            .expect_err("missing enabled must be refused");
            assert!(
                error.contains("invalid:") && error.contains("enabled"),
                "{method}: {error}"
            );
        }
        let error = harness_command(
            &shared,
            &json!({"method": "mcp_set", "params": {"harness": "missing", "enabled": true}}),
        )
        .await
        .expect_err("an unknown harness still fails after valid params");
        assert!(error.contains("unknown: harness missing"), "{error}");
    }
}
