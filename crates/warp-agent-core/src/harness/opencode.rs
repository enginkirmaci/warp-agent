//! opencode v1 through the harness interface.
//!
//! This is a behaviour-preserving extraction of the app's existing client: one
//! managed `opencode serve` per workspace, attach-to-healthy, the 25 s
//! readiness wait, the SSE pump with the reconnect ladder, the REST catalogs
//! and the idle stop. The net thread's host owns one instance per workspace
//! and forwards this adapter's typed stream; the store reads only that, never
//! the transport module.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender, unbounded};
use serde_json::Value;

use super::bridge::history_from_stored;
use super::interface::Harness;
use super::shared::{PendingApprovals, filediffs, form_answers, partition_commands};
use super::types::*;
use crate::oc::{
    ApiClient, ExitProbe, HealthProbe, RECONNECT_INITIAL, RECONNECT_MAX, RECONNECT_MAX_ATTEMPTS,
    RECONNECT_RESET_AFTER, ServerProcess, child_exited, find_free_port, looks_like_login,
    read_question_request,
};

const HEALTH_POLL: Duration = Duration::from_secs(10);

/// End-to-end deadline for each HTTP call made by recovery/live probes. A
/// wedged opencode server must not hold the adapter lock for the normal
/// 60 s REST timeout and make Stop wait behind it.
const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(3);

/// The abort request's own deadline. It stays below the runtime's interrupt
/// wait (5 s): when the abort times out the blocking worker releases the
/// adapter mutex before the runtime's timeout orphans it, so Stop/Steer cannot
/// end up queued behind a leaked 60 s REST call.
const ABORT_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

/// The draft placeholder the app gives a new tile before the server names it.
/// opencode only auto-titles a session created without an explicit `title`, so
/// this placeholder is left off the create request (B7).
const DRAFT_TITLE: &str = "New chat";

/// The title to send on `POST /session`: only a real title rides along; the
/// draft placeholder and a blank title are omitted so the server can name the
/// chat after its first prompt.
fn create_title(title: Option<&str>) -> Option<&str> {
    title.filter(|title| {
        let trimmed = title.trim();
        !trimmed.is_empty() && trimmed != DRAFT_TITLE
    })
}

/// Strict terminal proof for opencode v1's transcript. The last message in the
/// session must be an assistant message after the recorded prompt with real
/// text, a completed timestamp and no tool parts. A final answer has no tool
/// call step of its own; stopping at an intermediate step message would cut a
/// turn short when the service died between steps.
fn terminal_assistant_proof(
    history: &[HistoryMessage],
    request: &TurnObservationRequest,
) -> Option<(String, Option<String>)> {
    let prompt_index = super::observation::matching_prompt_index(history, request)?;
    let last = history.last()?;
    if last.message.role != MessageRole::Assistant || last.message.completed_ms.is_none() {
        return None;
    }
    if last.message.error.is_some() {
        return None;
    }
    if last
        .parts
        .iter()
        .any(|part| matches!(part.payload, PartPayload::Tool(_)))
    {
        return None;
    }
    let last_index = history.len() - 1;
    if last_index <= prompt_index {
        return None;
    }
    // A later user message belongs to a different turn.
    if history[prompt_index + 1..last_index]
        .iter()
        .any(|message| message.message.role == MessageRole::User)
    {
        return None;
    }
    let text: String = last
        .parts
        .iter()
        .filter_map(|part| match &part.payload {
            PartPayload::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.trim().is_empty() {
        return None;
    }
    Some((text, Some(last.message.id.clone())))
}

/// How often the exit watcher checks the owned child handle / verified
/// identity. A dead server must surface as unavailable within this window, not
/// after the much slower HTTP health cadence or the SSE reconnect ladder.
const EXIT_POLL: Duration = Duration::from_millis(150);

/// What every surface says while the SSE pump has no live stream. The pump
/// keeps retrying at this state; nothing reports "ready" until it reattaches.
const STREAM_DOWN: &str = "event stream is down";

/// One failed attach decided as a ladder step.
///
/// The ladder has a fixed shape the pump must not drift from: it backs off to
/// `RECONNECT_MAX`, it reports at most `RECONNECT_MAX_ATTEMPTS`, and it never
/// stops retrying. Pure so a unit test can pin all three without a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LadderStep {
    /// The attempt number to report, capped at the ladder's own maximum so a
    /// long outage does not print an ever-climbing count.
    reported: u32,
    /// Whether this failure is past the ladder's patience.
    down: bool,
    /// Seconds the pump waits before the next attach.
    delay: Duration,
}

impl LadderStep {
    /// `elapsed` is how long the stream that just dropped had stayed up.
    fn after_failure(attempts: u32, delay: Duration, elapsed: Duration) -> Self {
        let (attempts, delay) = if elapsed >= RECONNECT_RESET_AFTER {
            (0, RECONNECT_INITIAL)
        } else {
            (attempts, delay)
        };
        let attempts = attempts.saturating_add(1);
        Self {
            reported: attempts.min(RECONNECT_MAX_ATTEMPTS),
            down: attempts >= RECONNECT_MAX_ATTEMPTS,
            delay: (delay * 2).min(RECONNECT_MAX),
        }
    }

    fn event(self) -> HarnessEvent {
        if self.down {
            HarnessEvent::Disconnected {
                reason: Some(STREAM_DOWN.into()),
            }
        } else {
            HarnessEvent::Reconnecting {
                attempt: self.reported,
            }
        }
    }

    fn reason(self) -> &'static str {
        if self.down {
            STREAM_DOWN
        } else {
            "opencode event stream is reconnecting"
        }
    }
}

/// How the managed `opencode serve` child is launched. The registry carries
/// this spec, so the registry and the adapter share one definition.
///
/// Cold starts on a slow Windows machine (npm shim, antivirus scanning, disk)
/// need much more than the old 25 s; the company build may additionally stop
/// at an interactive login page before it serves health, which the longer
/// `auth_timeout` lets a person finish instead of killing the child.
pub(crate) fn launch_spec() -> LaunchSpec {
    LaunchSpec {
        args: launch_args,
        env: launch_env,
        readiness: Readiness::HttpHealth,
        timeout: Duration::from_secs(60),
        auth_timeout: Duration::from_secs(240),
        capture_line: None,
        timeout_message: "opencode serve did not become healthy within 60 s.",
    }
}

/// True when a send failed in the connect phase (nothing reached the server).
fn is_connect_blip(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|error| error.is_connect())
}

fn launch_args(port: u16) -> Vec<String> {
    [
        "serve".to_string(),
        "--hostname".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ]
    .to_vec()
}

fn launch_env() -> Vec<(&'static str, &'static str)> {
    vec![("OPENCODE_CONFIG_CONTENT", crate::oc::ASK_CONFIG)]
}

/// The managed opencode v1 adapter.
pub struct OpenCodeV1Harness {
    id: HarnessId,
    config: HarnessConfig,
    runtime: tokio::runtime::Runtime,
    process: Option<ServerProcess>,
    client: Option<ApiClient>,
    health: Arc<Mutex<HarnessHealth>>,
    /// Why the SSE pump has no live stream, when it has none: the pump owns
    /// this and the periodic HTTP health poll must not overrule it, or a
    /// healthy process would read "ready" over a dead event stream.
    stream_down: Arc<Mutex<Option<&'static str>>>,
    tx: Sender<HarnessEvent>,
    rx: Receiver<HarnessEvent>,
    stop: Option<Sender<()>>,
    pump: Option<tokio::task::JoinHandle<()>>,
    health_task: Option<tokio::task::JoinHandle<()>>,
    exit_task: Option<tokio::task::JoinHandle<()>>,
    /// Set by the exit watcher (or an explicit stop). The stream pump and the
    /// HTTP health loop must never overwrite the "exited" health with "ready"
    /// after the child is gone.
    exited: Arc<AtomicBool>,
    pending: Arc<PendingApprovals>,
    last_model: Arc<Mutex<HashMap<SessionId, String>>>,
    /// Live status observed from the event stream. Fresh and reconnecting
    /// adapters start unknown; v1 has no server pull that proves a session
    /// idle, so recovery treats unknown conservatively.
    session_status: Arc<Mutex<HashMap<SessionId, SessionState>>>,
    /// Per-session send generation. `interrupt` bumps it, so an old message
    /// POST that fails after the abort drops its error instead of failing the
    /// next (steered) turn in the same session.
    send_epochs: Arc<Mutex<HashMap<SessionId, u64>>>,
}

impl OpenCodeV1Harness {
    pub fn new(config: HarnessConfig) -> Self {
        let (tx, rx) = unbounded();
        Self {
            id: HarnessId::new("opencode"),
            config,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
            process: None,
            client: None,
            health: Arc::new(Mutex::new(HarnessHealth {
                state: HealthState::Starting,
                detail: None,
            })),
            stream_down: Arc::new(Mutex::new(None)),
            tx,
            rx,
            stop: None,
            pump: None,
            health_task: None,
            exit_task: None,
            exited: Arc::new(AtomicBool::new(false)),
            pending: PendingApprovals::new(),
            last_model: Arc::new(Mutex::new(HashMap::new())),
            session_status: Arc::new(Mutex::new(HashMap::new())),
            send_epochs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn client(&self) -> Result<ApiClient, HarnessError> {
        self.client
            .clone()
            .ok_or_else(|| HarnessError::Unavailable("opencode is not running".into()))
    }

    fn block_on<T>(
        &self,
        future: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> Result<T, HarnessError> {
        self.runtime
            .block_on(future)
            .map_err(|err| HarnessError::Failed(format!("{err:#}")))
    }

    fn set_health(&self, state: HarnessHealth) {
        *self.health.lock().expect("health lock") = state;
    }

    fn session_summary(&self, info: crate::oc::SessionInfo) -> SessionSummary {
        SessionSummary {
            id: SessionId::new(info.id),
            title: info.title,
            parent: info.parent_id.map(SessionId::new),
            directory: self.config.directory.clone(),
            updated_ms: info.updated_ms,
            created_ms: info.created_ms,
            running: info.running,
            origin: info.origin,
        }
    }

    fn spawn_pump(&mut self, client: ApiClient, stop_rx: Receiver<()>) {
        let tx = self.tx.clone();
        let health = Arc::clone(&self.health);
        let pending = Arc::clone(&self.pending);
        let stream_down = Arc::clone(&self.stream_down);
        let session_status = Arc::clone(&self.session_status);
        let exited = Arc::clone(&self.exited);
        let stream_state = Arc::new(Mutex::new(V1StreamState::default()));
        let task = self.runtime.spawn(async move {
            let mut attempts = 0u32;
            let mut delay = RECONNECT_INITIAL;
            loop {
                let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
                let started = Instant::now();
                let on_event = {
                    let tx = tx.clone();
                    let pending = Arc::clone(&pending);
                    let session_status = Arc::clone(&session_status);
                    let stream_state = Arc::clone(&stream_state);
                    move |event: Value| {
                        let typed = {
                            let mut state = stream_state.lock().expect("v1 stream state");
                            translate_stream_event(&event, &mut state)
                        };
                        if let Some(typed) = typed {
                            if let HarnessEvent::SessionStatus { session, state } = &typed {
                                session_status
                                    .lock()
                                    .expect("v1 session status")
                                    .insert(session.clone(), *state);
                            }
                            pending.observe(&typed);
                            let _ = tx.try_send(typed);
                        }
                    }
                };
                let on_attached = {
                    let tx = tx.clone();
                    let health = Arc::clone(&health);
                    let stream_down = Arc::clone(&stream_down);
                    let session_status = Arc::clone(&session_status);
                    let exited = Arc::clone(&exited);
                    move || {
                        let mut guard = health.lock().expect("health");
                        if exited.load(Ordering::SeqCst) {
                            return;
                        }
                        session_status.lock().expect("v1 session status").clear();
                        *stream_down.lock().expect("stream state") = None;
                        *guard = HarnessHealth::ready();
                        drop(guard);
                        tracing::info!("opencode v1 event stream attached");
                        let _ = tx.try_send(HarnessEvent::Connected);
                    }
                };
                let result = tokio::select! {
                    _ = stop_rx.recv() => return,
                    result = client.stream_events(on_event, on_attached, cancel_rx) => result,
                };
                drop(cancel_tx);
                if let Err(err) = result {
                    tracing::warn!("opencode event stream dropped: {err:#}");
                }
                if exited.load(Ordering::SeqCst) {
                    return;
                }
                // The ladder never gives up. A pump that returned would leave
                // the HTTP health poll saying "ready" over a chat that can no
                // longer receive a token: the app looks connected and behaves
                // frozen. Past `RECONNECT_MAX_ATTEMPTS` the pump keeps retrying
                // at `RECONNECT_MAX`, the adapter's health reads unavailable,
                // and the stream is reported as down (not as one more
                // reconnecting attempt) so the chat head can say so.
                let step = LadderStep::after_failure(attempts, delay, started.elapsed());
                attempts = step.reported;
                delay = step.delay;
                session_status.lock().expect("v1 session status").clear();
                {
                    let mut guard = health.lock().expect("health");
                    if exited.load(Ordering::SeqCst) {
                        return;
                    }
                    *stream_down.lock().expect("stream state") = Some(step.reason());
                    *guard = HarnessHealth::unavailable(step.reason());
                }
                // a capped attempt repeats unchanged on every later failure,
                // so the store's transition check stops rewriting its note
                let _ = tx.try_send(step.event());
                loop {
                    if exited.load(Ordering::SeqCst) {
                        return;
                    }
                    tokio::select! {
                        _ = stop_rx.recv() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    if exited.load(Ordering::SeqCst) {
                        return;
                    }
                    let healthy = tokio::select! {
                        _ = stop_rx.recv() => return,
                        healthy = client.healthy() => healthy,
                    };
                    if exited.load(Ordering::SeqCst) {
                        return;
                    }
                    if healthy {
                        break;
                    }
                    delay = (delay * 2).min(RECONNECT_MAX);
                }
                delay = (delay * 2).min(RECONNECT_MAX);
            }
        });
        self.pump = Some(task);
    }

    /// Watch the owned child handle (spawned) or verified persisted identity
    /// (adopted) on a short cadence. When the process is gone this is the
    /// single owner of the transition to `Exited`: health becomes unavailable
    /// immediately and the pump/HTTP loops stop overwriting it.
    fn spawn_exit_watch(&mut self, stop_rx: Receiver<()>, exit_probe: ExitProbe) {
        let tx = self.tx.clone();
        let health = Arc::clone(&self.health);
        let exited = Arc::clone(&self.exited);
        let task = self.runtime.spawn(async move {
            loop {
                if exited.load(Ordering::SeqCst) {
                    return;
                }
                if child_exited(&exit_probe) {
                    exited.store(true, Ordering::SeqCst);
                    *health.lock().expect("health") = HarnessHealth::unavailable("opencode exited");
                    let _ = tx.try_send(HarnessEvent::Exited);
                    return;
                }
                tokio::select! {
                    _ = stop_rx.recv() => return,
                    _ = tokio::time::sleep(EXIT_POLL) => {}
                }
            }
        });
        self.exit_task = Some(task);
    }

    fn spawn_health(&mut self, client: ApiClient, stop_rx: Receiver<()>) {
        let tx = self.tx.clone();
        let health = Arc::clone(&self.health);
        let stream_down = Arc::clone(&self.stream_down);
        let exited = Arc::clone(&self.exited);
        let task = self.runtime.spawn(async move {
            loop {
                if exited.load(Ordering::SeqCst) {
                    return;
                }
                // the first probe runs before the wait: a start that already
                // lost its child reports it, and the gauge fills immediately
                let probe = tokio::select! {
                    _ = stop_rx.recv() => return,
                    probe = client.health_probe() => probe,
                };
                if exited.load(Ordering::SeqCst) {
                    return;
                }
                // HTTP health and the event stream are two different facts:
                // a process answering /global/health over a dead SSE stream is
                // the "connected but frozen" state the stream-down latch
                // exists to prevent
                let down = *stream_down.lock().expect("stream state");
                let state = match (probe, down) {
                    (HealthProbe::Ready, None) => HarnessHealth::ready(),
                    (HealthProbe::Ready, Some(reason)) => HarnessHealth::unavailable(reason),
                    (HealthProbe::AuthRequired(detail), _) => HarnessHealth::auth_required(detail),
                    (HealthProbe::Unavailable, _) => {
                        HarnessHealth::unavailable("opencode health check failed")
                    }
                };
                {
                    let mut guard = health.lock().expect("health");
                    if exited.load(Ordering::SeqCst) {
                        return;
                    }
                    *guard = state.clone();
                }
                let _ = tx.try_send(HarnessEvent::Health(state));
                tokio::select! {
                    _ = stop_rx.recv() => return,
                    _ = tokio::time::sleep(HEALTH_POLL) => {}
                }
            }
        });
        self.health_task = Some(task);
    }

    fn command_catalog(&self) -> Result<(Vec<Command>, Vec<Skill>), HarnessError> {
        let client = self.client()?;
        let commands = self.block_on(client.get_commands())?;
        Ok(partition_commands(commands))
    }

    /// Pull the server's pending questions for one session. The boolean is
    /// true only when the server answered, so callers can distinguish "no
    /// asks" from "the pull failed and only local SSE state is known".
    fn fetch_forms(&mut self, session: &SessionId) -> (Vec<FormRequest>, bool) {
        self.fetch_forms_within(session, Duration::from_secs(60))
    }

    fn fetch_forms_within(
        &mut self,
        session: &SessionId,
        timeout: Duration,
    ) -> (Vec<FormRequest>, bool) {
        // the server is authoritative for pending asks: the tracked set can
        // miss one that arrived while the event stream was down
        let Some(client) = self.client.clone() else {
            return (self.pending.forms_for(session), false);
        };
        match self.block_on(client.get_questions_within(timeout)) {
            Ok(requests) => {
                let forms: Vec<FormRequest> = super::bridge::form_requests(requests);
                for form in &forms {
                    self.pending.observe(&HarnessEvent::QuestionAsked {
                        request: form.clone(),
                    });
                }
                let mut forms: Vec<FormRequest> = forms
                    .into_iter()
                    .filter(|form| &form.session == session)
                    .collect();
                // keep any locally tracked ask the pull did not name
                for tracked in self.pending.forms_for(session) {
                    if !forms.iter().any(|form| form.id == tracked.id) {
                        forms.push(tracked);
                    }
                }
                (forms, true)
            }
            Err(_) => (self.pending.forms_for(session), false),
        }
    }

    /// Verify a session exists with a bounded HTTP call for probe/observation
    /// paths.
    fn probe_session(
        &mut self,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<(), HarnessError> {
        let client = self.client()?;
        let sessions = self.block_on(client.list_sessions_within(timeout))?;
        if sessions.iter().any(|info| info.id == session.as_str()) {
            Ok(())
        } else {
            Err(HarnessError::Unavailable(format!(
                "session {session} not found"
            )))
        }
    }

    /// Read a session's stored transcript within the probe deadline.
    fn probe_history(
        &mut self,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<Vec<HistoryMessage>, HarnessError> {
        let client = self.client()?;
        let messages = self.block_on(client.get_messages_within(session.as_str(), timeout))?;
        Ok(history_from_stored(session, messages))
    }
}

/// Time left before a probe's shared HTTP deadline, always leaving a small
/// positive slice so a spent budget fails fast instead of bouncing on reqwest's
/// zero-timeout rules.
fn remaining_until(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(50))
}

impl Harness for OpenCodeV1Harness {
    fn id(&self) -> HarnessId {
        self.id.clone()
    }

    fn scope(&self) -> Option<std::path::PathBuf> {
        self.config.directory.clone()
    }

    fn health(&self) -> HarnessHealth {
        self.health.lock().expect("health lock").clone()
    }

    fn start(&mut self) -> Result<(), HarnessError> {
        if self.client.is_some() {
            return Ok(());
        }
        let process = if let Some(reattach) = self.config.reattach.clone() {
            // Adoption seam: attach to the verified existing child, never
            // spawn. Health is adapter-owned verification.
            tracing::info!(
                "opencode v1 adopting managed child at {}",
                reattach.base_url
            );
            let client = ApiClient::new(&reattach.base_url);
            if !self.runtime.block_on(client.healthy()) {
                let detail = "adopted opencode endpoint is not healthy".to_string();
                self.set_health(HarnessHealth::unavailable(detail.clone()));
                return Err(HarnessError::Unavailable(detail));
            }
            ServerProcess::adopt(
                &reattach.base_url,
                reattach.token.clone(),
                reattach.identity,
            )
        } else {
            tracing::info!(
                "opencode v1 starting managed child for {}",
                self.config
                    .directory
                    .as_ref()
                    .map(|directory| directory.display().to_string())
                    .unwrap_or_else(|| ".".into())
            );
            let folder = self
                .config
                .directory
                .as_ref()
                .map(|directory| directory.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into());
            let port = find_free_port().map_err(|err| HarnessError::Failed(format!("{err:#}")))?;
            let result = self.runtime.block_on(ServerProcess::start(
                launch_spec(),
                &self.config.executable,
                &folder,
                port,
                |line| {
                    if looks_like_login(&line) {
                        tracing::info!("opencode: {line}");
                    } else {
                        tracing::debug!("opencode: {line}");
                    }
                },
            ));
            match result {
                Ok(process) => process,
                Err(err) => {
                    let detail = format!("{err:#}");
                    if let Some(reason) = detail.strip_prefix("auth-required: ") {
                        let reason = reason.trim().to_string();
                        self.set_health(HarnessHealth::auth_required(reason.clone()));
                        return Err(HarnessError::AuthRequired(reason));
                    }
                    self.set_health(HarnessHealth::unavailable(detail.clone()));
                    return Err(HarnessError::Failed(detail));
                }
            }
        };
        let client = ApiClient::new(&process.base_url);
        let exit_probe = process.exit_probe();
        self.process = Some(process);
        self.client = Some(client.clone());
        self.exited.store(false, Ordering::SeqCst);
        // a fresh start has no stream history: the first attach clears the
        // latch anyway, but the health poll must not read a stale "down" in
        // the gap before it
        *self.stream_down.lock().expect("stream state") = None;
        self.set_health(HarnessHealth::ready());
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        self.stop = Some(stop_tx);
        self.spawn_exit_watch(stop_rx.clone(), exit_probe);
        self.spawn_pump(client.clone(), stop_rx.clone());
        self.spawn_health(client, stop_rx);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), HarnessError> {
        if self.stop.is_none() && self.process.is_none() && self.client.is_none() {
            return Ok(());
        }
        self.exited.store(true, Ordering::SeqCst);
        if let Some(stop) = self.stop.take() {
            stop.close();
        }
        if let Some(task) = self.pump.take() {
            task.abort();
        }
        if let Some(task) = self.health_task.take() {
            task.abort();
        }
        if let Some(task) = self.exit_task.take() {
            task.abort();
        }
        if let Some(mut process) = self.process.take() {
            process.stop();
        }
        self.client = None;
        self.set_health(HarnessHealth::unavailable("stopped"));
        let _ = self.tx.try_send(HarnessEvent::Disconnected {
            reason: Some("stopped".into()),
        });
        Ok(())
    }

    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError> {
        let client = self.client()?;
        let providers = self.block_on(client.get_providers())?;
        Ok(providers
            .into_iter()
            .map(|(id, name)| Provider { id, name })
            .collect())
    }

    fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
        let client = self.client()?;
        let models = self.block_on(client.get_models())?;
        Ok(models
            .into_iter()
            .map(|model| {
                let provider = model
                    .key
                    .split_once('/')
                    .map(|(provider, _)| provider.to_string())
                    .unwrap_or_default();
                Model {
                    key: model.key,
                    provider,
                    variants: model.variants,
                    context_limit: model.context_limit,
                }
            })
            .collect())
    }

    fn agents(&mut self) -> Result<Vec<Agent>, HarnessError> {
        let client = self.client()?;
        let agents = self.block_on(client.get_agents())?;
        Ok(agents
            .into_iter()
            .map(|agent| Agent {
                name: agent.name,
                mode: agent.mode,
                hidden: agent.hidden,
            })
            .collect())
    }

    fn commands(&mut self, _session: Option<&SessionId>) -> Result<Vec<Command>, HarnessError> {
        self.command_catalog().map(|(commands, _)| commands)
    }

    fn skills(&mut self, _session: Option<&SessionId>) -> Result<Vec<Skill>, HarnessError> {
        self.command_catalog().map(|(_, skills)| skills)
    }

    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
        let client = self.client()?;
        let sessions = self.block_on(client.list_sessions())?;
        Ok(sessions
            .into_iter()
            .map(|info| self.session_summary(info))
            .collect())
    }

    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError> {
        self.sessions()?
            .into_iter()
            .find(|summary| &summary.id == session)
            .ok_or_else(|| HarnessError::Unavailable(format!("session {session} not found")))
    }

    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError> {
        let client = self.client()?;
        let messages = self.block_on(client.get_messages(session.as_str()))?;
        Ok(history_from_stored(session, messages))
    }

    fn observe_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        // All HTTP work for one observation shares a single deadline: the
        // adapter mutex must never be held for three serial 3 s timeouts on a
        // wedged server while Stop/Steer wait behind it.
        let deadline = Instant::now() + PROBE_HTTP_TIMEOUT;
        match self.probe_session(session, remaining_until(deadline)) {
            Ok(()) => {}
            Err(HarnessError::Unavailable(message)) if message.contains("not found") => {
                return Ok(TurnObservation::MissingSession);
            }
            Err(error) => return Err(error),
        }
        // Ensure the transcript is read on this attach before deciding. v1
        // exposes permissions only through its live event stream and has no
        // pull that proves permission-absence after a restart, so an empty
        // permission list is not sufficient to classify idle/never-accepted.
        let history = self.probe_history(session, remaining_until(deadline))?;
        let permissions = self.permissions(session)?;
        let (questions, questions_known) =
            self.fetch_forms_within(session, remaining_until(deadline));
        let status = self
            .session_status
            .lock()
            .expect("v1 session status")
            .get(session)
            .copied();
        let cursor = history.last().map(|message| message.message.id.clone());
        if !permissions.is_empty() || !questions.is_empty() {
            return Ok(TurnObservation::Waiting {
                permissions,
                questions,
                cursor,
            });
        }
        let adopted = self.config.reattach.is_some();
        let active = status.map(|state| matches!(state, SessionState::Busy | SessionState::Retry));
        if active == Some(true) && adopted {
            return Ok(TurnObservation::Active { cursor });
        }
        if let Some((result, cursor)) = terminal_assistant_proof(&history, request) {
            return Ok(TurnObservation::Completed { result, cursor });
        }
        // A freshly spawned server cannot still be executing a pre-restart
        // turn, and any permission ask from the old process died with it. The
        // questions pull is the only ask evidence left, so when it answered a
        // recorded prompt with no terminal response is a safe continuation
        // point (IdleWithPrompt) instead of an unconditional interrupt. An
        // unfinished tool or assistant error still stays Indeterminate inside
        // the shared classifier.
        if !adopted {
            return Ok(super::observation::classify_turn_observation(
                super::observation::TurnEvidence {
                    history: &history,
                    request,
                    active: Some(false),
                    turn_completed: false,
                    message_completion_is_terminal: false,
                    permissions: Vec::new(),
                    questions: Vec::new(),
                    allow_never_accepted: false,
                    ask_state_known: questions_known,
                },
            ));
        }
        let active = active;
        Ok(super::observation::classify_turn_observation(
            super::observation::TurnEvidence {
                history: &history,
                request,
                active,
                turn_completed: false,
                message_completion_is_terminal: true,
                permissions: Vec::new(),
                questions: Vec::new(),
                allow_never_accepted: false,
                ask_state_known: false,
            },
        ))
    }

    fn probe_active_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        let deadline = Instant::now() + PROBE_HTTP_TIMEOUT;
        match self.probe_session(session, remaining_until(deadline)) {
            Ok(()) => {}
            Err(HarnessError::Unavailable(message)) if message.contains("not found") => {
                return Ok(TurnObservation::MissingSession);
            }
            Err(error) => return Err(error),
        }
        let history = self.probe_history(session, remaining_until(deadline))?;
        let permissions = self.permissions(session)?;
        let (questions, _questions_known) =
            self.fetch_forms_within(session, remaining_until(deadline));
        let cursor = history.last().map(|message| message.message.id.clone());
        if !permissions.is_empty() || !questions.is_empty() {
            return Ok(TurnObservation::Waiting {
                permissions,
                questions,
                cursor,
            });
        }
        if let Some((result, cursor)) = terminal_assistant_proof(&history, request) {
            return Ok(TurnObservation::Completed { result, cursor });
        }
        let status = self
            .session_status
            .lock()
            .expect("v1 session status")
            .get(session)
            .copied();
        if status.is_some_and(|state| matches!(state, SessionState::Busy | SessionState::Retry)) {
            return Ok(TurnObservation::Active { cursor });
        }
        if status == Some(SessionState::Idle)
            && super::observation::matching_prompt_index(&history, request).is_some()
        {
            return Ok(TurnObservation::IdleWithPrompt { cursor });
        }
        Ok(TurnObservation::Indeterminate {
            reason: "turn activity is unknown and no terminal assistant message is recorded".into(),
        })
    }

    fn managed_child(&self) -> Option<HarnessReattach> {
        self.process.as_ref().and_then(ServerProcess::reattach)
    }

    fn release_recovered_turn(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        // A fresh server may have loaded a session whose stored turn is still
        // marked running; a best-effort abort clears that state so the next
        // prompt is not queued behind it forever. Failure is not fatal.
        if let Some(client) = self.client.clone() {
            let _ = self.block_on(client.abort_within(session.as_str(), ABORT_HTTP_TIMEOUT));
        }
        let mut epochs = self.send_epochs.lock().expect("send epochs");
        if let Some(slot) = epochs.get_mut(session) {
            *slot = slot.wrapping_add(1);
        }
        self.pending.clear_session(session);
        self.session_status
            .lock()
            .expect("v1 session status")
            .remove(session);
        Ok(())
    }

    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError> {
        if spec.parent.is_some() {
            return Err(HarnessError::Unsupported(
                "create_session with a parent on opencode v1",
            ));
        }
        let title = create_title(spec.title.as_deref());
        let client = self.client()?;
        let info = self.block_on(client.create_session(title))?;
        Ok(self.session_summary(info))
    }

    fn fork_session(
        &mut self,
        _session: &SessionId,
        _before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError> {
        // the app's v1 fork is a UI flow (create a session for a transcript
        // seed); the opencode API has no server-side fork
        Err(HarnessError::Unsupported("fork_session"))
    }

    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError> {
        let client = self.client()?;
        self.block_on(client.rename_session(session.as_str(), title))
            .map(|_| ())
    }

    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        let client = self.client()?;
        self.block_on(client.delete_session(session.as_str()))
    }

    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError> {
        let Prompt {
            text,
            mut choice,
            background,
            attachments,
            command,
        } = prompt;
        // a draft may carry the dsh "standard" preset; v1's catalog has
        // build/explore/general, so an unknown name must not ride the POST
        if let Some(agent) = choice.agent.clone()
            && !self
                .agents()
                .map(|agents| agents.iter().any(|known| known.name == agent))
                .unwrap_or(false)
        {
            choice.agent = None;
        }
        if background {
            return Err(HarnessError::Unsupported("background_prompt"));
        }
        if let Some(model) = choice.model.as_deref() {
            self.last_model
                .lock()
                .expect("last model")
                .insert(session.clone(), model.to_string());
        }
        let client = self.client()?;
        let session_id = session.as_str().to_string();
        let error_session = session.clone();
        let tx = self.tx.clone();
        let send_epochs = Arc::clone(&self.send_epochs);
        let epoch = {
            let mut epochs = send_epochs.lock().expect("send epochs");
            let slot = epochs.entry(session.clone()).or_insert(0);
            *slot = slot.wrapping_add(1);
            *slot
        };
        let wire_attachments: Vec<(String, String, std::sync::Arc<Vec<u8>>)> = attachments
            .into_iter()
            .map(|attachment| (attachment.filename, attachment.mime, attachment.bytes))
            .collect();
        // v1's message POST resolves only when the turn ends: send it on the
        // runtime so an approval or an interrupt can still reach this instance
        self.runtime.spawn(async move {
            // the app's quiet connect-blip retry: a failure in the connect
            // phase never reached the server, so a re-POST cannot double-send
            let mut blips = 0u32;
            let result = loop {
                let attempt = match &command {
                    Some(command) => {
                        client
                            .send_command(
                                &session_id,
                                &command.name,
                                &command.text,
                                choice.model.as_deref(),
                                choice.variant.as_deref(),
                                choice.agent.as_deref(),
                                &wire_attachments,
                            )
                            .await
                    }
                    None => {
                        client
                            .send_message(
                                &session_id,
                                &text,
                                choice.model.as_deref(),
                                choice.variant.as_deref(),
                                choice.agent.as_deref(),
                                &wire_attachments,
                            )
                            .await
                    }
                };
                match attempt {
                    Ok(()) => break Ok(()),
                    Err(err) if blips < 2 && is_connect_blip(&err) => {
                        blips += 1;
                        tracing::warn!(
                            "send to {session_id} could not connect, retry {blips}/2: {err:#}"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(1500 * blips as u64))
                            .await;
                    }
                    Err(err) => break Err(err),
                }
            };
            if let Err(err) = result {
                // An interrupt bumps the epoch: the aborted POST's own failure
                // belongs to the turn that was stopped, not to the next
                // (steered) turn in this session.
                let current = send_epochs
                    .lock()
                    .expect("send epochs")
                    .get(&error_session)
                    .copied();
                if current == Some(epoch) {
                    let _ = tx.try_send(HarnessEvent::Error {
                        session: Some(error_session),
                        message: format!("{err:#}"),
                        retryable: false,
                    });
                }
            }
        });
        Ok(())
    }

    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        let client = self.client()?;
        let result = self.block_on(client.abort_within(session.as_str(), ABORT_HTTP_TIMEOUT));
        if result.is_ok() {
            // The accepted abort ends this session's current turn: its old
            // send POST is no longer allowed to surface an error into the
            // next turn, its pending asks are dead, and its cached live status
            // must not keep probes reporting Active until the 20 s cancel
            // bound.
            let mut epoch = self.send_epochs.lock().expect("send epochs");
            if let Some(slot) = epoch.get_mut(session) {
                *slot = slot.wrapping_add(1);
            }
            self.pending.clear_session(session);
            self.session_status
                .lock()
                .expect("v1 session status")
                .remove(session);
        }
        result
    }

    fn compact(&mut self, session: &SessionId, model: Option<&str>) -> Result<(), HarnessError> {
        // The caller's model wins. `last_model` only records models this
        // process sent, so a chat resumed after a restart — or one whose model
        // was switched since the last turn — has none or has a stale one,
        // while the tile's pick is current and is what the summarize route
        // must receive. The door's `compact` has no model to pass and falls
        // back to the last one sent.
        let model = model
            .map(str::to_string)
            .or_else(|| {
                self.last_model
                    .lock()
                    .expect("last model")
                    .get(session)
                    .cloned()
            })
            .ok_or_else(|| HarnessError::Unavailable("pick a model before compacting".into()))?;
        let client = self.client()?;
        self.block_on(client.compact_session(session.as_str(), &model))
    }

    fn run_command(
        &mut self,
        session: &SessionId,
        command: CommandRun,
    ) -> Result<(), HarnessError> {
        let client = self.client()?;
        let session_id = session.as_str().to_string();
        let error_session = session.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            if let Err(err) = client
                .send_command(
                    &session_id,
                    &command.name,
                    &command.text,
                    None,
                    None,
                    None,
                    &[],
                )
                .await
            {
                let _ = tx.try_send(HarnessEvent::Error {
                    session: Some(error_session),
                    message: format!("{err:#}"),
                    retryable: false,
                });
            }
        });
        Ok(())
    }

    fn activate_skill(&mut self, _session: &SessionId, _skill: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("activate_skill"))
    }

    fn permissions(&mut self, session: &SessionId) -> Result<Vec<PermissionRequest>, HarnessError> {
        Ok(self.pending.permissions_for(session))
    }

    fn reply_permission(
        &mut self,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError> {
        let response = match decision {
            PermissionDecision::Once => "once",
            PermissionDecision::Always => "always",
            PermissionDecision::Reject => "reject",
        };
        let client = self.client()?;
        self.block_on(client.respond_permission(session.as_str(), request, response))?;
        self.pending.remove_permission(request);
        Ok(())
    }

    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError> {
        Ok(self.fetch_forms(session).0)
    }

    fn reply_form(
        &mut self,
        _session: &SessionId,
        form: &str,
        answer: FormAnswer,
    ) -> Result<(), HarnessError> {
        let pending = self
            .pending
            .form(form)
            .ok_or_else(|| HarnessError::Unavailable(format!("form {form} not found")))?;
        let answers = form_answers(&pending, answer);
        let client = self.client()?;
        if answers.iter().all(Vec::is_empty) {
            self.block_on(client.reject_question(&pending.id))?;
        } else {
            self.block_on(client.reply_question(&pending.id, &answers))?;
        }
        self.pending.remove_form(form);
        Ok(())
    }

    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError> {
        let client = self.client()?;
        let messages = self.block_on(client.get_messages(session.as_str()))?;
        Ok(filediffs(messages))
    }

    fn find_files(&mut self, query: &str) -> Result<Vec<String>, HarnessError> {
        let client = self.client()?;
        self.block_on(client.find_files(query))
    }

    fn forget_session(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        // v1 keeps no folded per-session state; the server owns the chat.
        Ok(())
    }

    fn inbox(&mut self, _session: &SessionId) -> Result<Vec<InboxItem>, HarnessError> {
        Err(HarnessError::Unsupported("inbox"))
    }

    fn update_inbox(
        &mut self,
        _session: &SessionId,
        _item: &str,
        _delivery: InboxDelivery,
    ) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("update_inbox"))
    }

    fn cancel_inbox(&mut self, _session: &SessionId, _item: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("cancel_inbox"))
    }

    fn stage_revert(&mut self, _session: &SessionId, _before: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("stage_revert"))
    }

    fn commit_revert(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("commit_revert"))
    }

    fn clear_revert(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("clear_revert"))
    }

    fn run_shell(&mut self, _session: &SessionId, _command: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("run_shell"))
    }

    fn background_session(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("background_session"))
    }

    fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError> {
        let client = self.client()?;
        let config = self.block_on(client.get_config())?;
        let mut servers = Vec::new();
        if let Some(entries) = config.get("mcp").and_then(Value::as_object) {
            for (name, entry) in entries {
                if !entry.is_object() {
                    continue;
                }
                let enabled = entry
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                servers.push(McpServer {
                    name: name.clone(),
                    status: if enabled {
                        McpStatus::Pending
                    } else {
                        McpStatus::Disabled
                    },
                });
            }
        }
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(servers)
    }

    fn add_mcp(&mut self, _config: McpConfig) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("add_mcp"))
    }

    fn connect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        let client = self.client()?;
        self.block_on(client.mcp_connect(name))
    }

    fn disconnect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        let client = self.client()?;
        self.block_on(client.mcp_disconnect(name))
    }

    fn remove_mcp(&mut self, _name: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("remove_mcp"))
    }

    fn events(&self) -> Receiver<HarnessEvent> {
        self.rx.clone()
    }
}

impl Drop for OpenCodeV1Harness {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// The live text the v1 stream is growing.
///
/// v1 sends a part's first and last states as `message.part.updated` snapshots
/// and everything between as `message.part.delta` frames. The typed stream
/// carries full snapshots only, so the pump folds the deltas back into one —
/// exactly what the v2 adapter does with its own deltas. Without this the text
/// lands in one jump when the part completes.
#[derive(Default)]
pub struct V1StreamState {
    parts: HashMap<String, V1StreamPart>,
}

struct V1StreamPart {
    session: SessionId,
    message_id: String,
    reasoning: bool,
    text: String,
}

/// Translate one frame with the live-text state in hand. `message.part.updated`
/// starts or settles a part and is forwarded whole; `message.part.delta` grows
/// the tracked text into the same full snapshot.
pub fn translate_stream_event(event: &Value, state: &mut V1StreamState) -> Option<HarnessEvent> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let properties = event.get("properties").unwrap_or(event);
    match kind {
        "message.part.updated" => {
            remember_stream_part(properties, state);
            translate_event(event)
        }
        "message.part.delta" => grow_stream_part(properties, state),
        _ => translate_event(event),
    }
}

fn remember_stream_part(properties: &Value, state: &mut V1StreamState) {
    let Some(part) = properties.get("part") else {
        return;
    };
    let Some(id) = part.get("id").and_then(Value::as_str) else {
        return;
    };
    let reasoning = match part.get("type").and_then(Value::as_str) {
        Some("text") => false,
        Some("reasoning") => true,
        // a tool or step part does not stream text
        _ => return,
    };
    let Some(session) = part
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("sessionID").and_then(Value::as_str))
        .map(SessionId::new)
    else {
        return;
    };
    state.parts.insert(
        id.to_string(),
        V1StreamPart {
            session,
            message_id: part
                .get("messageID")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            reasoning,
            text: part
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        },
    );
}

fn grow_stream_part(properties: &Value, state: &mut V1StreamState) -> Option<HarnessEvent> {
    // v1's live frame is flat (`partID`/`field`/`delta` next to the session);
    // the nested `part` spelling is accepted too, like the dsh stream's.
    let part = properties.get("part").unwrap_or(properties);
    let id = part
        .get("partID")
        .and_then(Value::as_str)
        .or_else(|| part.get("id").and_then(Value::as_str))?;
    if part.get("field").and_then(Value::as_str).unwrap_or("text") != "text" {
        return None;
    }
    let delta = part.get("delta").and_then(Value::as_str)?;
    if delta.is_empty() {
        return None;
    }
    // a part whose start this pump never saw cannot be guessed as text or
    // reasoning: wait for the part's own full snapshot instead
    let tracked = state.parts.get_mut(id)?;
    tracked.text.push_str(delta);
    let payload = if tracked.reasoning {
        PartPayload::Reasoning(tracked.text.clone())
    } else {
        PartPayload::Text(tracked.text.clone())
    };
    Some(HarnessEvent::PartSnapshot {
        part: PartSnapshot {
            id: id.to_string(),
            session: tracked.session.clone(),
            message_id: tracked.message_id.clone(),
            payload,
        },
    })
}

/// Translate one opencode v1 `/event` frame into the typed vocabulary.
///
/// Unknown events (todos, logs, plugin chatter) are ignored; the adapter's
/// pending approval and question maps are maintained from the returned events
/// by the pump.
pub(super) fn translate_event(event: &Value) -> Option<HarnessEvent> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let properties = event.get("properties").unwrap_or(event);
    match kind {
        "session.created" | "session.updated" => {
            let info = properties.get("info").unwrap_or(properties);
            let id = info.get("id").and_then(Value::as_str)?;
            let session = SessionId::new(id);
            let title = info
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string);
            let parent = info
                .get("parentID")
                .and_then(Value::as_str)
                .map(SessionId::new);
            let agent = info
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string);
            if kind == "session.created" {
                Some(HarnessEvent::SessionCreated {
                    session,
                    title,
                    parent,
                    agent,
                })
            } else {
                Some(HarnessEvent::SessionChanged {
                    session,
                    title,
                    parent,
                    agent,
                })
            }
        }
        "session.deleted" => {
            let id = properties
                .pointer("/info/id")
                .and_then(Value::as_str)
                .or_else(|| properties.get("sessionID").and_then(Value::as_str))?;
            Some(HarnessEvent::SessionDeleted {
                session: SessionId::new(id),
            })
        }
        "session.idle" => read_session(properties).map(|session| HarnessEvent::SessionStatus {
            session,
            state: SessionState::Idle,
        }),
        "session.status" => {
            let session = read_session(properties)?;
            let state = match properties.pointer("/status/type").and_then(Value::as_str) {
                Some("idle") => SessionState::Idle,
                Some("retry") => SessionState::Retry,
                _ => SessionState::Busy,
            };
            Some(HarnessEvent::SessionStatus { session, state })
        }
        "session.error" => {
            let session = read_session(properties);
            let message = properties
                .pointer("/error/data/message")
                .and_then(Value::as_str)
                .or_else(|| properties.pointer("/error/message").and_then(Value::as_str))
                .or_else(|| properties.get("error").and_then(Value::as_str))
                .unwrap_or("the harness reported an error")
                .to_string();
            let retryable = properties
                .pointer("/error/data/isRetryable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(HarnessEvent::Error {
                session,
                message,
                retryable,
            })
        }
        "message.updated" => message_event(properties),
        "message.part.updated" => part_event(properties),
        "message.part.removed" => {
            let session = read_session(properties)?;
            let part_id = properties
                .get("partID")
                .and_then(Value::as_str)
                .or_else(|| properties.pointer("/part/id").and_then(Value::as_str))?;
            Some(HarnessEvent::PartRemoved {
                session,
                part_id: part_id.to_string(),
            })
        }
        "todo.updated" => {
            let session = read_session(properties)?;
            let todos = properties
                .get("todos")
                .and_then(Value::as_array)
                .map(|todos| {
                    todos
                        .iter()
                        .filter_map(|todo| {
                            Some(Todo {
                                content: todo.get("content").and_then(Value::as_str)?.to_string(),
                                // the task status has one parser, like a tool's
                                status: crate::harness::TaskStatus::from_wire(
                                    todo.get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("pending"),
                                ),
                                priority: todo
                                    .get("priority")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(HarnessEvent::Todos { session, todos })
        }
        "permission.asked" | "permission.v2.asked" => permission_event(properties),
        "permission.replied" | "permission.v2.replied" => permission_reply(properties),
        "question.asked" => question_event(properties),
        "question.replied" | "question.rejected" => question_resolved(kind, properties),
        _ => None,
    }
}

fn read_session(properties: &Value) -> Option<SessionId> {
    properties
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| properties.pointer("/info/id").and_then(Value::as_str))
        .map(SessionId::new)
}

fn message_event(properties: &Value) -> Option<HarnessEvent> {
    let info = properties.get("info").unwrap_or(properties);
    let session = info
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("sessionID").and_then(Value::as_str))
        .map(SessionId::new)?;
    let id = info.get("id").and_then(Value::as_str)?.to_string();
    let role = match info.get("role").and_then(Value::as_str) {
        Some("user") => MessageRole::User,
        _ => MessageRole::Assistant,
    };
    let created_ms = info
        .pointer("/time/created")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completed_ms = info.pointer("/time/completed").and_then(Value::as_i64);
    let provider = info
        .get("providerID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model = info
        .get("modelID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let error = info
        .pointer("/error/data/message")
        .and_then(Value::as_str)
        .or_else(|| info.pointer("/error/message").and_then(Value::as_str))
        .or_else(|| info.get("error").and_then(Value::as_str))
        .map(str::to_string);
    let tokens = info.get("tokens").and_then(Value::as_object).map(|tokens| {
        let cache = tokens.get("cache").and_then(Value::as_object);
        TokenUsage {
            input: tokens.get("input").and_then(Value::as_i64).unwrap_or(0),
            output: tokens.get("output").and_then(Value::as_i64).unwrap_or(0),
            reasoning: tokens.get("reasoning").and_then(Value::as_i64).unwrap_or(0),
            cache_read: cache
                .and_then(|cache| cache.get("read"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
            cache_write: cache
                .and_then(|cache| cache.get("write"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        }
    });
    let cost_micros = info
        .get("cost")
        .and_then(Value::as_f64)
        .map(|cost| (cost * 1_000_000.0).round() as i64);
    Some(HarnessEvent::MessageSnapshot {
        message: MessageSnapshot {
            id,
            session,
            role,
            created_ms,
            completed_ms,
            provider,
            model,
            error,
            tokens,
            cost_micros,
        },
    })
}

fn part_event(properties: &Value) -> Option<HarnessEvent> {
    let part = properties.get("part")?;
    let session = part
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("sessionID").and_then(Value::as_str))
        .map(SessionId::new)?;
    let id = part.get("id").and_then(Value::as_str)?.to_string();
    let message_id = part
        .get("messageID")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let payload = match part.get("type").and_then(Value::as_str) {
        Some("text") => PartPayload::Text(
            part.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        Some("reasoning") => PartPayload::Reasoning(
            part.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        Some("tool") => {
            let state = part.get("state")?;
            let status = state.get("status").and_then(Value::as_str).unwrap_or("");
            // the status word has one parser; only the payload this state
            // adds (a completed call's output, a failed one's message) is
            // read per variant here
            let tool_state = match ToolStatus::from_wire(status) {
                ToolStatus::Running => ToolState::Running,
                ToolStatus::Completed => ToolState::Completed {
                    output: state
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
                ToolStatus::Failed => ToolState::Failed {
                    message: state
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
                ToolStatus::Pending => ToolState::Pending,
            };
            PartPayload::Tool(ToolSnapshot {
                name: part
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string(),
                state: tool_state,
                input: state.get("input").cloned(),
                title: state
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                metadata: state.get("metadata").cloned(),
            })
        }
        Some("file") => PartPayload::File(FileSnapshot {
            url: part
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            filename: part
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        Some("step-start") => PartPayload::StepStart,
        Some("step-finish") => PartPayload::StepFinish,
        _ => return None,
    };
    Some(HarnessEvent::PartSnapshot {
        part: PartSnapshot {
            id,
            session,
            message_id,
            payload,
        },
    })
}

fn permission_event(properties: &Value) -> Option<HarnessEvent> {
    let id = properties.get("id").and_then(Value::as_str)?.to_string();
    let session = read_session(properties)?;
    let action = properties
        .get("action")
        .and_then(Value::as_str)
        .or_else(|| properties.get("permission").and_then(Value::as_str))
        .unwrap_or("permission")
        .to_string();
    let resources = read_strings(
        properties
            .get("resources")
            .or_else(|| properties.get("patterns")),
    );
    let message = properties
        .pointer("/metadata/command")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            properties
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let diff = properties
        .pointer("/metadata/diff")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(HarnessEvent::PermissionAsked {
        request: PermissionRequest {
            id,
            session,
            action,
            resources,
            message,
            diff,
        },
    })
}

fn permission_reply(properties: &Value) -> Option<HarnessEvent> {
    let request = properties
        .get("requestID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("id").and_then(Value::as_str))?
        .to_string();
    let session = read_session(properties);
    let decision = match properties
        .get("reply")
        .and_then(Value::as_str)
        .or_else(|| properties.get("response").and_then(Value::as_str))
    {
        Some("always") => PermissionDecision::Always,
        Some("reject") => PermissionDecision::Reject,
        _ => PermissionDecision::Once,
    };
    Some(HarnessEvent::PermissionReplied {
        session,
        request,
        decision,
    })
}

fn question_event(properties: &Value) -> Option<HarnessEvent> {
    let request = read_question_request(properties)?;
    let fields: Vec<FormField> = request
        .questions
        .iter()
        .enumerate()
        .map(|(index, question)| FormField {
            id: index.to_string(),
            title: if question.question.is_empty() {
                question.header.clone()
            } else {
                question.question.clone()
            },
            kind: if question.multiple {
                FormFieldKind::Multiselect
            } else {
                FormFieldKind::Text
            },
            required: true,
            options: question
                .options
                .iter()
                .map(|option| option.label.clone())
                .collect(),
        })
        .collect();
    let title = request
        .questions
        .first()
        .map(|question| {
            if question.header.is_empty() {
                question.question.clone()
            } else {
                question.header.clone()
            }
        })
        .unwrap_or_default();
    Some(HarnessEvent::QuestionAsked {
        request: FormRequest {
            id: request.id,
            session: SessionId::new(request.session_id),
            title,
            fields,
        },
    })
}

fn question_resolved(kind: &str, properties: &Value) -> Option<HarnessEvent> {
    let request = properties
        .get("requestID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("id").and_then(Value::as_str))?
        .to_string();
    let session = read_session(properties);
    let summary = if kind == "question.replied" {
        let answers: Vec<String> = properties
            .get("answers")
            .and_then(Value::as_array)
            .map(|answers| {
                answers
                    .iter()
                    .filter_map(Value::as_array)
                    .map(|labels| {
                        labels
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|label| !label.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|answer| !answer.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if answers.is_empty() {
            "dismissed".to_string()
        } else {
            format!("answered: {}", answers.join(" · "))
        }
    } else {
        "dismissed".to_string()
    };
    Some(HarnessEvent::QuestionResolved {
        session,
        request,
        summary: Some(summary),
    })
}

fn read_strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        DRAFT_TITLE, LadderStep, OpenCodeV1Harness, V1StreamState, translate_event,
        translate_stream_event,
    };
    use crate::harness::{
        Harness, HarnessConfig, HarnessError, HarnessEvent, HarnessReattach, HealthState,
        ManagedChildIdentity, MessageRole, NewSession, PartPayload, PermissionDecision,
        PermissionRequest, SessionId, SessionState, TaskStatus, Todo, ToolState, TurnObservation,
        TurnObservationRequest,
    };
    use crate::oc::{
        ApiClient, RECONNECT_INITIAL, RECONNECT_MAX, RECONNECT_MAX_ATTEMPTS, RECONNECT_RESET_AFTER,
    };
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// The ladder's contract: cap the backoff, cap the reported count, and
    /// keep stepping forever. A pump that returned at the cap left the app
    /// saying "connected" over a dead stream, so "never stops" is the fix.
    #[test]
    fn the_reconnect_ladder_caps_and_never_gives_up() {
        let mut delay = RECONNECT_INITIAL;
        let mut reported = 0;
        let mut ever_down = false;
        for round in 0..(RECONNECT_MAX_ATTEMPTS * 3) {
            let step = LadderStep::after_failure(round, delay, Duration::from_secs(1));
            assert!(
                step.delay <= RECONNECT_MAX,
                "round {round} backed off past the cap: {:?}",
                step.delay
            );
            assert!(
                step.reported <= RECONNECT_MAX_ATTEMPTS,
                "round {round} reported more attempts than the ladder has"
            );
            // it always yields a step to send, never a "stop"
            assert!(matches!(
                step.event(),
                HarnessEvent::Reconnecting { .. } | HarnessEvent::Disconnected { .. }
            ));
            ever_down |= step.down;
            delay = step.delay;
            reported = step.reported;
        }
        assert!(ever_down, "the ladder never reached its down state");
        assert_eq!(reported, RECONNECT_MAX_ATTEMPTS);
        assert_eq!(delay, RECONNECT_MAX);

        // the down report is the stream-down fact, not another attempt count
        let down = LadderStep::after_failure(RECONNECT_MAX_ATTEMPTS, RECONNECT_MAX, Duration::ZERO);
        assert!(down.down);
        assert_eq!(down.delay, RECONNECT_MAX);
        assert!(matches!(
            down.event(),
            HarnessEvent::Disconnected { reason: Some(_) }
        ));

        // a stream that stayed up long enough restarts the ladder
        let reset =
            LadderStep::after_failure(RECONNECT_MAX_ATTEMPTS, RECONNECT_MAX, RECONNECT_RESET_AFTER);
        assert!(!reset.down);
        assert_eq!(reset.reported, 1);
        assert_eq!(reset.delay, RECONNECT_INITIAL * 2);
    }

    #[test]
    fn v1_session_and_message_events_become_typed() {
        let created = translate_event(&json!({
            "type": "session.created",
            "properties": { "info": {
                "id": "ses_1",
                "title": "Hello",
                "parentID": "ses_0",
            } },
        }))
        .expect("a session.created frame translates");
        assert!(matches!(
            created,
            HarnessEvent::SessionCreated {
                session,
                title: Some(title),
                parent: Some(parent),
                ..
            } if session.as_str() == "ses_1" && title == "Hello" && parent.as_str() == "ses_0"
        ));

        let message = translate_event(&json!({
            "type": "message.updated",
            "properties": {
                "sessionID": "ses_1",
                "info": {
                    "id": "msg_1",
                    "sessionID": "ses_1",
                    "role": "assistant",
                    "time": { "created": 1, "completed": 9 },
                    "providerID": "openai",
                    "modelID": "gpt",
                    "tokens": { "input": 3, "output": 4 },
                    "cost": 0.0005,
                },
            },
        }))
        .expect("a message.updated frame translates");
        assert!(matches!(
            message,
            HarnessEvent::MessageSnapshot { message }
                if message.role == MessageRole::Assistant
                    && message.completed_ms == Some(9)
                    && message.tokens.as_ref().is_some_and(|tokens| tokens.input == 3 && tokens.output == 4)
                    && message.cost_micros == Some(500)
        ));
    }

    #[test]
    fn v1_parts_tools_permissions_questions_and_idle_become_typed() {
        let text = translate_event(&json!({
            "type": "message.part.updated",
            "properties": {
                "sessionID": "ses_1",
                "part": {
                    "id": "prt_1",
                    "sessionID": "ses_1",
                    "messageID": "msg_1",
                    "type": "text",
                    "text": "hi",
                },
            },
        }))
        .expect("a text part translates");
        assert!(matches!(
            text,
            HarnessEvent::PartSnapshot { part }
                if part.message_id == "msg_1" && part.payload == PartPayload::Text("hi".into())
        ));

        let tool = translate_event(&json!({
            "type": "message.part.updated",
            "properties": {
                "sessionID": "ses_1",
                "part": {
                    "id": "prt_2",
                    "sessionID": "ses_1",
                    "messageID": "msg_1",
                    "type": "tool",
                    "tool": "bash",
                    "state": {
                        "status": "completed",
                        "output": "ok",
                        "input": { "command": "ls" },
                        "title": "bash",
                        "metadata": { "filediff": { "patch": "diff", "filepath": "x" } },
                    },
                },
            },
        }))
        .expect("a tool part translates");
        assert!(matches!(
            tool,
            HarnessEvent::PartSnapshot { part }
                if matches!(&part.payload, PartPayload::Tool(tool)
                    if tool.name == "bash"
                        && matches!(&tool.state, ToolState::Completed { .. })
                        && tool.title.as_deref() == Some("bash")
                        && tool.input.is_some()
                        && tool.metadata.is_some())
        ));

        let permission = translate_event(&json!({
            "type": "permission.asked",
            "properties": {
                "id": "per_1",
                "sessionID": "ses_1",
                "permission": "bash",
                "patterns": ["ls"],
                "metadata": { "command": "ls", "diff": "diff" },
            },
        }))
        .expect("a permission frame translates");
        assert!(matches!(
            permission,
            HarnessEvent::PermissionAsked { request }
                if request.id == "per_1"
                    && request.action == "bash"
                    && request.resources == ["ls"]
                    && request.message.as_deref() == Some("ls")
                    && request.diff.as_deref() == Some("diff")
        ));

        let question = translate_event(&json!({
            "type": "question.asked",
            "properties": {
                "id": "que_1",
                "sessionID": "ses_1",
                "questions": [{
                    "question": "Pick",
                    "header": "Pick",
                    "multiple": true,
                    "options": [{ "label": "a", "description": "" }],
                }],
            },
        }))
        .expect("a question frame translates");
        assert!(matches!(
            question,
            HarnessEvent::QuestionAsked { request }
                if request.id == "que_1" && request.fields.len() == 1
                    && request.fields[0].options == ["a"]
        ));

        let idle = translate_event(&json!({
            "type": "session.idle",
            "properties": { "sessionID": "ses_1" },
        }))
        .expect("an idle frame translates");
        assert!(matches!(
            idle,
            HarnessEvent::SessionStatus {
                state: SessionState::Idle,
                ..
            }
        ));

        let replied = translate_event(&json!({
            "type": "permission.replied",
            "properties": { "sessionID": "ses_1", "requestID": "per_1", "response": "always" },
        }))
        .expect("a permission.replied frame translates");
        assert!(matches!(
            replied,
            HarnessEvent::PermissionReplied {
                decision: PermissionDecision::Always,
                ..
            }
        ));
    }

    #[test]
    fn a_todo_write_becomes_the_typed_task_list() {
        let event = translate_event(&json!({
            "type": "todo.updated",
            "properties": {
                "sessionID": "ses_1",
                "todos": [
                    { "content": "write the test", "status": "completed", "priority": "high" },
                    { "content": "land the change", "status": "in_progress" },
                    { "content": "drop the stale plan", "status": "cancelled" },
                ],
            },
        }))
        .expect("todos translate");
        assert_eq!(
            event,
            HarnessEvent::Todos {
                session: SessionId::new("ses_1"),
                todos: vec![
                    Todo {
                        content: "write the test".into(),
                        status: TaskStatus::Completed,
                        priority: Some("high".into()),
                    },
                    Todo {
                        content: "land the change".into(),
                        status: TaskStatus::InProgress,
                        priority: None,
                    },
                    Todo {
                        content: "drop the stale plan".into(),
                        status: TaskStatus::Cancelled,
                        priority: None,
                    },
                ],
            }
        );
    }

    /// B: a task's status word has one parser, and an unknown spelling cannot
    /// invent progress or a cancellation.
    #[test]
    fn a_task_status_word_is_typed_not_carried_as_a_string() {
        for (wire, expected) in [
            ("pending", TaskStatus::Pending),
            ("in_progress", TaskStatus::InProgress),
            ("completed", TaskStatus::Completed),
            ("cancelled", TaskStatus::Cancelled),
        ] {
            let event = translate_event(&json!({
                "type": "todo.updated",
                "properties": {
                    "sessionID": "ses_1",
                    "todos": [{ "content": "one task", "status": wire }],
                },
            }))
            .expect("todos translate");
            let HarnessEvent::Todos { todos, .. } = event else {
                panic!("a todo.updated translates to Todos");
            };
            assert_eq!(todos[0].status, expected, "the word {wire} parses");
            assert_eq!(
                todos[0].status.as_wire(),
                wire,
                "the typed status serializes back to its own word"
            );
        }
        // a spelling the app does not know is a pending task, never progress
        let event = translate_event(&json!({
            "type": "todo.updated",
            "properties": {
                "sessionID": "ses_1",
                "todos": [{ "content": "one task", "status": "blocked" }],
            },
        }))
        .expect("todos translate");
        let HarnessEvent::Todos { todos, .. } = event else {
            panic!("a todo.updated translates to Todos");
        };
        assert_eq!(todos[0].status, TaskStatus::Pending);
    }

    /// opencode v1 streams a part as start snapshot, then deltas, then a last
    /// snapshot. The typed stream must carry each delta as a growing full
    /// snapshot, or the answer lands in one jump when the part completes.
    #[test]
    fn v1_text_deltas_stream_through_the_typed_stream() {
        let mut state = V1StreamState::default();
        let start = translate_stream_event(
            &json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": "ses_1",
                    "part": {
                        "id": "prt_1",
                        "sessionID": "ses_1",
                        "messageID": "msg_1",
                        "type": "text",
                        "text": "",
                    },
                },
            }),
            &mut state,
        )
        .expect("the start snapshot translates");
        assert!(matches!(
            start,
            HarnessEvent::PartSnapshot { part }
                if part.payload == PartPayload::Text(String::new())
        ));

        let part = |delta: &str| {
            json!({
                "type": "message.part.delta",
                "properties": {
                    "sessionID": "ses_1",
                    "messageID": "msg_1",
                    "partID": "prt_1",
                    "field": "text",
                    "delta": delta,
                },
            })
        };
        let first = translate_stream_event(&part("hel"), &mut state).expect("the first delta");
        assert!(matches!(
            first,
            HarnessEvent::PartSnapshot { part }
                if part.id == "prt_1"
                    && part.message_id == "msg_1"
                    && part.payload == PartPayload::Text("hel".into())
        ));
        let second = translate_stream_event(&part("lo"), &mut state).expect("the second delta");
        assert!(matches!(
            second,
            HarnessEvent::PartSnapshot { part }
                if part.payload == PartPayload::Text("hello".into())
        ));

        // the part's last snapshot is authoritative and replaces the fold
        let end = translate_stream_event(
            &json!({
                "type": "message.part.updated",
                "properties": {
                    "sessionID": "ses_1",
                    "part": {
                        "id": "prt_1",
                        "sessionID": "ses_1",
                        "messageID": "msg_1",
                        "type": "text",
                        "text": "hello!",
                    },
                },
            }),
            &mut state,
        )
        .expect("the end snapshot translates");
        assert!(matches!(
            end,
            HarnessEvent::PartSnapshot { part }
                if part.payload == PartPayload::Text("hello!".into())
        ));

        // a delta for a part this pump never saw a start for is dropped: its
        // kind (text or reasoning) cannot be guessed
        let orphan = translate_stream_event(
            &json!({
                "type": "message.part.delta",
                "properties": {
                    "sessionID": "ses_1",
                    "messageID": "msg_1",
                    "partID": "prt_missing",
                    "field": "text",
                    "delta": "tail",
                },
            }),
            &mut state,
        );
        assert!(orphan.is_none());
    }

    #[test]
    fn an_unknown_event_is_ignored() {
        assert!(translate_event(&json!({ "type": "todo.updated" })).is_none());
    }

    #[test]
    fn a_missing_executable_reports_a_typed_start_failure() {
        let mut harness = OpenCodeV1Harness::new(HarnessConfig {
            executable: "warp-agent-missing-opencode".into(),
            directory: Some(std::env::temp_dir()),
            reattach: None,
        });
        assert!(matches!(
            harness.start().unwrap_err(),
            HarnessError::Failed(_)
        ));
        assert_eq!(harness.health().state, HealthState::Unavailable);
        harness.stop().expect("a failed start still stops");
    }

    #[derive(Clone, Debug)]
    struct FakeV1Request {
        method: String,
        path: String,
        body: Value,
    }

    struct FakeV1Http {
        url: String,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        requests: Arc<std::sync::Mutex<Vec<FakeV1Request>>>,
    }

    impl FakeV1Http {
        fn start() -> Self {
            Self::start_with(
                json!([
                    {
                        "info": {
                            "id": "u1",
                            "sessionID": "s1",
                            "role": "user",
                            "time": { "created": 1 }
                        },
                        "parts": [{
                            "id": "p1",
                            "sessionID": "s1",
                            "messageID": "u1",
                            "type": "text",
                            "text": "original prompt"
                        }]
                    }
                ]),
                json!([]),
            )
        }

        fn start_with(messages: Value, questions: Value) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("fake v1 listener");
            listener.set_nonblocking(true).expect("nonblocking");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let requests = Arc::new(std::sync::Mutex::new(Vec::<FakeV1Request>::new()));
            let thread_requests = Arc::clone(&requests);
            let thread_messages = messages.clone();
            let thread_questions = questions.clone();
            let thread = std::thread::spawn(move || {
                let mut sessions = vec![json!({
                    "id": "s1",
                    "title": "Chat",
                    "time": { "created": 1, "updated": 2 }
                })];
                let mut next_created = 0usize;
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Accepted sockets may inherit the listener's
                            // nonblocking mode (and a first read can race the
                            // client's send on Windows). Read the request
                            // headers and body blocking until complete instead
                            // of answering an empty/partial request with 404.
                            let _ = stream.set_nonblocking(false);
                            let mut buffer = Vec::new();
                            let mut chunk = [0u8; 4096];
                            let header_end = loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break None,
                                    Ok(read) => {
                                        buffer.extend_from_slice(&chunk[..read]);
                                        if let Some(pos) = buffer
                                            .windows(4)
                                            .position(|window| window == b"\r\n\r\n")
                                        {
                                            break Some(pos);
                                        }
                                    }
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::WouldBlock =>
                                    {
                                        std::thread::sleep(Duration::from_millis(1));
                                    }
                                    Err(_) => break None,
                                }
                            };
                            let Some(header_end) = header_end else {
                                continue;
                            };
                            let headers =
                                String::from_utf8_lossy(&buffer[..header_end]).into_owned();
                            let content_length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    (name.trim().eq_ignore_ascii_case("content-length")
                                        && !value.trim().is_empty())
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                                })
                                .unwrap_or(0);
                            let body_start = header_end + 4;
                            while buffer.len() < body_start + content_length {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                                    Err(_) => break,
                                }
                            }
                            let body_end = (body_start + content_length).min(buffer.len());
                            let body = String::from_utf8_lossy(&buffer[body_start..body_end]);
                            let mut request_line = headers
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .split_whitespace();
                            let method = request_line.next().unwrap_or("").to_string();
                            let path = request_line.next().unwrap_or("/").to_string();
                            let body = if body.trim().is_empty() {
                                Value::Null
                            } else {
                                serde_json::from_str::<Value>(&body).unwrap_or(Value::Null)
                            };
                            thread_requests
                                .lock()
                                .expect("fake requests")
                                .push(FakeV1Request {
                                    method: method.clone(),
                                    path: path.clone(),
                                    body: body.clone(),
                                });
                            let (status, response_body) = if path.starts_with("/global/health") {
                                ("200 OK", "{}".to_string())
                            } else if method == "POST" && path == "/session" {
                                next_created += 1;
                                let id = format!("s_new_{next_created}");
                                let title = body
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| {
                                        format!("New session - fake {next_created}")
                                    });
                                let session = json!({
                                    "id": id,
                                    "title": title,
                                    "time": { "created": 10, "updated": 20 }
                                });
                                sessions.push(session.clone());
                                ("200 OK", session.to_string())
                            } else if method == "PATCH" && path.starts_with("/session/") {
                                let id = path.trim_start_matches("/session/");
                                let title = body.get("title").and_then(Value::as_str).unwrap_or("");
                                match sessions.iter_mut().find(|session| {
                                    session.get("id").and_then(Value::as_str) == Some(id)
                                }) {
                                    Some(session) => {
                                        session["title"] = json!(title);
                                        ("200 OK", session.to_string())
                                    }
                                    None => ("404 Not Found", "{}".to_string()),
                                }
                            } else if path.starts_with("/session/s1/message") {
                                ("200 OK", thread_messages.to_string())
                            } else if path.starts_with("/session") {
                                ("200 OK", Value::Array(sessions.clone()).to_string())
                            } else if path.starts_with("/question") {
                                ("200 OK", thread_questions.to_string())
                            } else {
                                ("404 Not Found", "{}".to_string())
                            };
                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                                response_body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url,
                stop,
                thread: Some(thread),
                requests,
            }
        }

        fn requests(&self) -> Vec<FakeV1Request> {
            self.requests.lock().expect("fake requests").clone()
        }
    }

    impl Drop for FakeV1Http {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn v1_create_session_leaves_the_draft_title_out_so_the_server_can_auto_title() {
        let server = FakeV1Http::start();
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));

        let draft = harness
            .create_session(NewSession {
                title: Some(DRAFT_TITLE.into()),
                ..Default::default()
            })
            .expect("draft create");
        let untitled = harness
            .create_session(NewSession::default())
            .expect("untitled create");
        let titled = harness
            .create_session(NewSession {
                title: Some("Release notes".into()),
                ..Default::default()
            })
            .expect("titled create");
        assert_eq!(draft.title, "New session - fake 1");
        assert_eq!(untitled.title, "New session - fake 2");
        assert_eq!(titled.title, "Release notes");

        let creates: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path == "/session")
            .collect();
        assert_eq!(creates.len(), 3, "each create is one POST /session");
        assert!(
            creates[0].body.get("title").is_none(),
            "the draft placeholder must not ride the create, or real opencode never auto-titles the chat: {}",
            creates[0].body
        );
        assert!(
            creates[1].body.get("title").is_none(),
            "an absent title must not be invented: {}",
            creates[1].body
        );
        assert_eq!(
            creates[2].body,
            json!({ "title": "Release notes" }),
            "a real title is sent unchanged"
        );

        harness
            .rename_session(&draft.id, "Auto-titled chat")
            .expect("rename through the server");
        let listed = harness.sessions().expect("session list");
        let found = listed
            .iter()
            .find(|summary| summary.id == draft.id)
            .expect("created session is listed");
        assert_eq!(
            found.title, "Auto-titled chat",
            "session summaries/list reflect the server title"
        );
    }

    #[test]
    fn v1_session_updated_carries_the_generated_title_into_the_typed_stream() {
        let mut state = V1StreamState::default();
        let event = translate_stream_event(
            &json!({
                "type": "session.updated",
                "properties": {
                    "sessionID": "ses_1",
                    "info": {
                        "id": "ses_1",
                        "slug": "crisp-cactus",
                        "version": "1.19.5",
                        "title": "Exact PROBE_A_OK reply request",
                        "agent": "build",
                        "time": { "created": 1, "updated": 9 }
                    }
                }
            }),
            &mut state,
        )
        .expect("a session.updated frame translates");
        assert!(matches!(
            event,
            HarnessEvent::SessionChanged {
                session,
                title: Some(title),
                parent: None,
                agent: Some(agent),
            } if session.as_str() == "ses_1"
                && title == "Exact PROBE_A_OK reply request"
                && agent == "build"
        ));

        // a later metadata-only update that omits the title must not blank it
        let titleless = translate_event(&json!({
            "type": "session.updated",
            "properties": { "info": { "id": "ses_1", "agent": "build" } }
        }))
        .expect("a title-less session.updated still translates");
        assert!(matches!(
            titleless,
            HarnessEvent::SessionChanged {
                title: None,
                parent: None,
                ..
            }
        ));
    }

    #[test]
    fn v1_observation_stays_conservative_without_live_status_or_ask_proof() {
        let server = FakeV1Http::start();
        let mut harness = OpenCodeV1Harness::new(HarnessConfig {
            reattach: Some(HarnessReattach {
                base_url: server.url.clone(),
                token: None,
                identity: ManagedChildIdentity {
                    pid: 0,
                    start_time: 0,
                    argv: Vec::new(),
                    executable: None,
                    cwd: None,
                },
            }),
            ..HarnessConfig::new("fake")
        });
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        let unknown = harness
            .observe_turn(&s1, &request)
            .expect("unknown status observation");
        assert!(
            matches!(unknown, TurnObservation::Indeterminate { .. }),
            "v1 with no live status must not treat an idle-looking session as idle: {unknown:?}"
        );

        harness
            .session_status
            .lock()
            .expect("v1 session status")
            .insert(s1.clone(), SessionState::Busy);
        let active = harness
            .observe_turn(&s1, &request)
            .expect("busy status observation");
        assert_eq!(
            active,
            TurnObservation::Active {
                cursor: Some("u1".into())
            },
            "a live busy status must beat the transcript/idle shortcut"
        );

        harness
            .session_status
            .lock()
            .expect("v1 session status")
            .insert(s1.clone(), SessionState::Idle);
        let idle = harness
            .observe_turn(&s1, &request)
            .expect("idle status observation");
        assert!(
            matches!(idle, TurnObservation::Indeterminate { ref reason } if reason.contains("ask")),
            "v1 cannot prove permission absence after attach, so idle is not IdleWithPrompt: {idle:?}"
        );

        harness.pending.observe(&HarnessEvent::PermissionAsked {
            request: PermissionRequest {
                id: "p1".into(),
                session: s1.clone(),
                action: "bash".into(),
                resources: vec!["ls".into()],
                message: None,
                diff: None,
            },
        });
        let waiting = harness
            .observe_turn(&s1, &request)
            .expect("waiting observation");
        assert!(matches!(
            waiting,
            TurnObservation::Waiting {
                ref permissions,
                ..
            } if permissions.len() == 1 && permissions[0].id == "p1"
        ));

        let missing = harness
            .observe_turn(&SessionId::new("missing"), &request)
            .expect("missing session observation");
        assert_eq!(missing, TurnObservation::MissingSession);
    }

    fn completed_transcript() -> Value {
        json!([
            {
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            },
            {
                "info": {
                    "id": "a1",
                    "sessionID": "s1",
                    "role": "assistant",
                    "time": { "created": 2, "completed": 9 }
                },
                "parts": [{
                    "id": "p2",
                    "sessionID": "s1",
                    "messageID": "a1",
                    "type": "text",
                    "text": "the final answer"
                }]
            }
        ])
    }

    #[test]
    fn v1_observation_recovers_a_completed_transcript_and_ignores_fresh_stale_busy() {
        let server = FakeV1Http::start_with(completed_transcript(), json!([]));
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        assert_eq!(
            harness
                .observe_turn(&s1, &request)
                .expect("completed observation"),
            TurnObservation::Completed {
                result: "the final answer".into(),
                cursor: Some("a1".into()),
            },
            "a completed transcript is authoritative even without live status"
        );
        assert_eq!(
            harness
                .probe_active_turn(&s1, &request)
                .expect("completed live probe"),
            TurnObservation::Completed {
                result: "the final answer".into(),
                cursor: Some("a1".into()),
            }
        );

        harness
            .session_status
            .lock()
            .expect("v1 session status")
            .insert(s1.clone(), SessionState::Busy);
        assert_eq!(
            harness
                .observe_turn(&s1, &request)
                .expect("fresh busy observation"),
            TurnObservation::Completed {
                result: "the final answer".into(),
                cursor: Some("a1".into()),
            },
            "a fresh server cannot be executing the pre-restart turn, so its busy status is stale"
        );
        assert_eq!(
            harness
                .probe_active_turn(&s1, &request)
                .expect("live probe with stale busy"),
            TurnObservation::Completed {
                result: "the final answer".into(),
                cursor: Some("a1".into()),
            },
            "a terminal transcript wins over a stale live busy flag in the live probe"
        );
    }

    #[test]
    fn v1_fresh_incomplete_turn_is_a_safe_continuation_point() {
        let messages = json!([
            {
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            },
            {
                "info": {
                    "id": "a1",
                    "sessionID": "s1",
                    "role": "assistant",
                    "time": { "created": 2 }
                },
                "parts": [{
                    "id": "p2",
                    "sessionID": "s1",
                    "messageID": "a1",
                    "type": "text",
                    "text": "partial answer"
                }]
            }
        ]);
        let server = FakeV1Http::start_with(messages, json!([]));
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        assert_eq!(
            harness
                .observe_turn(&s1, &request)
                .expect("incomplete observation"),
            TurnObservation::IdleWithPrompt {
                cursor: Some("a1".into()),
            },
            "a fresh server with a recorded prompt and no terminal answer is safe to continue"
        );
        assert!(
            matches!(
                harness
                    .probe_active_turn(&s1, &request)
                    .expect("incomplete probe"),
                TurnObservation::Indeterminate { .. }
            ),
            "the live probe must not invent a terminal result"
        );
    }

    #[test]
    fn v1_fresh_unfinished_tool_keeps_recovery_conservative() {
        let messages = json!([
            {
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            },
            {
                "info": {
                    "id": "a1",
                    "sessionID": "s1",
                    "role": "assistant",
                    "time": { "created": 2 }
                },
                "parts": [
                    {
                        "id": "p2",
                        "sessionID": "s1",
                        "messageID": "a1",
                        "type": "text",
                        "text": "running the build"
                    },
                    {
                        "id": "p3",
                        "sessionID": "s1",
                        "messageID": "a1",
                        "type": "tool",
                        "tool": "bash",
                        "state": { "status": "running", "input": {} }
                    }
                ]
            }
        ]);
        let server = FakeV1Http::start_with(messages, json!([]));
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        let observation = harness
            .observe_turn(&s1, &request)
            .expect("unfinished tool observation");
        assert!(
            matches!(observation, TurnObservation::Indeterminate { ref reason } if reason.contains("tool")),
            "an unfinished tool must not be auto-continued, got {observation:?}"
        );
    }

    #[test]
    fn v1_fresh_intermediate_completed_step_is_not_a_final_answer() {
        let messages = json!([
            {
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            },
            {
                "info": {
                    "id": "a1",
                    "sessionID": "s1",
                    "role": "assistant",
                    "time": { "created": 2, "completed": 3 }
                },
                "parts": [{
                    "id": "p2",
                    "sessionID": "s1",
                    "messageID": "a1",
                    "type": "text",
                    "text": "let me check the build first"
                }]
            },
            {
                "info": {
                    "id": "a2",
                    "sessionID": "s1",
                    "role": "assistant",
                    "time": { "created": 4 }
                },
                "parts": [{
                    "id": "p3",
                    "sessionID": "s1",
                    "messageID": "a2",
                    "type": "tool",
                    "tool": "bash",
                    "state": { "status": "completed", "input": {}, "output": "ok" }
                }]
            }
        ]);
        let server = FakeV1Http::start_with(messages, json!([]));
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        assert_eq!(
            harness
                .observe_turn(&s1, &request)
                .expect("intermediate step observation"),
            TurnObservation::IdleWithPrompt {
                cursor: Some("a2".into()),
            },
            "a completed intermediate step is not the turn's final answer"
        );
    }

    #[test]
    fn v1_observation_and_probe_report_pending_questions_and_idle() {
        let questions = json!([{
            "id": "q1",
            "sessionID": "s1",
            "questions": [{
                "question": "Proceed?",
                "header": "Confirm",
                "options": []
            }]
        }]);
        let messages = json!([
            {
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            }
        ]);
        let server = FakeV1Http::start_with(messages, questions);
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        assert!(matches!(
            harness
                .observe_turn(&s1, &request)
                .expect("waiting observation"),
            TurnObservation::Waiting { ref questions, .. } if questions.len() == 1
        ));
        assert!(matches!(
            harness
                .probe_active_turn(&s1, &request)
                .expect("waiting probe"),
            TurnObservation::Waiting { ref questions, .. } if questions.len() == 1
        ));

        let idle_server = FakeV1Http::start_with(
            json!([{
                "info": {
                    "id": "u1",
                    "sessionID": "s1",
                    "role": "user",
                    "time": { "created": 1 }
                },
                "parts": [{
                    "id": "p1",
                    "sessionID": "s1",
                    "messageID": "u1",
                    "type": "text",
                    "text": "original prompt"
                }]
            }]),
            json!([]),
        );
        let mut idle = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        idle.client = Some(ApiClient::new(&idle_server.url));
        idle.session_status
            .lock()
            .expect("v1 session status")
            .insert(s1.clone(), SessionState::Idle);
        assert_eq!(
            idle.probe_active_turn(&s1, &request)
                .expect("idle live probe"),
            TurnObservation::IdleWithPrompt {
                cursor: Some("u1".into()),
            },
            "an idle live probe with a recorded prompt lets cancel confirm the turn stopped"
        );
        assert_eq!(
            idle.probe_active_turn(&SessionId::new("missing"), &request)
                .expect("missing live probe"),
            TurnObservation::MissingSession
        );
    }

    #[test]
    fn v1_interrupt_clears_stale_status_and_pending_asks() {
        let server = FakeV1Http::start();
        let mut harness = OpenCodeV1Harness::new(HarnessConfig::new("fake"));
        harness.client = Some(ApiClient::new(&server.url));
        let s1 = SessionId::new("s1");
        harness
            .session_status
            .lock()
            .expect("v1 session status")
            .insert(s1.clone(), SessionState::Busy);
        harness.pending.observe(&HarnessEvent::PermissionAsked {
            request: PermissionRequest {
                id: "p1".into(),
                session: s1.clone(),
                action: "bash".into(),
                resources: vec!["ls".into()],
                message: None,
                diff: None,
            },
        });
        harness.interrupt(&s1).expect("abort accepted");
        assert!(
            !harness
                .session_status
                .lock()
                .expect("v1 session status")
                .contains_key(&s1),
            "an accepted abort invalidates the cached busy status"
        );
        assert!(
            harness
                .permissions(&s1)
                .expect("pending permissions")
                .is_empty(),
            "the aborted turn's local asks are dropped"
        );
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.method == "POST" && request.path == "/session/s1/abort"),
            "interrupt reaches the server's abort route"
        );
    }

    #[test]
    fn v1_reattach_attaches_to_the_existing_endpoint_without_spawning() {
        let server = FakeV1Http::start();
        let attachment = HarnessReattach {
            base_url: server.url.clone(),
            token: None,
            identity: ManagedChildIdentity {
                pid: 0,
                start_time: 0,
                argv: Vec::new(),
                executable: None,
                cwd: None,
            },
        };
        let mut harness = OpenCodeV1Harness::new(HarnessConfig {
            executable: "warp-agent-missing-opencode".into(),
            directory: Some(std::env::temp_dir()),
            reattach: Some(attachment.clone()),
        });
        harness
            .start()
            .expect("adopted v1 attach uses the healthy stored endpoint, never a new process");
        assert_eq!(
            harness.managed_child().map(|child| child.identity),
            Some(attachment.identity)
        );
        harness.stop().expect("adopted v1 stops");
    }
}
