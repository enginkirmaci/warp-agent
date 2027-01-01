//! opencode v2 through the harness interface.
//!
//! v2 is an attached harness: the user's shared background service keeps
//! running, and this adapter discovers its URL and registration password,
//! starts it when it is stopped, attaches over the authenticated `/api`
//! surface and exposes the catalogs and sessions. Chat streaming, approvals,
//! forms and the v2-only surfaces land in the following tickets.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender, unbounded};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use super::interface::Harness;
use super::shared::PendingApprovals;
use super::types::*;
use crate::oc::RECONNECT_MAX_ATTEMPTS;

const INFO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an observation waits for the freshly attached event stream to
/// establish a session's live status before falling back to unknown.
const STATUS_WAIT: Duration = Duration::from_millis(500);
/// One read-only look at a session (the live probe, or the catch-up after a
/// dropped stream): all of its requests share this deadline.
const READ_TIMEOUT: Duration = Duration::from_secs(3);
/// The service answers the event stream's headers at once; a request still
/// waiting after this is a dead connection.
const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// The pause before the first reattach. Every event sent meanwhile is lost, so
/// it is short; later attempts wait [`STREAM_RETRY`].
const STREAM_FIRST_RETRY: Duration = Duration::from_millis(250);
const STREAM_RETRY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2_000 });
const START_POLLS: usize = 50;
const START_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The app's draft title. A session created with it must stay untitled on
/// the service: v2 treats an explicit title as final and never auto-names
/// that session, so the chat would keep "New chat" forever.
const DRAFT_TITLE: &str = "New chat";

/// The attached opencode v2 adapter.
pub struct OpenCodeV2Harness {
    id: HarnessId,
    config: HarnessConfig,
    runtime: tokio::runtime::Runtime,
    http: reqwest::Client,
    base_url: Arc<Mutex<Option<String>>>,
    password: Arc<Mutex<Option<String>>>,
    health: Arc<Mutex<HarnessHealth>>,
    tx: Sender<HarnessEvent>,
    rx: Receiver<HarnessEvent>,
    pump: Option<tokio::task::JoinHandle<()>>,
    pump_stop: Option<Arc<AtomicBool>>,
    /// Latest live session status observed from the v2 event stream.
    session_status: Arc<Mutex<HashMap<SessionId, SessionState>>>,
    /// The asks the stream or a read reported and nothing has resolved yet.
    pending: Arc<PendingApprovals>,
    /// Per-batch workspace override for MCP calls on the shared service.
    mcp_location: Option<PathBuf>,
}

impl OpenCodeV2Harness {
    pub fn new(config: HarnessConfig) -> Self {
        let (tx, rx) = unbounded();
        Self {
            id: HarnessId::new("opencode-v2"),
            config,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
            http: reqwest::Client::builder()
                .timeout(INFO_TIMEOUT)
                .build()
                .unwrap_or_default(),
            base_url: Arc::new(Mutex::new(None)),
            password: Arc::new(Mutex::new(None)),
            health: Arc::new(Mutex::new(HarnessHealth {
                state: HealthState::Starting,
                detail: None,
            })),
            tx,
            rx,
            pump: None,
            pump_stop: None,
            session_status: Arc::new(Mutex::new(HashMap::new())),
            pending: PendingApprovals::new(),
            mcp_location: None,
        }
    }

    fn mcp_location_dir(&self) -> Option<PathBuf> {
        self.mcp_location
            .clone()
            .or_else(|| self.config.directory.clone())
    }

    /// `/api/command` and `/api/skill` are location-scoped. The shared v2
    /// adapter's `config.directory` is `None` on app-scope instances, so
    /// resolve the workspace from the session's own `location.directory`
    /// first, then the explicit directory, then `config.directory`.
    fn catalog_location(
        &self,
        session: Option<&SessionId>,
        directory: Option<&std::path::Path>,
    ) -> Option<PathBuf> {
        if let Some(session) = session
            && let Ok(value) = self.get(&format!("/api/session/{}", session.as_str()), false)
            && let Some(dir) = value
                .get("data")
                .unwrap_or(&value)
                .pointer("/location/directory")
                .and_then(Value::as_str)
                .filter(|dir| !dir.trim().is_empty())
        {
            return Some(PathBuf::from(dir));
        }
        directory
            .map(std::path::Path::to_path_buf)
            .or_else(|| self.config.directory.clone())
    }

    fn discover_service(&self, launch: bool) -> Result<(String, String), HarnessError> {
        discover(&self.config.executable, launch)
    }

    fn credentials(&self) -> Option<(String, String)> {
        let base = self.base_url.lock().expect("v2 base").clone()?;
        let password = self.password.lock().expect("v2 password").clone()?;
        Some((base, password))
    }

    fn set_credentials(&self, base_url: String, password: String) {
        *self.base_url.lock().expect("v2 base") = Some(base_url);
        *self.password.lock().expect("v2 password") = Some(password);
    }

    fn current_session_status(&self, session: &SessionId) -> Option<SessionState> {
        let deadline = std::time::Instant::now() + STATUS_WAIT;
        loop {
            let status = self
                .session_status
                .lock()
                .expect("v2 session status")
                .get(session)
                .copied();
            if status.is_some() || std::time::Instant::now() >= deadline {
                return status;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn detach(&self) {
        *self.base_url.lock().expect("v2 base") = None;
        *self.password.lock().expect("v2 password") = None;
    }

    fn set_health(&self, state: HarnessHealth) {
        *self.health.lock().expect("v2 health") = state;
    }

    fn stop_event_pump(&mut self) {
        if let Some(stop) = self.pump_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }

    fn fail(&self, detail: impl Into<String>) -> HarnessError {
        let detail = detail.into();
        self.set_health(HarnessHealth::unavailable(detail.clone()));
        HarnessError::Unavailable(detail)
    }

    fn start_event_pump(&mut self) {
        if self.pump.is_some() {
            return;
        }
        if self.credentials().is_none() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        // the SSE stream is long-lived: the shared client's 10 s total
        // timeout killed it every reconnect and lost the turn's events
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let tx = self.tx.clone();
        let session_status = Arc::clone(&self.session_status);
        let pending = Arc::clone(&self.pending);
        let health = Arc::clone(&self.health);
        let base_url = Arc::clone(&self.base_url);
        let password = Arc::clone(&self.password);
        let handle = self.runtime.spawn(async move {
            event_pump(
                http,
                base_url,
                password,
                tx,
                thread_stop,
                session_status,
                pending,
                health,
            )
            .await;
        });
        self.pump = Some(handle);
        self.pump_stop = Some(stop);
    }

    /// Attach to the shared service. `launch` says whether a stopped one may be
    /// started for it.
    fn attach(&mut self, launch: bool) -> Result<(), HarnessError> {
        if let Some((base, password)) = self.credentials() {
            // An attached service may have stopped or restarted at another
            // URL since these credentials were cached. Verify the cached
            // endpoint without spawning anything for a healthy service, and
            // drop the stale credentials so discovery runs again on failure.
            let healthy = matches!(
                self.block_on(self.probe_info(&base, &password)),
                Ok(ref info) if info.get("version").is_some()
            );
            if healthy {
                self.set_health(HarnessHealth::ready());
                self.start_event_pump();
                return Ok(());
            }
            self.stop_event_pump();
            self.detach();
        }
        let (base_url, password) = match self.discover_service(launch) {
            Ok(pair) => pair,
            Err(err) => {
                self.set_health(HarnessHealth::unavailable(format!("{err:?}")));
                return Err(err);
            }
        };
        self.set_credentials(base_url, password);
        let mut probe = self.probe_current();
        if !matches!(&probe, Ok(info) if info.get("version").is_some())
            && let Ok((registered_base, registered_password)) = read_registration()
            && self.credentials() != Some((registered_base.clone(), registered_password.clone()))
        {
            // `service status` and the registration file can briefly disagree
            // while a restarted service rewrites its state; try the registered
            // endpoint once before giving up.
            self.set_credentials(registered_base, registered_password);
            probe = self.probe_current();
        }
        match probe {
            Ok(info) if info.get("version").is_some() => {
                self.set_health(HarnessHealth::ready());
                self.start_event_pump();
                Ok(())
            }
            Ok(_) => {
                self.detach();
                Err(self.fail("opencode v2 did not return /api/info"))
            }
            Err(err) => {
                self.detach();
                Err(self.fail(format!("{err:?}")))
            }
        }
    }

    /// Probe `/api/info` on one endpoint without the retry/rediscovery path,
    /// so `start()` can verify cached credentials before trusting them and
    /// confirm a rediscovered endpoint is the live service.
    async fn probe_info(&self, base: &str, password: &str) -> Result<Value, HarnessError> {
        let url = reqwest::Url::parse(&format!("{}/api/info", base.trim_end_matches('/')))
            .map_err(|err| HarnessError::Failed(format!("invalid v2 URL: {err}")))?;
        let response = self
            .http
            .get(url)
            .basic_auth("opencode", Some(password.to_string()))
            .send()
            .await
            .map_err(|err| HarnessError::Failed(format!("opencode v2 request failed: {err}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(HarnessError::Unavailable(
                "opencode v2 rejected the registration password".into(),
            ));
        }
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return Err(HarnessError::Failed(format!(
                "opencode v2 {status}: {}",
                detail.trim()
            )));
        }
        if status == reqwest::StatusCode::NO_CONTENT || response.content_length() == Some(0) {
            return Ok(json!({}));
        }
        response
            .json()
            .await
            .map_err(|err| HarnessError::Failed(format!("opencode v2 returned bad JSON: {err}")))
    }

    fn probe_current(&self) -> Result<Value, HarnessError> {
        let Some((base, password)) = self.credentials() else {
            return Err(HarnessError::Unavailable(
                "opencode v2 is not attached".into(),
            ));
        };
        self.block_on(self.probe_info(&base, &password))
    }

    fn block_on<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, HarnessError>>,
    ) -> Result<T, HarnessError> {
        self.runtime.block_on(future)
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        location: bool,
        body: Option<Value>,
    ) -> Result<Value, HarnessError> {
        self.request_at(
            method,
            path,
            if location {
                self.config.directory.clone()
            } else {
                None
            },
            body,
        )
        .await
    }

    async fn request_at(
        &self,
        method: reqwest::Method,
        path: &str,
        location_dir: Option<PathBuf>,
        body: Option<Value>,
    ) -> Result<Value, HarnessError> {
        let mut retried_auth = false;
        let mut refreshed = false;
        let mut rediscovered = false;
        loop {
            let Some((base, password)) = self.credentials() else {
                return Err(HarnessError::Unavailable(
                    "opencode v2 is not attached".into(),
                ));
            };
            let mut url = reqwest::Url::parse(&format!("{}{}", base.trim_end_matches('/'), path))
                .map_err(|err| HarnessError::Failed(format!("invalid v2 URL: {err}")))?;
            if let Some(directory) = location_dir.as_ref() {
                url.query_pairs_mut()
                    .append_pair("location[directory]", &directory.to_string_lossy());
            }
            let mut request = self
                .http
                .request(method.clone(), url)
                .basic_auth("opencode", Some(password.clone()));
            if let Some(body) = body.clone() {
                request = request.json(&body);
            }
            let response = match request.send().await {
                Ok(response) => response,
                // Only a connection that was never made proves the service did
                // not see the request. Anything later (a timeout, a dropped
                // answer) may have run it: a second POST would be a second
                // prompt or shell command.
                Err(err) if method != reqwest::Method::GET && !err.is_connect() => {
                    return Err(HarnessError::Failed(format!(
                        "opencode v2 request failed: {err}"
                    )));
                }
                Err(err) => {
                    // the shared service may have restarted on another port
                    // (or rotated its password): the registration file is the
                    // authority, and a connection failure never reaches the
                    // 401 path below, so re-read it here once
                    if !refreshed
                        && let Ok((next_base, next_password)) = read_registration()
                        && (next_base != base || next_password != password)
                    {
                        self.set_credentials(next_base, next_password);
                        refreshed = true;
                        continue;
                    }
                    // the service may have stopped or restarted somewhere the
                    // registration file does not name yet; ask discovery and
                    // retry once against the refreshed credentials. Only a
                    // prompt may start a service its owner stopped.
                    if !rediscovered
                        && let Ok((next_base, next_password)) =
                            self.discover_service(sends_a_prompt(&method, path))
                    {
                        self.set_credentials(next_base, next_password);
                        rediscovered = true;
                        continue;
                    }
                    return Err(HarnessError::Failed(format!(
                        "opencode v2 request failed: {err}"
                    )));
                }
            };
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED {
                if !retried_auth && let Ok((base, password)) = read_registration() {
                    self.set_credentials(base, password);
                    retried_auth = true;
                    continue;
                }
                return Err(HarnessError::Unavailable(
                    "opencode v2 rejected the registration password".into(),
                ));
            }
            if !status.is_success() {
                let detail = response.text().await.unwrap_or_default();
                return Err(HarnessError::Failed(format!(
                    "opencode v2 {status}: {}",
                    detail.trim()
                )));
            }
            if status == reqwest::StatusCode::NO_CONTENT || response.content_length() == Some(0) {
                return Ok(json!({}));
            }
            return response.json().await.map_err(|err| {
                HarnessError::Failed(format!("opencode v2 returned bad JSON: {err}"))
            });
        }
    }

    fn get(&self, path: &str, location: bool) -> Result<Value, HarnessError> {
        self.block_on(self.request(reqwest::Method::GET, path, location, None))
    }

    fn providers_catalog(&self) -> Result<Vec<Provider>, HarnessError> {
        let value = self.get("/api/provider", true)?;
        let mut providers = Vec::new();
        for item in data_array(&value) {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            providers.push(Provider {
                id: id.to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string(),
            });
        }
        Ok(providers)
    }

    fn session_list_path(&self) -> String {
        match self.config.directory.as_ref() {
            Some(directory) => {
                let directory = directory.to_string_lossy();
                path_with_query(
                    "/api/session",
                    &[("limit", "100"), ("directory", directory.as_ref())],
                )
            }
            None => "/api/session?limit=100".into(),
        }
    }

    fn session_from_value(value: &Value) -> Result<SessionSummary, HarnessError> {
        let data = value.get("data").unwrap_or(value);
        session_summary(data)
            .ok_or_else(|| HarnessError::Failed("opencode v2 returned no session".into()))
    }

    /// The IDs the service currently reports as running. The attached stream
    /// only carries status changes, so a fresh host (or a reconnect that
    /// missed the start) cannot learn an already-running turn from SSE alone.
    fn active_session_ids(&self) -> Result<std::collections::HashSet<SessionId>, HarnessError> {
        let value = self.get("/api/session/active", false)?;
        let active = value
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                HarnessError::Failed(
                    "opencode v2 active sessions response has no data object".into(),
                )
            })?;
        Ok(active.keys().map(|id| SessionId::new(id.clone())).collect())
    }

    /// Align the session's stored agent/model with the choice a prompt carried.
    /// The current session is read first so an unchanged choice sends no
    /// switch request (which would emit bogus agent-switched rows). The read
    /// is best-effort: a failed lookup must not block a prompt that the
    /// service could still accept, and an invalid agent/model is left for the
    /// session endpoint to reject with its own error instead of being
    /// silently ignored here.
    fn apply_prompt_choice(
        &mut self,
        session: &SessionId,
        choice: &ModelChoice,
    ) -> Result<(), HarnessError> {
        if choice.agent.is_none() && choice.model.is_none() {
            return Ok(());
        }
        let path = format!("/api/session/{}", session.as_str());
        let value = self.get(&path, false).ok();
        let info = value
            .as_ref()
            .map(|value| value.get("data").unwrap_or(value));
        if let Some(agent) = choice.agent.as_deref() {
            let same_agent = info
                .and_then(|info| info.get("agent"))
                .and_then(Value::as_str)
                == Some(agent);
            if !same_agent {
                self.block_on(self.request(
                    reqwest::Method::POST,
                    &format!("{path}/agent"),
                    false,
                    Some(json!({ "agent": agent })),
                ))?;
            }
        }
        if let Some(model) = choice.model.as_deref() {
            let reference = model_reference(model, choice.variant.as_deref());
            let same_model = info.is_some_and(|info| {
                let current = info.get("model");
                let same_model = current
                    .and_then(|model| model.get("providerID"))
                    .and_then(Value::as_str)
                    == reference.get("providerID").and_then(Value::as_str)
                    && current
                        .and_then(|model| model.get("id"))
                        .and_then(Value::as_str)
                        == reference.get("id").and_then(Value::as_str);
                // an absent variant in the choice is "no preference", not a
                // request to drop the variant the session already runs
                let same_variant = match choice.variant.as_deref() {
                    Some(variant) => {
                        current
                            .and_then(|model| model.get("variant"))
                            .and_then(Value::as_str)
                            == Some(variant)
                    }
                    None => true,
                };
                same_model && same_variant
            });
            if !same_model {
                self.block_on(self.request(
                    reqwest::Method::POST,
                    &format!("{path}/model"),
                    false,
                    Some(json!({ "model": reference })),
                ))?;
            }
        }
        Ok(())
    }
}

impl Harness for OpenCodeV2Harness {
    fn id(&self) -> HarnessId {
        self.id.clone()
    }

    fn health(&self) -> HarnessHealth {
        self.health.lock().expect("v2 health").clone()
    }

    fn start(&mut self) -> Result<(), HarnessError> {
        self.attach(true)
    }

    fn start_attached(&mut self) -> Result<(), HarnessError> {
        self.attach(false)
    }

    fn revive(&mut self) -> Result<(), HarnessError> {
        self.attach(true)
    }

    fn stop(&mut self) -> Result<(), HarnessError> {
        self.stop_event_pump();
        self.detach();
        self.set_health(HarnessHealth::unavailable("disconnected"));
        let _ = self.tx.try_send(HarnessEvent::Disconnected {
            reason: Some("disconnected".into()),
        });
        Ok(())
    }

    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError> {
        self.providers_catalog()
    }

    fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
        let value = self.get("/api/model", true)?;
        let mut models = Vec::new();
        for item in data_array(&value) {
            if item.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let provider = item
                .get("providerID")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            models.push(Model {
                key: format!("{provider}/{id}"),
                provider,
                variants: variant_names(item.get("variants")),
                context_limit: item
                    .pointer("/limit/context")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            });
        }
        Ok(models)
    }

    fn agents(&mut self) -> Result<Vec<Agent>, HarnessError> {
        let value = self.get("/api/agent", true)?;
        let mut agents = Vec::new();
        for item in data_array(&value) {
            let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
            else {
                continue;
            };
            agents.push(Agent {
                name: id.to_string(),
                mode: item
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("all")
                    .to_string(),
                hidden: item.get("hidden").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        Ok(agents)
    }

    fn commands(
        &mut self,
        session: Option<&SessionId>,
        directory: Option<&std::path::Path>,
    ) -> Result<Vec<Command>, HarnessError> {
        let location = self.catalog_location(session, directory);
        let value =
            self.block_on(self.request_at(reqwest::Method::GET, "/api/command", location, None))?;
        let mut commands = Vec::new();
        for item in data_array(&value) {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            commands.push(Command {
                name: name.to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(commands)
    }

    fn skills(
        &mut self,
        session: Option<&SessionId>,
        directory: Option<&std::path::Path>,
    ) -> Result<Vec<Skill>, HarnessError> {
        let location = self.catalog_location(session, directory);
        let value =
            self.block_on(self.request_at(reqwest::Method::GET, "/api/skill", location, None))?;
        let mut skills = Vec::new();
        for item in data_array(&value) {
            let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
            else {
                continue;
            };
            skills.push(Skill {
                id: id.to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(skills)
    }

    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
        let value = self.get(&self.session_list_path(), false)?;
        Ok(data_array(&value).filter_map(session_summary).collect())
    }

    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError> {
        let value = self.get(&format!("/api/session/{}", session.as_str()), false)?;
        Self::session_from_value(&value)
    }

    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError> {
        // v2 publishes one event log per session; the history read is the same
        // log, paged. It is the only way an existing attached chat can show
        // what happened before this launch — the live stream only carries what
        // is running now.
        let mut history = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            // spec: a cursor page must not combine with `order`, so only the
            // first page names the direction
            let path = match &cursor {
                Some(cursor) => format!(
                    "/api/session/{}/message?limit=200&cursor={}",
                    session.as_str(),
                    encode_query_component(cursor)
                ),
                None => format!(
                    "/api/session/{}/message?limit=200&order=asc",
                    session.as_str()
                ),
            };
            let value = self.get(&path, false)?;
            let items = value
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &items {
                if let Some(message) = history_message(session, item) {
                    history.push(message);
                }
            }
            let next = value
                .pointer("/cursor/next")
                .and_then(Value::as_str)
                .map(str::to_string);
            match next {
                // a cursor the server already gave us would loop forever on a
                // broken service; the guard is the read's own handbrake
                Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                _ => break,
            }
            if items.is_empty() {
                break;
            }
        }
        Ok(history)
    }

    fn observe_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        let _summary = match self.session(session) {
            Ok(summary) => summary,
            Err(HarnessError::Failed(message) | HarnessError::Unavailable(message))
                // the status, not any text that happens to hold the number
                if message.starts_with("opencode v2 404") =>
            {
                return Ok(TurnObservation::MissingSession);
            }
            Err(error) => return Err(error),
        };
        let history = self.transcript(session)?;
        let permissions = self.permissions(session)?;
        let questions = self.forms(session)?;
        if !permissions.is_empty() || !questions.is_empty() {
            // Pending asks win and do not need live status.
            return Ok(super::observation::classify_turn_observation(
                super::observation::TurnEvidence {
                    history: &history,
                    request,
                    active: None,
                    turn_completed: false,
                    message_completion_is_terminal: true,
                    permissions,
                    questions,
                    allow_never_accepted: false,
                    ask_state_known: true,
                },
            ));
        }
        // The service's active map is authoritative: the volatile SSE stream
        // does not replay statuses, so after a host restart a still-running
        // turn would otherwise read as "unknown" and be marked interrupted.
        let (active, idle) = match self.active_session_ids() {
            Ok(active) => {
                let busy = active.contains(session);
                (Some(busy), !busy)
            }
            Err(_) => {
                let status = self.current_session_status(session);
                (
                    status.map(|state| matches!(state, SessionState::Busy | SessionState::Retry)),
                    status == Some(SessionState::Idle),
                )
            }
        };
        let allow_never_accepted = idle;
        Ok(super::observation::classify_turn_observation(
            super::observation::TurnEvidence {
                history: &history,
                request,
                active,
                turn_completed: idle,
                message_completion_is_terminal: true,
                permissions,
                questions,
                allow_never_accepted,
                ask_state_known: true,
            },
        ))
    }

    /// The same evidence as [`Self::observe_turn`] from bounded reads that
    /// never start a service. It also hands over what the stream may have
    /// lost: asks, and the failure of a turn whose end was never heard.
    fn probe_active_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        let Some((base, password)) = self.credentials() else {
            return Err(HarnessError::Unavailable(
                "opencode v2 is not attached".into(),
            ));
        };
        let reader = V2Reader {
            http: self.http.clone(),
            base,
            password,
        };
        let read = match self.runtime.block_on(reader.session(session)) {
            Ok(read) => read,
            Err(V2ReadError::NotFound) => return Ok(TurnObservation::MissingSession),
            Err(V2ReadError::Failed(error)) => return Err(HarnessError::Failed(error)),
        };
        let mut events = ask_events(&self.pending, session, &read);
        let failed = read.ended.as_ref().filter(|end| {
            !read.active
                && end.error.is_some()
                && super::observation::matching_prompt_index(&read.history, request).is_some()
        });
        if let Some(end) = failed {
            events.extend(turn_end_events(session, end));
        }
        let failure = failed.and_then(|end| end.error.clone());
        for event in events {
            let _ = self.tx.try_send(event);
        }
        if let Some(error) = failure {
            return Ok(TurnObservation::Indeterminate {
                reason: format!("the service recorded the turn's end: {error}"),
            });
        }
        Ok(super::observation::classify_turn_observation(
            super::observation::TurnEvidence {
                history: &read.history,
                request,
                active: Some(read.active),
                turn_completed: !read.active,
                message_completion_is_terminal: true,
                permissions: read.permissions,
                questions: read.questions,
                // A prompt just handed over may not be stored yet.
                allow_never_accepted: false,
                ask_state_known: true,
            },
        ))
    }

    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError> {
        let mut body = json!({});
        // only a real title rides along; the draft placeholder is left out
        // so the service can generate one and announce it as session.renamed
        if let Some(title) = spec.title.filter(|title| title != DRAFT_TITLE) {
            body["title"] = json!(title);
        }
        if let Some(parent) = spec.parent {
            body["parentID"] = json!(parent.as_str());
        }
        if let Some(agent) = spec.choice.agent {
            body["agent"] = json!(agent);
        }
        if let Some(model) = spec.choice.model.as_deref() {
            body["model"] = model_reference(model, spec.choice.variant.as_deref());
        }
        let directory = spec.directory.or_else(|| self.config.directory.clone());
        if let Some(directory) = directory {
            body["location"] = json!({ "directory": directory.to_string_lossy() });
        }
        let value =
            self.block_on(self.request(reqwest::Method::POST, "/api/session", false, Some(body)))?;
        Self::session_from_value(&value)
    }

    fn fork_session(
        &mut self,
        session: &SessionId,
        before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError> {
        let mut body = json!({});
        if let Some(before) = before {
            body["before"] = json!(before);
        }
        let value = self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/fork", session.as_str()),
            false,
            Some(body),
        ))?;
        Self::session_from_value(&value)
    }

    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::PATCH,
            &format!("/api/session/{}", session.as_str()),
            false,
            Some(json!({ "title": title })),
        ))
        .map(|_| ())
    }

    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::DELETE,
            &format!("/api/session/{}", session.as_str()),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError> {
        // The v2 service keeps the agent and model on the session; a prompt
        // carries only the text (`agents` on the wire is the list of
        // @-mentioned subagents, as objects with a `name`, not the session's
        // own agent). A composer choice that changed since the session was
        // created must be switched through the session's own endpoints first,
        // or the service keeps answering with the old agent/model.
        let Prompt {
            text,
            choice,
            command,
            skill,
            attachments,
            ..
        } = prompt;
        self.apply_prompt_choice(session, &choice)?;
        if let Some(skill_run) = skill {
            // Skills live in v2's skill registry, not its command registry:
            // `/command` answers 404 for them. Attach the skill on the prompt
            // route exactly like OpenCode's own TUI does — the skill's
            // instructions are materialized server-side and the user's
            // argument text stays a normal user message (which transcript
            // history and probes read back to settle the run).
            let prompt_text = if skill_run.text.trim().is_empty() {
                format!("@{}", skill_run.name)
            } else {
                skill_run.text
            };
            let mut body = json!({
                "text": prompt_text,
                "skills": [{ "id": skill_run.name }],
            });
            if !attachments.is_empty() {
                body["files"] = json!(prompt_files_json(&attachments));
            }
            return self
                .block_on(self.request(
                    reqwest::Method::POST,
                    &format!("/api/session/{}/prompt", session.as_str()),
                    false,
                    Some(body),
                ))
                .map(|_| ());
        }
        if let Some(mut command) = command {
            if command.text.is_empty() {
                command.text = text;
            }
            let mut body = json!({
                "name": command.name,
                "text": command.text,
            });
            if !attachments.is_empty() {
                body["files"] = json!(prompt_files_json(&attachments));
            }
            return self
                .block_on(self.request(
                    reqwest::Method::POST,
                    &format!("/api/session/{}/command", session.as_str()),
                    false,
                    Some(body),
                ))
                .map(|_| ());
        }
        let mut body = json!({ "text": text });
        if !attachments.is_empty() {
            let files: Vec<Value> = attachments
                .iter()
                .map(|attachment| {
                    let mime = if attachment.mime.trim().is_empty() {
                        "application/octet-stream"
                    } else {
                        attachment.mime.as_str()
                    };
                    json!({
                        "uri": format!("data:{mime};base64,{}", crate::base64_encode(&attachment.bytes)),
                        "name": attachment.filename,
                    })
                })
                .collect();
            body["files"] = json!(files);
        }
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/prompt", session.as_str()),
            false,
            Some(body),
        ))
        .map(|_| ())
    }

    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/interrupt", session.as_str()),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn compact(&mut self, session: &SessionId, _model: Option<&str>) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/compact", session.as_str()),
            false,
            Some(json!({})),
        ))
        .map(|_| ())
    }

    fn run_command(
        &mut self,
        session: &SessionId,
        command: CommandRun,
    ) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/command", session.as_str()),
            false,
            Some(json!({ "name": command.name, "text": command.text })),
        ))
        .map(|_| ())
    }

    fn activate_skill(&mut self, session: &SessionId, skill: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/experimental/session/{}/skill", session.as_str()),
            false,
            Some(json!({ "id": skill })),
        ))
        .map(|_| ())
    }

    fn permissions(&mut self, session: &SessionId) -> Result<Vec<PermissionRequest>, HarnessError> {
        let value = self.get(
            &format!("/api/session/{}/permission", session.as_str()),
            false,
        )?;
        Ok(list_values(&value)
            .filter_map(permission_from_value)
            .collect())
    }

    fn reply_permission(
        &mut self,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError> {
        let reply = match decision {
            PermissionDecision::Once => "once",
            PermissionDecision::Always => "always",
            PermissionDecision::Reject => "reject",
        };
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!(
                "/api/session/{}/permission/{}/reply",
                session.as_str(),
                request
            ),
            false,
            Some(json!({ "decision": reply })),
        ))
        .map(|_| ())
    }

    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError> {
        let value = self.get(&format!("/api/session/{}/form", session.as_str()), false)?;
        Ok(list_values(&value).filter_map(form_from_value).collect())
    }

    fn reply_form(
        &mut self,
        session: &SessionId,
        form: &str,
        mut answer: FormAnswer,
    ) -> Result<(), HarnessError> {
        // The card shows labels and collects text; the service checks values
        // and types, and a refused reply leaves the agent blocked. The form
        // itself says what each field takes.
        match self.get(&format!("/api/session/{}/form", session.as_str()), false) {
            Ok(value) => {
                if let Some(raw) = list_values(&value).find(|raw| {
                    raw.get("id")
                        .or_else(|| raw.get("formID"))
                        .and_then(Value::as_str)
                        == Some(form)
                }) {
                    shape_form_answer(raw, &mut answer);
                }
            }
            Err(err) => tracing::warn!("form {form} could not be read before its reply: {err}"),
        }
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/form/{}/reply", session.as_str(), form),
            false,
            Some(json!({ "answer": answer.values })),
        ))
        .map(|_| ())
    }

    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError> {
        let value = self.get(&format!("/api/session/{}/diff", session.as_str()), false)?;
        Ok(list_values(&value).filter_map(file_diff).collect())
    }

    fn find_files(&mut self, _query: &str) -> Result<Vec<String>, HarnessError> {
        Err(HarnessError::Unsupported("find_files"))
    }

    fn forget_session(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
        // the attached adapter keeps no folded per-session state
        Ok(())
    }

    fn inbox(&mut self, session: &SessionId) -> Result<Vec<InboxItem>, HarnessError> {
        let value = self.get(&format!("/api/session/{}/inbox", session.as_str()), false)?;
        Ok(list_values(&value).filter_map(inbox_item).collect())
    }

    fn update_inbox(
        &mut self,
        session: &SessionId,
        item: &str,
        delivery: InboxDelivery,
    ) -> Result<(), HarnessError> {
        let delivery = match delivery {
            InboxDelivery::Queue => "queue",
            InboxDelivery::Steer => "steer",
        };
        self.block_on(self.request(
            reqwest::Method::PATCH,
            &format!("/api/session/{}/inbox/{}", session.as_str(), item),
            false,
            Some(json!({ "delivery": delivery })),
        ))
        .map(|_| ())
    }

    fn cancel_inbox(&mut self, session: &SessionId, item: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::DELETE,
            &format!("/api/session/{}/inbox/{}", session.as_str(), item),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn stage_revert(&mut self, session: &SessionId, before: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/revert/stage", session.as_str()),
            false,
            Some(json!({ "messageID": before })),
        ))
        .map(|_| ())
    }

    fn commit_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/revert/commit", session.as_str()),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn clear_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::DELETE,
            &format!("/api/session/{}/revert", session.as_str()),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn run_shell(&mut self, session: &SessionId, command: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/shell", session.as_str()),
            false,
            Some(json!({ "command": command })),
        ))
        .map(|_| ())
    }

    fn background_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::POST,
            &format!("/api/session/{}/background", session.as_str()),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError> {
        let value = self.block_on(self.request_at(
            reqwest::Method::GET,
            "/api/mcp",
            self.mcp_location_dir(),
            None,
        ))?;
        Ok(data_array(&value).filter_map(mcp_server).collect())
    }

    fn set_mcp_location(&mut self, directory: Option<PathBuf>) {
        self.mcp_location = directory;
    }

    fn add_mcp(&mut self, config: McpConfig) -> Result<(), HarnessError> {
        let mut body = if let Some(command) = config.command.as_deref() {
            json!({
                "type": "local",
                "command": command.split_whitespace().collect::<Vec<_>>(),
            })
        } else if let Some(url) = config.url.as_deref() {
            json!({ "type": "remote", "url": url })
        } else {
            return Err(HarnessError::Failed(
                "an MCP server needs a command or a url".into(),
            ));
        };
        if !config.env.is_empty() {
            body["environment"] = json!(config.env);
        }
        self.block_on(self.request(
            reqwest::Method::PUT,
            &format!("/api/experimental/mcp/{}", config.name),
            false,
            Some(json!({ "config": body })),
        ))
        .map(|_| ())
    }

    fn connect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.block_on(self.request_at(
            reqwest::Method::POST,
            &format!("/api/experimental/mcp/{name}/connect"),
            self.mcp_location_dir(),
            None,
        ))
        .map(|_| ())
    }

    fn disconnect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.block_on(self.request_at(
            reqwest::Method::POST,
            &format!("/api/experimental/mcp/{name}/disconnect"),
            self.mcp_location_dir(),
            None,
        ))
        .map(|_| ())
    }

    fn remove_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.block_on(self.request(
            reqwest::Method::DELETE,
            &format!("/api/experimental/mcp/{name}"),
            false,
            None,
        ))
        .map(|_| ())
    }

    fn events(&self) -> Receiver<HarnessEvent> {
        self.rx.clone()
    }
}

impl Drop for OpenCodeV2Harness {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// ---- discovery -----------------------------------------------------------

enum ServiceStatus {
    Running(String),
    Stopped,
}

/// The requests that stand for "send this": creating the session a prompt
/// goes to, a prompt and a command.
fn sends_a_prompt(method: &reqwest::Method, path: &str) -> bool {
    *method == reqwest::Method::POST
        && (path == "/api/session" || path.ends_with("/prompt") || path.ends_with("/command"))
}

fn discover(executable: &str, launch: bool) -> Result<(String, String), HarnessError> {
    match service_status(executable)? {
        ServiceStatus::Running(url) => {
            let (_, password) = read_registration()?;
            Ok((url, password))
        }
        ServiceStatus::Stopped if !launch => Err(HarnessError::Unavailable(
            "the OpenCode v2 service is stopped; send a message or press Start to start it".into(),
        )),
        ServiceStatus::Stopped => {
            service_start(executable)?;
            let mut running = None;
            for _ in 0..START_POLLS {
                std::thread::sleep(START_POLL_INTERVAL);
                if let ServiceStatus::Running(url) = service_status(executable)? {
                    running = Some(url);
                    break;
                }
            }
            let Some(url) = running else {
                return Err(HarnessError::Unavailable(
                    "opencode v2 service did not start".into(),
                ));
            };
            let (_, password) = read_registration()?;
            Ok((url, password))
        }
    }
}

fn service_status(executable: &str) -> Result<ServiceStatus, HarnessError> {
    let output = ProcessCommand::new(executable)
        .args(["service", "status"])
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                HarnessError::Unavailable("opencode CLI not found".into())
            } else {
                HarnessError::Unavailable(format!("opencode service status failed: {err}"))
            }
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(HarnessError::Unavailable(format!(
            "opencode service status failed: {}",
            detail.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let status = stdout.trim();
    if status == "stopped" {
        Ok(ServiceStatus::Stopped)
    } else if status.starts_with("http://") || status.starts_with("https://") {
        Ok(ServiceStatus::Running(status.to_string()))
    } else {
        Err(HarnessError::Unavailable(format!(
            "unexpected opencode service status: {status}"
        )))
    }
}

fn service_start(executable: &str) -> Result<(), HarnessError> {
    let output = ProcessCommand::new(executable)
        .args(["service", "start"])
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                HarnessError::Unavailable("opencode CLI not found".into())
            } else {
                HarnessError::Unavailable(format!("opencode service start failed: {err}"))
            }
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(HarnessError::Unavailable(format!(
            "opencode service start failed: {}",
            detail.trim()
        )));
    }
    Ok(())
}

fn registration_path() -> PathBuf {
    let root = if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(xdg)
    } else if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("opencode").join("state")
    } else {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".local")
            .join("state")
    };
    root.join("opencode").join("service.json")
}

#[derive(Deserialize)]
struct Registration {
    url: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pid: Option<u64>,
}

fn read_registration() -> Result<(String, String), HarnessError> {
    let path = registration_path();
    read_registration_at(&path)
}

fn read_registration_at(path: &PathBuf) -> Result<(String, String), HarnessError> {
    let text = std::fs::read_to_string(&path).map_err(|_| {
        HarnessError::Unavailable(format!(
            "opencode v2 registration file is missing: {}",
            path.display()
        ))
    })?;
    let registration: Registration = serde_json::from_str(&text).map_err(|err| {
        HarnessError::Unavailable(format!("opencode v2 registration file is invalid: {err}"))
    })?;
    let password = registration.password.ok_or_else(|| {
        HarnessError::Unavailable("opencode v2 registration file has no password".into())
    })?;
    Ok((registration.url.trim_end_matches('/').to_string(), password))
}

// ---- wire helpers --------------------------------------------------------

/// `PromptInput.FileAttachment` on `/prompt` and `/command` carries the inline
/// data URI plus a display name.
fn prompt_files_json(attachments: &[crate::harness::Attachment]) -> Vec<Value> {
    attachments
        .iter()
        .map(|attachment| {
            let mime = if attachment.mime.trim().is_empty() {
                "application/octet-stream"
            } else {
                attachment.mime.as_str()
            };
            json!({
                "uri": format!(
                    "data:{mime};base64,{}",
                    crate::base64_encode(&attachment.bytes)
                ),
                "name": attachment.filename,
            })
        })
        .collect()
}

fn data_array(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn list_values(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .into_iter()
        .flatten()
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str().map(str::to_string).or_else(|| {
                    item.get("value")
                        .or_else(|| item.get("label"))
                        .or_else(|| item.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
            })
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn permission_from_value(value: &Value) -> Option<PermissionRequest> {
    let id = value
        .get("id")
        .or_else(|| value.get("requestID"))
        .and_then(Value::as_str)?;
    let session = value
        .get("sessionID")
        .or_else(|| value.get("sessionId"))
        .and_then(Value::as_str)
        .map(SessionId::new)?;
    Some(PermissionRequest {
        id: id.to_string(),
        session,
        action: value
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("permission")
            .to_string(),
        resources: string_list(value.get("resources")),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        diff: value
            .pointer("/metadata/diff")
            .and_then(Value::as_str)
            .or_else(|| value.get("diff").and_then(Value::as_str))
            .map(str::to_string),
    })
}

fn form_from_value(value: &Value) -> Option<FormRequest> {
    let id = value
        .get("id")
        .or_else(|| value.get("formID"))
        .and_then(Value::as_str)?;
    let session = value
        .get("sessionID")
        .or_else(|| value.get("sessionId"))
        .and_then(Value::as_str)
        .map(SessionId::new)?;
    let fields = value
        .get("fields")
        .and_then(Value::as_array)
        .map(|fields| fields.iter().filter_map(form_field).collect())
        .unwrap_or_default();
    Some(FormRequest {
        id: id.to_string(),
        session,
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Question")
            .to_string(),
        fields,
    })
}

fn form_field(value: &Value) -> Option<FormField> {
    // v2's wire field names are `key`/`type`/`options[{value,label}]`; the
    // older id/kind spellings stay accepted for a pre-v2 service
    let id = value
        .get("key")
        .or_else(|| value.get("id"))
        .or_else(|| value.get("fieldID"))
        .and_then(Value::as_str)?;
    let raw = value
        .get("kind")
        .or_else(|| value.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("string")
        .to_ascii_lowercase();
    let kind = match raw.as_str() {
        "number" => FormFieldKind::Number,
        "integer" => FormFieldKind::Integer,
        "boolean" | "bool" => FormFieldKind::Boolean,
        "multiselect" | "multi-select" | "multi_select" => FormFieldKind::Multiselect,
        "external" => FormFieldKind::External,
        _ => FormFieldKind::Text,
    };
    Some(FormField {
        id: id.to_string(),
        title: value
            .get("title")
            .or_else(|| value.get("label"))
            .or_else(|| value.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string(),
        kind,
        required: value
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        options: form_options(value.get("options")),
    })
}

/// Rewrites an answer to the values and types the raw form's fields take.
/// What it cannot read stays as it was given, for the service to judge.
fn shape_form_answer(form: &Value, answer: &mut FormAnswer) {
    for raw in form
        .get("fields")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(field) = form_field(raw) else {
            continue;
        };
        let Some(given) = answer.values.get(&field.id).cloned() else {
            continue;
        };
        let by_label = |given: Value| -> Value {
            let Some(text) = given.as_str() else {
                return given;
            };
            raw.get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|option| option.get("label").and_then(Value::as_str) == Some(text))
                .and_then(|option| option.get("value").cloned())
                .unwrap_or(given)
        };
        let shaped = match (field.kind, given) {
            (FormFieldKind::Multiselect, Value::Array(items)) => {
                Value::Array(items.into_iter().map(by_label).collect())
            }
            (FormFieldKind::Multiselect, one) => Value::Array(vec![by_label(one)]),
            // the GUI's shape for "nothing entered"
            (_, Value::Array(items)) if items.is_empty() => {
                answer.values.remove(&field.id);
                continue;
            }
            (kind, one) => {
                let one = by_label(one);
                let text = one.as_str().map(str::trim).unwrap_or_default();
                let typed = match kind {
                    FormFieldKind::Integer => text.parse::<i64>().ok().map(Value::from),
                    FormFieldKind::Number => text
                        .parse::<i64>()
                        .ok()
                        .map(Value::from)
                        .or_else(|| text.parse::<f64>().ok().map(Value::from)),
                    FormFieldKind::Boolean => match text.to_ascii_lowercase().as_str() {
                        "true" | "yes" => Some(Value::Bool(true)),
                        "false" | "no" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    _ => None,
                };
                typed.unwrap_or(one)
            }
        };
        answer.values.insert(field.id, shaped);
    }
}

/// A v2 option names its answer in `value` but shows `label`; fall back to a
/// plain string for the pre-v2 shape.
fn form_options(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    option
                        .get("label")
                        .or_else(|| option.get("value"))
                        .and_then(Value::as_str)
                        .or_else(|| option.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn permission_decision(value: &Value) -> Option<PermissionDecision> {
    match value
        .get("reply")
        .or_else(|| value.get("decision"))
        .and_then(Value::as_str)
    {
        Some("once") => Some(PermissionDecision::Once),
        Some("always") => Some(PermissionDecision::Always),
        Some("reject") => Some(PermissionDecision::Reject),
        _ => None,
    }
}

fn file_diff(value: &Value) -> Option<FileDiff> {
    let path = value
        .get("path")
        .or_else(|| value.get("file"))
        .or_else(|| value.get("filename"))
        .and_then(Value::as_str)?;
    let patch = value
        .get("patch")
        .or_else(|| value.get("diff"))
        .or_else(|| value.get("text"))
        .and_then(Value::as_str)?;
    Some(FileDiff {
        path: path.to_string(),
        patch: patch.to_string(),
    })
}

fn inbox_item(value: &Value) -> Option<InboxItem> {
    let id = value
        .get("id")
        .or_else(|| value.get("inboxID"))
        .and_then(Value::as_str)?;
    let session = value
        .get("sessionID")
        .and_then(Value::as_str)
        .map(SessionId::new)?;
    let kind = match value.get("type").and_then(Value::as_str).unwrap_or("user") {
        "synthetic" => InboxKind::Synthetic,
        "compaction" => InboxKind::Compaction,
        "move" => InboxKind::Move,
        _ => InboxKind::User,
    };
    let delivery = match value
        .get("delivery")
        .and_then(Value::as_str)
        .unwrap_or("queue")
    {
        "steer" => InboxDelivery::Steer,
        _ => InboxDelivery::Queue,
    };
    Some(InboxItem {
        id: id.to_string(),
        session,
        kind,
        delivery,
    })
}

fn mcp_server(value: &Value) -> Option<McpServer> {
    let name = value.get("name").and_then(Value::as_str)?;
    let status = value
        .get("status")
        .and_then(|status| {
            status
                .as_str()
                .or_else(|| status.get("status").and_then(Value::as_str))
        })
        .unwrap_or("pending");
    let status = match status {
        "connected" => McpStatus::Connected,
        "disabled" => McpStatus::Disabled,
        "failed" => McpStatus::Failed,
        "needs_auth" => McpStatus::NeedsAuth,
        _ => McpStatus::Pending,
    };
    Some(McpServer {
        name: name.to_string(),
        status,
    })
}

fn variant_names(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_string))
                    .or_else(|| item.get("name").and_then(Value::as_str).map(str::to_string))
            })
            .collect(),
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn model_reference(model: &str, variant: Option<&str>) -> Value {
    let (provider, id) = match model.split_once('/') {
        Some((provider, id)) => (provider, id),
        None => (model, ""),
    };
    let mut reference = json!({ "providerID": provider, "id": id });
    if let Some(variant) = variant {
        reference["variant"] = json!(variant);
    }
    reference
}

fn session_summary(value: &Value) -> Option<SessionSummary> {
    let id = value.get("id").and_then(Value::as_str)?;
    let updated_ms = value
        .pointer("/time/updated")
        .and_then(Value::as_i64)
        .or_else(|| value.get("updatedAt").and_then(Value::as_i64))
        .unwrap_or(0);
    Some(SessionSummary {
        id: SessionId::new(id),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(DRAFT_TITLE)
            .to_string(),
        created_ms: value
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .or_else(|| value.get("createdAt").and_then(Value::as_i64))
            .unwrap_or(0),
        // a forked chat names its source in `fork` (and may also carry
        // parentID); it is a top-level chat, not a subagent child, so the
        // store must not file it under the parent's Agents section
        parent: match value.get("fork") {
            Some(_) => None,
            None => value
                .get("parentID")
                .and_then(Value::as_str)
                .or_else(|| value.get("parentId").and_then(Value::as_str))
                .map(SessionId::new),
        },
        directory: value
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .or_else(|| value.get("directory").and_then(Value::as_str))
            .map(PathBuf::from),
        updated_ms,
        running: false,
        origin: None,
    })
}

fn path_with_query(path: &str, pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse(&format!("http://v2.local{path}")).expect("v2 path");
    for (key, value) in pairs {
        url.query_pairs_mut().append_pair(key, value);
    }
    let query = url
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    format!("{}{}", url.path(), query)
}

// ---- event stream --------------------------------------------------------

/// The v2 stream has no part ids: text and reasoning deltas are keyed by
/// `(assistantMessageID, ordinal)`, tools by their assistant-scoped tool id.
/// This state turns those deltas back into the full snapshots the app stores.
///
/// A dropped stream loses deltas for good. Text it was carrying cannot be
/// continued from the next delta (the answer would close over the hole), so a
/// part with a hole stays silent until its block ends and is then read whole
/// from the service.
#[derive(Default)]
struct V2StreamState {
    text: HashMap<V2TextKey, V2Text>,
    tools: HashMap<(SessionId, String, String), ToolSnapshot>,
    /// Sessions whose turn the stream is carrying.
    live: HashSet<SessionId>,
    /// The stream dropped at least once, so a part first seen now may have
    /// started in the gap.
    resumed: bool,
    /// Messages whose start this connection saw: nothing of them is missing.
    whole: HashSet<(SessionId, String)>,
    /// A part with a hole finished a block: read this session again.
    reread: Option<SessionId>,
}

/// Session, assistant message, and whether it is the reasoning text.
type V2TextKey = (SessionId, String, bool);

/// One message's text so far, block by block.
#[derive(Default)]
struct V2Text {
    blocks: BTreeMap<u64, String>,
    gapped: bool,
}

impl V2Text {
    fn joined(&self) -> String {
        self.blocks.values().map(String::as_str).collect()
    }
}

impl V2StreamState {
    fn text_entry(&mut self, key: &V2TextKey) -> &mut V2Text {
        let gapped = self.resumed && !self.whole.contains(&(key.0.clone(), key.1.clone()));
        self.text.entry(key.clone()).or_insert_with(|| V2Text {
            blocks: BTreeMap::new(),
            gapped,
        })
    }

    fn note_live(&mut self, event: &HarnessEvent) {
        match event {
            HarnessEvent::SessionStatus {
                session,
                state: SessionState::Idle,
            }
            | HarnessEvent::SessionDeleted { session } => {
                self.live.remove(session);
                // The turn is over; its text is not needed to build on.
                self.text.retain(|key, _| &key.0 != session);
                self.tools.retain(|key, _| &key.0 != session);
                self.whole.retain(|key| &key.0 != session);
            }
            HarnessEvent::SessionStatus { session, .. } => {
                self.live.insert(session.clone());
            }
            HarnessEvent::PartSnapshot { part } => {
                self.live.insert(part.session.clone());
            }
            HarnessEvent::PermissionAsked { request } => {
                self.live.insert(request.session.clone());
            }
            HarnessEvent::QuestionAsked { request } => {
                self.live.insert(request.session.clone());
            }
            _ => {}
        }
    }

    fn stream_dropped(&mut self) {
        self.resumed = true;
        self.whole.clear();
        self.reread = None;
        for text in self.text.values_mut() {
            text.gapped = true;
        }
    }

    /// The sessions to read again after a reattach.
    fn take_interrupted(&mut self) -> Vec<SessionId> {
        if !self.resumed {
            return Vec::new();
        }
        std::mem::take(&mut self.live).into_iter().collect()
    }

    /// Takes a stored part over what the stream had. False when it adds
    /// nothing: the service stores a block's text only once the block ends, so
    /// a running block reads shorter than what is already shown.
    fn adopt_stored(&mut self, session: &SessionId, message: &str, part: &HistoryPart) -> bool {
        let (stored, reasoning) = match &part.payload {
            PartPayload::Text(text) => (text, false),
            PartPayload::Reasoning(text) => (text, true),
            PartPayload::Tool(tool) => {
                let id = part.id.rsplit(":tool:").next().unwrap_or_default();
                self.tools.insert(
                    (session.clone(), message.to_string(), id.to_string()),
                    tool.clone(),
                );
                return true;
            }
            _ => return true,
        };
        let entry = self.text_entry(&(session.clone(), message.to_string(), reasoning));
        if !entry.gapped || entry.joined().starts_with(stored.as_str()) {
            return false;
        }
        entry.blocks = BTreeMap::from([(0, stored.clone())]);
        true
    }
}

async fn event_pump(
    http: reqwest::Client,
    base_url: Arc<Mutex<Option<String>>>,
    password: Arc<Mutex<Option<String>>>,
    tx: Sender<HarnessEvent>,
    stop: Arc<AtomicBool>,
    session_status: Arc<Mutex<HashMap<SessionId, SessionState>>>,
    pending: Arc<PendingApprovals>,
    health: Arc<Mutex<HarnessHealth>>,
) {
    let mut state = V2StreamState::default();
    // Failed attaches since the stream last worked.
    let mut attempts = 0u32;
    // Snapshot the registration once: only a registration that changes from
    // here on overrides the shared credentials, so a stale file cannot undo a
    // freshly rediscovered endpoint.
    let mut seen_registration = read_registration().ok();
    while !stop.load(Ordering::SeqCst) {
        // the service may have been restarted on a new port or rotated its
        // password; re-read the registration for every attach attempt so the
        // pump is not pinned to a dead endpoint forever
        if let Ok(next) = read_registration() {
            let changed = seen_registration.as_ref() != Some(&next);
            if changed {
                *base_url.lock().expect("v2 base") = Some(next.0.clone());
                *password.lock().expect("v2 password") = Some(next.1.clone());
                seen_registration = Some(next);
            }
        }
        let credentials = {
            let base = base_url.lock().expect("v2 base").clone();
            let password = password.lock().expect("v2 password").clone();
            base.zip(password)
        };
        // A detach without a stop has no endpoint to stream from; wait rather
        // than spinning until start sets new credentials or stop breaks us.
        let Some((base, password_value)) = credentials else {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            invalidate_v2_session_status(&session_status);
            *health.lock().expect("v2 health") =
                HarnessHealth::unavailable("opencode v2 is not attached");
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        // A status is only evidence while the stream that observed it is
        // attached; reconnect must go through unknown until the new stream
        // re-seeds it.
        invalidate_v2_session_status(&session_status);
        let request = http
            .get(format!("{}/api/event", base.trim_end_matches('/')))
            .basic_auth("opencode", Some(password_value.clone()))
            .header("accept", "text/event-stream")
            .send();
        let reader = V2Reader {
            http: http.clone(),
            base,
            password: password_value,
        };
        match tokio::time::timeout(STREAM_HEADER_TIMEOUT, request).await {
            Ok(Ok(response)) if response.status().is_success() => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                *health.lock().expect("v2 health") = HarnessHealth::ready();
                attempts = 0;
                if tx.try_send(HarnessEvent::Connected).is_err() {
                    break;
                }
                for session in state.take_interrupted() {
                    if catch_up(&reader, &tx, &pending, &mut state, &session, true)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                let mut stream = response.bytes_stream();
                // Bytes, not a String: a socket read can split a multi-byte
                // character (or a `\r\n` pair) down the middle, and decoding
                // each chunk on its own turned half a character into a
                // permanent `\u{FFFD}`. The delimiter is found on bytes and
                // only a whole frame is decoded, the shape `oc::stream_events`
                // already uses.
                let mut buffer: Vec<u8> = Vec::new();
                while let Some(chunk) = stream.next().await {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(bytes) = chunk else {
                        break;
                    };
                    buffer.extend_from_slice(&bytes);
                    while let Some((frame, consumed)) = next_sse_frame(&buffer) {
                        buffer.drain(..consumed);
                        let Some(value) = sse_data(&frame) else {
                            continue;
                        };
                        // An interruption is two facts: the turn did not
                        // finish, and the session is idle. The idle alone
                        // reads as a completed turn with half an answer.
                        if let Some(event) = interruption_error(&value)
                            && tx.try_send(event).is_err()
                        {
                            return;
                        }
                        if let Some(event) = translate_v2_event(&value, &mut state) {
                            note_v2_session_status(&session_status, &event);
                            state.note_live(&event);
                            pending.observe(&event);
                            if tx.try_send(event).is_err() {
                                return;
                            }
                        }
                        if let Some(session) = state.reread.take()
                            && catch_up(&reader, &tx, &pending, &mut state, &session, false)
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                }
                state.stream_dropped();
                if !stop.load(Ordering::SeqCst) {
                    *health.lock().expect("v2 health") =
                        HarnessHealth::unavailable("opencode v2 event stream ended");
                }
            }
            Ok(Ok(response)) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                if let Ok(next) = read_registration()
                    && seen_registration.as_ref() != Some(&next)
                {
                    *base_url.lock().expect("v2 base") = Some(next.0.clone());
                    *password.lock().expect("v2 password") = Some(next.1.clone());
                    seen_registration = Some(next);
                }
                if !stop.load(Ordering::SeqCst) {
                    *health.lock().expect("v2 health") = HarnessHealth::unavailable(
                        "opencode v2 rejected the registration password",
                    );
                }
            }
            _ => {
                if !stop.load(Ordering::SeqCst) {
                    *health.lock().expect("v2 health") =
                        HarnessHealth::unavailable("opencode v2 service is unreachable");
                }
            }
        }
        invalidate_v2_session_status(&session_status);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // A lost stream is not a dead service: its turns go on, and reading
        // the sessions after the reattach says how. Only a service that stays
        // out of reach for the whole ladder is reported gone, once.
        attempts = attempts.saturating_add(1);
        if attempts < RECONNECT_MAX_ATTEMPTS {
            let _ = tx.try_send(HarnessEvent::Reconnecting { attempt: attempts });
        } else if attempts == RECONNECT_MAX_ATTEMPTS {
            tracing::warn!("opencode v2 event stream is down; still retrying");
            let _ = tx.try_send(HarnessEvent::Disconnected {
                reason: Some("the event stream could not be reattached".into()),
            });
        }
        tokio::time::sleep(if attempts == 1 {
            STREAM_FIRST_RETRY
        } else {
            STREAM_RETRY
        })
        .await;
    }
}

/// Read-only requests against the attached endpoint. Unlike the adapter's own
/// requests they never rediscover or start a service.
struct V2Reader {
    http: reqwest::Client,
    base: String,
    password: String,
}

enum V2ReadError {
    NotFound,
    Failed(String),
}

/// How the service recorded the end of a session's last turn.
struct V2TurnEnd {
    /// `None` when the turn succeeded.
    error: Option<String>,
}

/// What the service itself says about one session right now.
struct V2SessionRead {
    active: bool,
    /// The newest messages, oldest first.
    history: Vec<HistoryMessage>,
    /// Set when nothing follows the last turn's end in the transcript.
    ended: Option<V2TurnEnd>,
    permissions: Vec<PermissionRequest>,
    questions: Vec<FormRequest>,
}

impl V2Reader {
    async fn get(&self, path: &str) -> Result<Value, V2ReadError> {
        let failed = |err: reqwest::Error| V2ReadError::Failed(err.to_string());
        let response = self
            .http
            .get(format!("{}{path}", self.base.trim_end_matches('/')))
            .basic_auth("opencode", Some(self.password.clone()))
            .send()
            .await
            .map_err(failed)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(V2ReadError::NotFound);
        }
        response
            .error_for_status()
            .map_err(failed)?
            .json()
            .await
            .map_err(failed)
    }

    async fn session(&self, session: &SessionId) -> Result<V2SessionRead, V2ReadError> {
        tokio::time::timeout(READ_TIMEOUT, self.read_session(session))
            .await
            .unwrap_or_else(|_| Err(V2ReadError::Failed("the service did not answer".into())))
    }

    async fn read_session(&self, session: &SessionId) -> Result<V2SessionRead, V2ReadError> {
        let path = format!("/api/session/{}", session.as_str());
        self.get(&path).await?;
        // Activity first: a transcript read after the turn stopped holds all
        // of it, one read before might not.
        let active = self.get("/api/session/active").await?;
        let active = active
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| V2ReadError::Failed("the active sessions have no data".into()))?
            .contains_key(session.as_str());
        let messages = format!("{path}/message?limit=100&order=desc");
        let permissions = format!("{path}/permission");
        let forms = format!("{path}/form");
        let (messages, permissions, forms) = futures_util::try_join!(
            self.get(&messages),
            self.get(&permissions),
            self.get(&forms)
        )?;
        let rows = messages
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| V2ReadError::Failed("the messages have no data".into()))?;
        let ended = rows
            .iter()
            .find(|row| {
                matches!(
                    row.get("type").and_then(Value::as_str),
                    Some("user" | "assistant" | "idle")
                )
            })
            .filter(|row| row.get("type").and_then(Value::as_str) == Some("idle"))
            .map(|row| {
                let outcome = row.get("outcome").and_then(Value::as_str);
                V2TurnEnd {
                    error: (!matches!(outcome, None | Some("succeeded"))).then(|| {
                        row.pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("turn {}", outcome.unwrap_or("failed")))
                    }),
                }
            });
        Ok(V2SessionRead {
            active,
            history: rows
                .iter()
                .rev()
                .filter_map(|row| history_message(session, row))
                .collect(),
            ended,
            permissions: list_values(&permissions)
                .filter_map(permission_from_value)
                .collect(),
            questions: list_values(&forms).filter_map(form_from_value).collect(),
        })
    }
}

/// The events an ended turn's own stream would have closed with.
fn turn_end_events(session: &SessionId, end: &V2TurnEnd) -> Vec<HarnessEvent> {
    let mut events = Vec::new();
    if let Some(message) = &end.error {
        events.push(HarnessEvent::Error {
            session: Some(session.clone()),
            message: message.clone(),
            retryable: false,
        });
    }
    events.push(HarnessEvent::SessionStatus {
        session: session.clone(),
        state: SessionState::Idle,
    });
    events
}

/// The ask events that bring `pending` in line with what the service lists.
fn ask_events(
    pending: &PendingApprovals,
    session: &SessionId,
    read: &V2SessionRead,
) -> Vec<HarnessEvent> {
    let mut events = Vec::new();
    let known = pending.permissions_for(session);
    for request in &read.permissions {
        if !known.iter().any(|known| known.id == request.id) {
            events.push(HarnessEvent::PermissionAsked {
                request: request.clone(),
            });
        }
    }
    for gone in known {
        if !read.permissions.iter().any(|request| request.id == gone.id) {
            events.push(HarnessEvent::PermissionReplied {
                session: Some(session.clone()),
                request: gone.id,
                decision: PermissionDecision::Once,
            });
        }
    }
    let known = pending.forms_for(session);
    for request in &read.questions {
        if !known.iter().any(|known| known.id == request.id) {
            events.push(HarnessEvent::QuestionAsked {
                request: request.clone(),
            });
        }
    }
    for gone in known {
        if !read.questions.iter().any(|request| request.id == gone.id) {
            events.push(HarnessEvent::QuestionResolved {
                session: Some(session.clone()),
                request: gone.id,
                summary: None,
            });
        }
    }
    for event in &events {
        pending.observe(event);
    }
    events
}

/// Replays what a dropped stream lost for one session, from the service's own
/// record: the current turn's parts, its asks and, after a reattach
/// (`whole_turn`), how it ended. `Err` means the adapter is gone.
async fn catch_up(
    reader: &V2Reader,
    tx: &Sender<HarnessEvent>,
    pending: &PendingApprovals,
    state: &mut V2StreamState,
    session: &SessionId,
    whole_turn: bool,
) -> Result<(), ()> {
    let read = match reader.session(session).await {
        Ok(read) => read,
        Err(error) => {
            if let V2ReadError::Failed(error) = error {
                tracing::warn!("could not read {session} after the event stream dropped: {error}");
                // still unread: the next reattach tries again
                state.live.insert(session.clone());
            }
            return Ok(());
        }
    };
    let turn = read
        .history
        .iter()
        .rposition(|message| message.message.role == MessageRole::User)
        .map_or(0, |index| index + 1);
    let mut events = Vec::new();
    for message in &read.history[turn..] {
        for part in &message.parts {
            if state.adopt_stored(session, &message.message.id, part) {
                events.push(HarnessEvent::PartSnapshot {
                    part: PartSnapshot {
                        id: part.id.clone(),
                        session: session.clone(),
                        message_id: message.message.id.clone(),
                        payload: part.payload.clone(),
                    },
                });
            }
        }
    }
    if whole_turn {
        events.extend(ask_events(pending, session, &read));
        match &read.ended {
            Some(end) if !read.active => events.extend(turn_end_events(session, end)),
            _ => {
                state.live.insert(session.clone());
            }
        }
    }
    for event in events {
        tx.try_send(event).map_err(|_| ())?;
    }
    Ok(())
}

fn note_v2_session_status(
    statuses: &Mutex<HashMap<SessionId, SessionState>>,
    event: &HarnessEvent,
) {
    if let HarnessEvent::SessionStatus { session, state } = event {
        statuses
            .lock()
            .expect("v2 session status")
            .insert(session.clone(), *state);
    }
}

fn invalidate_v2_session_status(statuses: &Mutex<HashMap<SessionId, SessionState>>) {
    statuses.lock().expect("v2 session status").clear();
}

/// The first complete SSE frame in `buffer`, as `(frame text, bytes consumed)`.
///
/// A frame ends at a blank line, which SSE spells `\n\n` — and, because the
/// service on the wire may use CRLF, also `\r\n\r\n`. Both are matched in one
/// scan so a `\r` at the end of one read and its `\n` at the start of the next
/// still separate the frames instead of gluing two events together. The bytes
/// are decoded only here, once the whole frame has arrived.
fn next_sse_frame(buffer: &[u8]) -> Option<(String, usize)> {
    for index in 0..buffer.len() {
        let rest = &buffer[index..];
        let consumed = if rest.starts_with(b"\n\n") {
            2
        } else if rest.starts_with(b"\r\n\r\n") {
            4
        } else {
            continue;
        };
        // `sse_data` splits on `lines()`, which already drops a line's
        // trailing `\r`, so a CRLF frame needs no rewrite here.
        let frame = String::from_utf8_lossy(&buffer[..index]).into_owned();
        return Some((frame, index + consumed));
    }
    None
}

fn sse_data(frame: &str) -> Option<Value> {
    let data = frame
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        None
    } else {
        serde_json::from_str(&data).ok()
    }
}

/// The error half of an interrupted turn. A turn the service replaced with a
/// newer prompt goes on under that prompt and is no failure.
fn interruption_error(value: &Value) -> Option<HarnessEvent> {
    let kind = value.get("type").and_then(Value::as_str)?;
    if !matches!(
        kind,
        "session.execution.interrupted" | "session.execution.cancelled"
    ) {
        return None;
    }
    let data = value.get("data").unwrap_or(value);
    let reason = data.get("reason").and_then(Value::as_str);
    if reason == Some("superseded") {
        return None;
    }
    Some(HarnessEvent::Error {
        session: Some(event_session(data)?),
        message: match reason {
            Some(reason) => format!("turn interrupted ({reason})"),
            None => "turn interrupted".into(),
        },
        retryable: false,
    })
}

fn translate_v2_event(value: &Value, state: &mut V2StreamState) -> Option<HarnessEvent> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| value.get("event").and_then(Value::as_str))?;
    let data = value.get("data").unwrap_or(value);
    match kind {
        "server.connected" => Some(HarnessEvent::Connected),
        "session.status" => {
            let session = event_session(data)?;
            let status = data
                .get("status")
                .and_then(|status| status.get("type"))
                .and_then(Value::as_str)?;
            let state = match status {
                "idle" => SessionState::Idle,
                "busy" => SessionState::Busy,
                // A status this adapter does not know is not news: mapping it
                // to `Retry` pinned the chat "Running" with no idle event to
                // clear it, so any new or misspelled server word froze the
                // tile. Unknown frames are dropped, the way `oc.rs`'s
                // `translate_event` drops unknown event types.
                _ => return None,
            };
            Some(HarnessEvent::SessionStatus { session, state })
        }
        "session.idle" => Some(HarnessEvent::SessionStatus {
            session: event_session(data)?,
            state: SessionState::Idle,
        }),
        // the live v2 service ends a turn with execution.* rather than
        // session.idle; without this the tile stayed "Running" after the
        // answer had landed
        "session.execution.succeeded"
        | "session.execution.interrupted"
        | "session.execution.cancelled" => Some(HarnessEvent::SessionStatus {
            session: event_session(data)?,
            state: SessionState::Idle,
        }),
        "session.execution.started" => Some(HarnessEvent::SessionStatus {
            session: event_session(data)?,
            state: SessionState::Busy,
        }),
        "session.text.started" => text_part(state, data, false, V2TextChange::Started),
        "session.text.delta" => text_part(state, data, false, V2TextChange::Delta),
        "session.text.ended" => text_part(state, data, false, V2TextChange::Ended),
        "session.reasoning.started" => text_part(state, data, true, V2TextChange::Started),
        "session.reasoning.delta" => text_part(state, data, true, V2TextChange::Delta),
        "session.reasoning.ended" => text_part(state, data, true, V2TextChange::Ended),
        "session.step.started" => {
            let event = step_part(data, true);
            if let Some(HarnessEvent::PartSnapshot { part }) = &event {
                state
                    .whole
                    .insert((part.session.clone(), part.message_id.clone()));
            }
            event
        }
        "session.step.ended" => step_part(data, false),
        "session.step.failed" | "session.execution.failed" | "session.compaction.failed" => {
            Some(HarnessEvent::Error {
                session: event_session(data),
                message: error_message(data),
                retryable: data
                    .get("error")
                    .and_then(|error| error.get("retryAfterMs"))
                    .is_some()
                    || kind == "session.retry.scheduled",
            })
        }
        "session.retry.scheduled" => Some(HarnessEvent::SessionStatus {
            session: event_session(data)?,
            state: SessionState::Retry,
        }),
        // `input.started` is the only live event that names the tool; `called`
        // carries its input and no name
        "session.tool.input.started"
        | "session.tool.called"
        | "session.tool.progress"
        | "session.tool.success"
        | "session.tool.failed" => tool_part(state, data, kind),
        "session.created" => {
            let raw = data.get("info").unwrap_or(data);
            // the live service names the field `sessionID` at the top of the
            // event data, while older shapes (and the nested `info` form)
            // use `id`: accept both instead of dropping every created event
            let session_id = raw
                .get("sessionID")
                .or_else(|| raw.get("id"))
                .and_then(Value::as_str)?;
            let mut shaped = raw.clone();
            shaped["id"] = json!(session_id);
            let summary = session_summary(&shaped)?;
            Some(HarnessEvent::SessionCreated {
                session: summary.id,
                title: raw.get("title").and_then(Value::as_str).map(str::to_string),
                parent: summary.parent,
                agent: raw.get("agent").and_then(Value::as_str).map(str::to_string),
            })
        }
        "session.deleted" => Some(HarnessEvent::SessionDeleted {
            session: event_session(data)?,
        }),
        "session.renamed" => Some(HarnessEvent::SessionChanged {
            session: event_session(data)?,
            title: data
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            parent: None,
            agent: None,
        }),
        "session.agent.selected" => Some(HarnessEvent::SessionChanged {
            session: event_session(data)?,
            title: None,
            parent: None,
            agent: data
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string),
        }),
        "permission.asked" => {
            permission_from_value(data).map(|request| HarnessEvent::PermissionAsked { request })
        }
        "permission.replied" => {
            let request = data
                .get("requestID")
                .or_else(|| data.get("id"))
                .and_then(Value::as_str)?;
            Some(HarnessEvent::PermissionReplied {
                session: event_session(data),
                request: request.to_string(),
                decision: permission_decision(data)?,
            })
        }
        "form.created" => {
            let form = data.get("form").unwrap_or(data);
            form_from_value(form).map(|request| HarnessEvent::QuestionAsked { request })
        }
        "form.replied" | "form.cancelled" => {
            let request = data
                .get("id")
                .or_else(|| data.get("formID"))
                .and_then(Value::as_str)?;
            let summary = if kind == "form.replied" {
                data.get("answer")
                    .and_then(|answer| serde_json::to_string(answer).ok())
            } else {
                None
            };
            Some(HarnessEvent::QuestionResolved {
                session: event_session(data),
                request: request.to_string(),
                summary,
            })
        }
        "session.shell.ended" => {
            let session = event_session(data)?;
            let status = data
                .pointer("/shell/status")
                .and_then(Value::as_str)
                .unwrap_or("exited");
            let output = data
                .pointer("/output/output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let result = if status == "exited" {
                Ok(output)
            } else {
                Err(format!("shell {status}"))
            };
            Some(HarnessEvent::CommandOutput { session, result })
        }
        "session.skill.activated" => {
            let session = event_session(data)?;
            let name = data
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| data.get("id").and_then(Value::as_str))
                .unwrap_or("skill");
            Some(HarnessEvent::CommandOutput {
                session,
                result: Ok(format!("Skill activated: {name}")),
            })
        }
        _ => None,
    }
}

fn event_session(data: &Value) -> Option<SessionId> {
    data.get("sessionID")
        .and_then(Value::as_str)
        .map(SessionId::new)
}

/// What one text event does to its block.
enum V2TextChange {
    Started,
    Delta,
    /// Carries the block's whole text.
    Ended,
}

fn text_part(
    state: &mut V2StreamState,
    data: &Value,
    reasoning: bool,
    change: V2TextChange,
) -> Option<HarnessEvent> {
    let session = event_session(data)?;
    let assistant = data.get("assistantMessageID")?.as_str()?.to_string();
    let ordinal = data.get("ordinal").and_then(Value::as_u64).unwrap_or(0);
    let entry = state.text_entry(&(session.clone(), assistant.clone(), reasoning));
    if entry.gapped {
        if matches!(change, V2TextChange::Ended) {
            state.reread = Some(session);
        }
        return None;
    }
    let block = entry.blocks.entry(ordinal).or_default();
    match change {
        V2TextChange::Started => return None,
        V2TextChange::Delta => block.push_str(data.get("delta")?.as_str()?),
        V2TextChange::Ended => {
            let whole = data.get("text")?.as_str()?;
            if block == whole {
                return None;
            }
            *block = whole.to_string();
        }
    }
    let text = entry.joined();
    Some(HarnessEvent::PartSnapshot {
        part: PartSnapshot {
            id: format!(
                "{assistant}:{}",
                if reasoning { "reasoning" } else { "text" }
            ),
            session,
            message_id: assistant,
            payload: if reasoning {
                PartPayload::Reasoning(text)
            } else {
                PartPayload::Text(text)
            },
        },
    })
}

fn step_part(data: &Value, started: bool) -> Option<HarnessEvent> {
    let session = event_session(data)?;
    let assistant = data.get("assistantMessageID")?.as_str()?.to_string();
    Some(HarnessEvent::PartSnapshot {
        part: PartSnapshot {
            id: format!(
                "{assistant}:{}",
                if started { "step-start" } else { "step-finish" }
            ),
            session,
            message_id: assistant,
            payload: if started {
                PartPayload::StepStart
            } else {
                PartPayload::StepFinish
            },
        },
    })
}

fn tool_part(state: &mut V2StreamState, data: &Value, kind: &str) -> Option<HarnessEvent> {
    let session = event_session(data)?;
    let assistant = data.get("assistantMessageID")?.as_str()?.to_string();
    let tool_id = data.get("id")?.as_str()?.to_string();
    let key = (session.clone(), assistant.clone(), tool_id.clone());
    let mut tool = state.tools.get(&key).cloned().unwrap_or(ToolSnapshot {
        name: data
            .get("name")
            .or_else(|| data.get("tool"))
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string(),
        state: ToolState::Pending,
        input: None,
        title: None,
        metadata: None,
    });
    if let Some(name) = data
        .get("name")
        .or_else(|| data.get("tool"))
        .and_then(Value::as_str)
    {
        tool.name = name.to_string();
    }
    if let Some(input) = data.get("input") {
        tool.input = Some(input.clone());
    }
    if let Some(metadata) = data.get("metadata") {
        tool.metadata = Some(metadata.clone());
    }
    tool.state = match kind {
        "session.tool.success" => ToolState::Completed {
            output: tool_output(data.get("content")),
        },
        "session.tool.failed" => ToolState::Failed {
            message: error_message(data),
        },
        "session.tool.input.started" => ToolState::Pending,
        _ => ToolState::Running,
    };
    state.tools.insert(key, tool.clone());
    Some(HarnessEvent::PartSnapshot {
        part: PartSnapshot {
            id: format!("{assistant}:tool:{tool_id}"),
            session,
            message_id: assistant,
            payload: PartPayload::Tool(tool),
        },
    })
}

fn error_message(data: &Value) -> String {
    data.get("error")
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .or_else(|| data.get("message").and_then(Value::as_str))
        .unwrap_or("opencode v2 reported an error")
        .to_string()
}

fn tool_output(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| item.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Percent-encodes one opaque query value. v2's pagination cursor is base64url
/// with possible padding; everything outside the unreserved set is escaped, so
/// a `+`, `/` or `=` can never be read as a different cursor by the service.
fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// One entry of a session's v2 message log as the store's history shape.
///
/// v2 writes the same rows it streams: `user`, `assistant` (reasoning, text
/// and tool parts in one content array) and event-only rows (`idle`,
/// `system`, …) that are not transcript. An assistant's parts keep the ids the
/// live translator gives them, so a row restored here and an update that
/// arrives after opening still agree.
fn history_message(session: &SessionId, item: &Value) -> Option<HistoryMessage> {
    let id = item.get("id").and_then(Value::as_str)?.to_string();
    let created_ms = item
        .pointer("/time/created")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    match item.get("type").and_then(Value::as_str)? {
        "user" => {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(HistoryPart {
                    id: format!("{id}:text"),
                    payload: PartPayload::Text(text.to_string()),
                });
            }
            if let Some(files) = item.get("files").and_then(Value::as_array) {
                for (index, file) in files.iter().enumerate() {
                    let filename = file
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("attachment")
                        .to_string();
                    // The stored attachment carries its bytes inline; a file
                    // reference the service did not inline can still be shown
                    // by name when it has a URI.
                    let url = match file
                        .get("data")
                        .and_then(Value::as_str)
                        .filter(|data| !data.is_empty())
                    {
                        Some(data) => {
                            let mime = file
                                .get("mime")
                                .and_then(Value::as_str)
                                .unwrap_or("application/octet-stream");
                            format!("data:{mime};base64,{data}")
                        }
                        None => match file.pointer("/source/uri").and_then(Value::as_str) {
                            Some(uri) if !uri.is_empty() => uri.to_string(),
                            _ => continue,
                        },
                    };
                    parts.push(HistoryPart {
                        id: format!("{id}:file:{index}"),
                        payload: PartPayload::File(FileSnapshot { url, filename }),
                    });
                }
            }
            if parts.is_empty() {
                return None;
            }
            Some(HistoryMessage {
                message: MessageSnapshot {
                    id: id.clone(),
                    session: session.clone(),
                    role: MessageRole::User,
                    created_ms,
                    completed_ms: None,
                    provider: None,
                    model: None,
                    variant: None,
                    error: None,
                    tokens: None,
                    cost_micros: None,
                },
                parts,
            })
        }
        "assistant" => {
            let model = item.get("model");
            let provider = model
                .and_then(|model| model.get("providerID"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let model_id = model
                .and_then(|model| model.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            // The v2 model reference carries the effort tier (`variant`) with
            // the provider and id, so a reopened chat restores its own.
            let variant = model
                .and_then(|model| model.get("variant"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut reasoning = String::new();
            let mut text = String::new();
            let mut tools: Vec<(String, ToolSnapshot)> = Vec::new();
            for part in item
                .get("content")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
                    "reasoning" => {
                        reasoning.push_str(part.get("text").and_then(Value::as_str).unwrap_or(""))
                    }
                    "text" => text.push_str(part.get("text").and_then(Value::as_str).unwrap_or("")),
                    "tool" => {
                        if let Some(tool) = history_tool(part) {
                            tools.push(tool);
                        }
                    }
                    _ => {}
                }
            }
            let mut parts = Vec::new();
            if !reasoning.is_empty() {
                parts.push(HistoryPart {
                    id: format!("{id}:reasoning"),
                    payload: PartPayload::Reasoning(reasoning),
                });
            }
            if !text.is_empty() {
                parts.push(HistoryPart {
                    id: format!("{id}:text"),
                    payload: PartPayload::Text(text),
                });
            }
            for (tool_id, tool) in tools {
                parts.push(HistoryPart {
                    id: format!("{id}:tool:{tool_id}"),
                    payload: PartPayload::Tool(tool),
                });
            }
            if parts.is_empty() {
                return None;
            }
            Some(HistoryMessage {
                message: MessageSnapshot {
                    id,
                    session: session.clone(),
                    role: MessageRole::Assistant,
                    created_ms,
                    completed_ms: item.pointer("/time/completed").and_then(Value::as_i64),
                    provider,
                    model: model_id,
                    variant,
                    error: item
                        .get("error")
                        .and_then(|error| {
                            error
                                .get("message")
                                .and_then(Value::as_str)
                                .or_else(|| error.as_str())
                        })
                        .map(str::to_string),
                    tokens: history_tokens(item.get("tokens")),
                    cost_micros: item
                        .get("cost")
                        .and_then(Value::as_f64)
                        .map(|cost| (cost * 1_000_000.0).round() as i64),
                },
                parts,
            })
        }
        // `idle`, `system`, `compaction` and the switcher rows are log
        // bookkeeping, not rows a transcript draws.
        _ => None,
    }
}

fn history_tokens(value: Option<&Value>) -> Option<TokenUsage> {
    let value = value?;
    let number = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_i64)
            .or_else(|| value.get(key).and_then(Value::as_u64).map(|n| n as i64))
            .unwrap_or(0)
    };
    Some(TokenUsage {
        input: number("input"),
        output: number("output"),
        reasoning: number("reasoning"),
        cache_read: value
            .pointer("/cache/read")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        cache_write: value
            .pointer("/cache/write")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

fn history_tool(value: &Value) -> Option<(String, ToolSnapshot)> {
    let tool_id = value.get("id").and_then(Value::as_str)?.to_string();
    let state = value.get("state");
    let name = value
        .get("name")
        .or_else(|| value.get("tool"))
        .or_else(|| state.and_then(|state| state.get("name")))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let status = state
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let output = || {
        tool_output(
            state
                .and_then(|state| state.get("content"))
                .or_else(|| state.and_then(|state| state.get("output"))),
        )
    };
    let tool_state = match status {
        "completed" | "success" => ToolState::Completed { output: output() },
        "failed" | "error" | "cancelled" => {
            let message = state
                .and_then(|state| state.get("error"))
                .map(|error| {
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| error.as_str().map(str::to_string))
                        .unwrap_or_else(|| error.to_string())
                })
                .filter(|message| !message.is_empty())
                .unwrap_or_else(output);
            ToolState::Failed {
                message: if message.is_empty() {
                    "opencode v2 reported an error".into()
                } else {
                    message
                },
            }
        }
        "running" | "executing" | "in_progress" => ToolState::Running,
        _ => ToolState::Pending,
    };
    Some((
        tool_id,
        ToolSnapshot {
            name,
            state: tool_state,
            input: state.and_then(|state| state.get("input")).cloned(),
            title: value
                .get("title")
                .or_else(|| state.and_then(|state| state.get("title")))
                .and_then(Value::as_str)
                .map(str::to_string),
            metadata: state.and_then(|state| state.get("metadata")).cloned(),
        },
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::lock_home;

    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct XdgGuard {
        old: Option<OsString>,
        dir: PathBuf,
    }

    impl XdgGuard {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "warp-agent-v2-{name}-{}-{nanos}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("opencode")).expect("v2 state");
            let old = std::env::var_os("XDG_STATE_HOME");
            unsafe {
                std::env::set_var("XDG_STATE_HOME", &dir);
            }
            Self { old, dir }
        }

        fn dir(&self) -> &std::path::Path {
            &self.dir
        }

        fn registration_path(&self) -> PathBuf {
            self.dir.join("opencode").join("service.json")
        }

        fn write_registration(&self, url: &str, password: &str) {
            std::fs::write(
                self.registration_path(),
                json!({ "url": url, "pid": 1, "password": password }).to_string(),
            )
            .expect("registration");
        }
    }

    impl Drop for XdgGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.old {
                    Some(value) => std::env::set_var("XDG_STATE_HOME", value),
                    None => std::env::remove_var("XDG_STATE_HOME"),
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fake_cli(dir: &std::path::Path, url: &str, start_required: bool) -> String {
        use std::os::unix::fs::PermissionsExt;

        let marker = dir.join("started");
        if !start_required {
            std::fs::write(&marker, b"started").expect("marker");
        }
        let url_file = dir.join("service-url");
        std::fs::write(&url_file, url).expect("service URL");
        let script = dir.join("fake-opencode");
        let body = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"service\" ] && [ \"$2\" = \"status\" ]; then\n\
               if [ -f \"{}\" ]; then cat \"{}\"; else echo stopped; fi\n\
             elif [ \"$1\" = \"service\" ] && [ \"$2\" = \"start\" ]; then\n\
               touch \"{}\"\n\
             else\n\
               echo stopped\n\
             fi\n",
            marker.display(),
            url_file.display(),
            marker.display()
        );
        std::fs::write(&script, body).expect("fake CLI");
        let mut permissions = std::fs::metadata(&script)
            .expect("CLI metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("CLI permissions");
        script.to_string_lossy().into_owned()
    }

    struct Rotation {
        registration: PathBuf,
        url: String,
        password: String,
    }

    struct FakeV2 {
        url: String,
        stop: Arc<AtomicBool>,
        rotation: Arc<Mutex<Option<Rotation>>>,
        requests: Arc<Mutex<Vec<String>>>,
        active: Arc<Mutex<std::collections::HashSet<String>>>,
        /// `GET` bodies by path, ahead of the fixed routes.
        bodies: Arc<Mutex<HashMap<String, Value>>>,
        /// Streams that end at once, one per connection, before the held one.
        cut_streams: Arc<Mutex<std::collections::VecDeque<Vec<Value>>>>,
    }

    impl FakeV2 {
        fn set_body(&self, path: &str, body: Value) {
            self.bodies
                .lock()
                .expect("bodies")
                .insert(path.to_string(), body);
        }

        fn start(password: &str) -> Self {
            // Keep the fake stream open long enough that the adapter's pump
            // does not race the test by reporting the stream ended (and thus
            // flipping health to unavailable) right after start.
            Self::start_with_sse(password, default_sse_frames(), Duration::from_secs(60))
        }

        fn start_with_sse(password: &str, frames: Vec<Value>, hold: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("fake v2 listener");
            listener.set_nonblocking(true).expect("nonblocking");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let stop = Arc::new(AtomicBool::new(false));
            let password = Arc::new(Mutex::new(password.to_string()));
            let rotation = Arc::new(Mutex::new(None));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let sse_frames = Arc::new(Mutex::new(frames));
            let active = Arc::new(Mutex::new(std::collections::HashSet::new()));
            let thread_password = password.clone();
            let thread_rotation = rotation.clone();
            let thread_requests = requests.clone();
            let thread_sse = sse_frames.clone();
            let thread_stop = stop.clone();
            let thread_active = active.clone();
            let bodies = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
            let thread_bodies = bodies.clone();
            let cut_streams = Arc::new(Mutex::new(std::collections::VecDeque::new()));
            let thread_cuts = cut_streams.clone();
            std::thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            handle(
                                stream,
                                &thread_password,
                                &thread_rotation,
                                &thread_requests,
                                &thread_sse,
                                &thread_active,
                                &thread_bodies,
                                &thread_cuts,
                                hold,
                            );
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url,
                stop,
                rotation,
                requests,
                active,
                bodies,
                cut_streams,
            }
        }

        fn set_active(&self, sessions: &[&str]) {
            *self.active.lock().expect("active") =
                sessions.iter().map(|session| session.to_string()).collect();
        }

        fn rotate_on_unauthorized(&self, registration: PathBuf, password: &str) {
            *self.rotation.lock().expect("rotation") = Some(Rotation {
                registration,
                url: self.url.clone(),
                password: password.to_string(),
            });
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().expect("requests").clone()
        }

        fn clear_requests(&self) {
            self.requests.lock().expect("requests").clear();
        }
    }

    impl Drop for FakeV2 {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn handle(
        mut stream: TcpStream,
        password: &Arc<Mutex<String>>,
        rotation: &Arc<Mutex<Option<Rotation>>>,
        requests: &Arc<Mutex<Vec<String>>>,
        sse_frames: &Arc<Mutex<Vec<Value>>>,
        active: &Arc<Mutex<std::collections::HashSet<String>>>,
        bodies: &Arc<Mutex<HashMap<String, Value>>>,
        cut_streams: &Arc<Mutex<std::collections::VecDeque<Vec<Value>>>>,
        sse_hold: Duration,
    ) {
        let Some((method, path, authorization, body)) = read_request(&mut stream) else {
            return;
        };
        requests
            .lock()
            .expect("requests")
            .push(format!("{method} {path} {body}"));
        let expected = format!(
            "Basic {}",
            crate::base64_encode(
                format!("opencode:{}", password.lock().expect("password")).as_bytes()
            )
        );
        if authorization != expected {
            if let Some(rotation) = rotation.lock().expect("rotation").take() {
                let _ = std::fs::write(
                    &rotation.registration,
                    json!({
                        "url": rotation.url,
                        "pid": 1,
                        "password": rotation.password,
                    })
                    .to_string(),
                );
                *password.lock().expect("password") = rotation.password;
            }
            respond(
                &mut stream,
                "401 Unauthorized",
                r#"{"error":"unauthorized"}"#,
            );
            return;
        }
        let path = path.split('?').next().unwrap_or("/");
        if method == "GET"
            && let Some(body) = bodies.lock().expect("bodies").get(path)
        {
            respond(&mut stream, "200 OK", &body.to_string());
            return;
        }
        if path == "/api/event"
            && let Some(frames) = cut_streams.lock().expect("cut streams").pop_front()
        {
            std::thread::spawn(move || respond_sse(&mut stream, &frames, Duration::ZERO));
            return;
        }
        if path == "/api/event" {
            let frames = sse_frames.lock().expect("sse frames").clone();
            std::thread::spawn(move || respond_sse(&mut stream, &frames, sse_hold));
            return;
        }
        let active_body = {
            let sessions = active.lock().expect("active");
            let mut data = serde_json::Map::new();
            for session in sessions.iter() {
                data.insert(session.clone(), json!({"type": "running"}));
            }
            json!({ "data": data }).to_string()
        };
        let route_path = path.split('?').next().unwrap_or(path);
        let (status, body) = match (method.as_str(), route_path) {
            ("GET", "/api/info") => (
                "200 OK",
                r#"{"version":"2.3.0","pid":1,"hostname":"127.0.0.1","urls":[]}"#,
            ),
            ("GET", "/api/model") => (
                "200 OK",
                r#"{"data":[{"id":"m1","providerID":"p1","variants":[{"id":"low"},{"id":"high"}],"limit":{"context":1000},"enabled":true},{"id":"off","providerID":"p1","enabled":false}]}"#,
            ),
            ("GET", "/api/provider") => {
                ("200 OK", r#"{"data":[{"id":"p1","name":"Provider One"}]}"#)
            }
            ("GET", "/api/agent") => (
                "200 OK",
                r#"{"data":[{"id":"build","name":"build","mode":"primary","hidden":false},{"id":"plan","name":"plan","mode":"primary","hidden":false}]}"#,
            ),
            ("GET", "/api/command") => (
                "200 OK",
                r#"{"data":[{"name":"review","description":"Review the change"}]}"#,
            ),
            ("GET", "/api/skill") => (
                "200 OK",
                r#"{"data":[{"id":"sk1","name":"skill-one","description":"A skill"}]}"#,
            ),
            ("GET", "/api/session") => (
                "200 OK",
                r#"{"data":[{"id":"s1","title":"Session One","time":{"created":1,"updated":2},"location":{"directory":"/tmp/work"}},{"id":"s2","title":"Child","parentID":"s1","time":{"updated":3},"location":{"directory":"/tmp/work"}}]}"#,
            ),
            ("GET", "/api/session/active") => ("200 OK", active_body.as_str()),
            ("POST", "/api/session") => (
                "200 OK",
                r#"{"data":{"id":"s3","title":"Created","time":{"updated":4},"location":{"directory":"/tmp/work"}}}"#,
            ),
            ("GET", "/api/session/s1") => (
                "200 OK",
                r#"{"data":{"id":"s1","title":"Session One","agent":"build","model":{"id":"m1","providerID":"p1","variant":"low"},"time":{"updated":2},"location":{"directory":"/tmp/work"}}}"#,
            ),
            ("GET", "/api/session/s1/message") => (
                "200 OK",
                r#"{"data":[
                    {"id":"m1","time":{"created":10},"type":"user","text":"hello","files":[{"name":"note.txt","mime":"text/plain","source":{"type":"inline"},"data":"aGVsbG8="}]},
                    {"id":"m2","time":{"created":11,"completed":12},"type":"assistant","model":{"id":"m1","providerID":"p1","variant":"max"},"content":[
                        {"type":"reasoning","text":"think"},
                        {"type":"text","text":"hi"},
                        {"type":"tool","id":"t1","name":"bash","state":{"status":"completed","input":{"command":"ls"},"content":[{"type":"text","text":"ok"}],"metadata":{}}}
                    ]},
                    {"id":"m3","time":{"created":13},"type":"idle","outcome":"succeeded"}
                ],"cursor":{}}"#,
            ),
            ("PATCH", "/api/session/s1") | ("DELETE", "/api/session/s1") => ("200 OK", "{}"),
            ("POST", "/api/session/s1/fork") => (
                "200 OK",
                r#"{"data":{"id":"s4","title":"Fork","parentID":"s1","time":{"updated":5},"location":{"directory":"/tmp/work"}}}"#,
            ),
            ("POST", "/api/session/s1/prompt")
            | ("POST", "/api/session/s1/interrupt")
            | ("POST", "/api/session/s1/compact") => ("200 OK", r#"{"data":{}}"#),
            ("POST", "/api/session/s1/agent") | ("POST", "/api/session/s1/model") => {
                ("200 OK", r#"{"data":{}}"#)
            }
            ("GET", "/api/session/s1/permission") => (
                "200 OK",
                r#"{"data":[{"id":"p1","sessionID":"s1","action":"edit","resources":["src/main.rs"],"metadata":{"diff":"@@ -1 +1 @@"},"message":"Allow edit?"}]}"#,
            ),
            ("POST", "/api/session/s1/permission/p1/reply") if body.contains("\"decision\"") => {
                ("204 No Content", "")
            }
            ("GET", "/api/session/s1/form") => (
                "200 OK",
                r#"{"data":[{"id":"f1","sessionID":"s1","title":"Deploy where?","fields":[{"id":"target","title":"Target","type":"string","required":true},{"id":"envs","title":"Environments","type":"multiselect","options":["dev","prod"]}]}]}"#,
            ),
            ("GET", "/api/session/s-obs") => (
                "200 OK",
                r#"{"data":{"id":"s-obs","title":"Observed","time":{"updated":2},"location":{"directory":"/tmp/work"}}}"#,
            ),
            ("GET", "/api/session/s-obs/message") => (
                "200 OK",
                r#"{"data":[
                    {"id":"m-obs","time":{"created":10},"type":"user","text":"hello"}
                ],"cursor":{}}"#,
            ),
            ("GET", "/api/session/s-obs/permission") => (
                "200 OK",
                r#"{"data":[{"id":"p-obs","sessionID":"s-obs","action":"edit","resources":["src/lib.rs"],"message":"Allow edit?"}]}"#,
            ),
            ("GET", "/api/session/s-obs/form") => (
                "200 OK",
                r#"{"data":[{"id":"f-obs","sessionID":"s-obs","title":"Deploy where?","fields":[{"id":"target","title":"Target","type":"string","required":true}]}]}"#,
            ),
            ("GET", "/api/session/s-active") => (
                "200 OK",
                r#"{"data":{"id":"s-active","title":"Active","time":{"updated":2},"location":{"directory":"/tmp/work"}}}"#,
            ),
            ("GET", "/api/session/s-active/message") => (
                "200 OK",
                r#"{"data":[
                    {"id":"m-active","time":{"created":10},"type":"user","text":"original prompt"}
                ],"cursor":{}}"#,
            ),
            ("GET", "/api/session/s-active/permission") => ("200 OK", r#"{"data":[]}"#),
            ("GET", "/api/session/s-active/form") => ("200 OK", r#"{"data":[]}"#),
            ("POST", "/api/session/s1/form/f1/reply") => ("200 OK", "{}"),
            ("POST", "/api/session/s1/form/bad/reply") => {
                ("400 Bad Request", r#"{"error":"invalid answer"}"#)
            }
            ("POST", "/api/session/s1/command") => ("200 OK", r#"{"data":{}}"#),
            ("GET", "/api/session/s1/diff") => (
                "200 OK",
                r#"{"data":[{"path":"src/main.rs","patch":"@@ -1 +1 @@\n-old\n+new"}]}"#,
            ),
            ("GET", "/api/session/s1/inbox") => (
                "200 OK",
                r#"{"data":[{"id":"i1","sessionID":"s1","type":"user","delivery":"queue"},{"id":"i2","sessionID":"s1","type":"synthetic","delivery":"steer"}]}"#,
            ),
            ("PATCH", "/api/session/s1/inbox/i1") | ("DELETE", "/api/session/s1/inbox/i1") => {
                ("204 No Content", "")
            }
            ("POST", "/api/session/s1/revert/stage") => (
                "200 OK",
                r#"{"data":{"messageID":"m1","files":[{"path":"src/main.rs","patch":"@@ -1 +1 @@"}]}}"#,
            ),
            ("POST", "/api/session/s1/revert/commit")
            | ("DELETE", "/api/session/s1/revert")
            | ("POST", "/api/session/s1/shell")
            | ("POST", "/api/session/s1/background") => ("204 No Content", ""),
            ("POST", "/api/experimental/session/s1/skill") => ("204 No Content", ""),
            ("GET", "/api/mcp") => (
                "200 OK",
                r#"{"data":[{"name":"files","status":{"status":"connected"}},{"name":"web","status":{"status":"pending"}}]}"#,
            ),
            ("PUT", "/api/experimental/mcp/files")
            | ("POST", "/api/experimental/mcp/files/connect")
            | ("POST", "/api/experimental/mcp/files/disconnect")
            | ("DELETE", "/api/experimental/mcp/files") => ("204 No Content", ""),
            ("PUT", "/api/experimental/mcp/bad") => {
                ("500 Internal Server Error", r#"{"error":"boom"}"#)
            }
            _ => ("404 Not Found", r#"{"error":"not found"}"#),
        };
        respond(&mut stream, status, body);
    }

    fn read_request(stream: &mut TcpStream) -> Option<(String, String, String, String)> {
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok()?;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(position + 4);
                break;
            }
            if buffer.len() > 64 * 1024 {
                break;
            }
        }
        let header_end = header_end?;
        let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buffer.len() < header_end + content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = text.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut authorization = String::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("authorization")
            {
                authorization = value.trim().to_string();
            }
        }
        let body = if buffer.len() > header_end {
            String::from_utf8_lossy(&buffer[header_end..])
                .trim()
                .to_string()
        } else {
            String::new()
        };
        Some((method, path, authorization, body))
    }

    fn respond(stream: &mut TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    fn default_sse_frames() -> Vec<Value> {
        vec![
            json!({"type":"session.status","data":{"sessionID":"s1","status":{"type":"busy"}}}),
            json!({"type":"session.step.started","data":{"sessionID":"s1","assistantMessageID":"m1"}}),
            json!({"type":"session.text.delta","data":{"sessionID":"s1","assistantMessageID":"m1","ordinal":1,"delta":"Hello"}}),
            json!({"type":"session.text.delta","data":{"sessionID":"s1","assistantMessageID":"m1","ordinal":2,"delta":" world"}}),
            json!({"type":"session.reasoning.delta","data":{"sessionID":"s1","assistantMessageID":"m1","ordinal":1,"delta":"think"}}),
            json!({"type":"session.tool.input.started","data":{"sessionID":"s1","assistantMessageID":"m1","id":"t1","name":"bash"}}),
            json!({"type":"session.tool.called","data":{"sessionID":"s1","assistantMessageID":"m1","id":"t1","input":{"command":"ls"},"executed":true}}),
            json!({"type":"session.tool.success","data":{"sessionID":"s1","assistantMessageID":"m1","id":"t1","content":[{"type":"text","text":"ok"}],"metadata":{},"executed":true}}),
            json!({"type":"session.step.ended","data":{"sessionID":"s1","assistantMessageID":"m1"}}),
            json!({"type":"permission.asked","data":{"id":"p1","sessionID":"s1","action":"edit","resources":["src/main.rs"],"message":"Allow edit?"}}),
            json!({"type":"form.created","data":{"form":{"id":"f1","sessionID":"s1","title":"Deploy where?","fields":[{"id":"target","title":"Target","type":"string","required":true}]}}}),
            json!({"type":"permission.replied","data":{"sessionID":"s1","requestID":"p1","reply":"once"}}),
            json!({"type":"form.replied","data":{"sessionID":"s1","id":"f1","answer":{"target":"prod"}}}),
            json!({"type":"form.cancelled","data":{"sessionID":"s1","id":"f2"}}),
            json!({"type":"session.shell.ended","data":{"sessionID":"s1","shell":{"status":"exited"},"output":{"output":"done"}}}),
            json!({"type":"session.idle","data":{"sessionID":"s1"}}),
        ]
    }

    fn respond_sse(stream: &mut TcpStream, frames: &[Value], hold: Duration) {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        );
        for frame in frames {
            let _ = write!(stream, "data: {frame}\n\n");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(5));
        }
        if !hold.is_zero() {
            std::thread::sleep(hold);
        }
    }

    fn v2_harness(cli: &str) -> OpenCodeV2Harness {
        OpenCodeV2Harness::new(HarnessConfig::new(cli))
    }

    #[test]
    fn a_v2_fork_is_top_level_but_a_subagent_child_is_parented() {
        let fork = session_summary(&json!({
            "id": "ses-fork",
            "title": "Forked chat",
            "parentID": "ses-source",
            "fork": { "sessionID": "ses-source", "boundary": "turn" },
            "time": { "updated": 9 },
        }))
        .expect("a forked session parses");
        assert_eq!(
            fork.parent, None,
            "a fork is a top-level chat, not a subagent child"
        );
        let child = session_summary(&json!({
            "id": "ses-child",
            "title": "Child chat",
            "parentID": "ses-source",
            "time": { "updated": 9 },
        }))
        .expect("a subagent child parses");
        assert_eq!(
            child.parent.as_ref().map(SessionId::as_str),
            Some("ses-source")
        );
    }

    #[test]
    fn a_v2_form_uses_key_type_and_option_labels() {
        let request = form_from_value(&json!({
            "id": "form-1",
            "sessionID": "ses-1",
            "title": "Deploy where?",
            "fields": [{
                "key": "target",
                "title": "Target",
                "type": "multiselect",
                "required": true,
                "options": [
                    {"value": "prod", "label": "Production"},
                    {"value": "stage", "label": "Staging"}
                ]
            }]
        }))
        .expect("a v2 form parses");
        assert_eq!(request.id, "form-1");
        assert_eq!(request.fields.len(), 1);
        assert_eq!(request.fields[0].id, "target");
        assert_eq!(request.fields[0].kind, FormFieldKind::Multiselect);
        assert_eq!(request.fields[0].options, ["Production", "Staging"]);
    }

    #[test]
    fn a_fake_v2_service_discovers_and_lists_catalogs() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("catalog");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));

        harness.start().expect("attaches to the fake service");
        assert_eq!(harness.health().state, HealthState::Ready);
        assert_eq!(harness.id().as_str(), "opencode-v2");

        let providers = harness.providers().expect("providers");
        assert_eq!(providers[0].id, "p1");
        assert_eq!(providers[0].name, "Provider One");

        let models = harness.models().expect("models");
        assert_eq!(models.len(), 1, "disabled models are left out");
        assert_eq!(models[0].key, "p1/m1");
        assert_eq!(models[0].variants, ["low", "high"]);
        assert_eq!(models[0].context_limit, 1000);

        let agents = harness.agents().expect("agents");
        assert_eq!(agents[0].name, "build");
        assert_eq!(agents[0].mode, "primary");

        let commands = harness.commands(None, None).expect("commands");
        assert_eq!(commands[0].name, "review");
        let skills = harness.skills(None, None).expect("skills");
        assert_eq!(skills[0].id, "sk1");

        let sessions = harness.sessions().expect("sessions");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id.as_str(), "s1");
        assert_eq!(sessions[0].title, "Session One");
        assert_eq!(
            sessions[0].directory.as_deref(),
            Some(std::path::Path::new("/tmp/work"))
        );
        assert_eq!(
            sessions[1].parent.as_ref().map(SessionId::as_str),
            Some("s1")
        );

        let session = harness.session(&SessionId::new("s1")).expect("session");
        assert_eq!(session.title, "Session One");

        let created = harness
            .create_session(NewSession {
                title: Some("Created".into()),
                ..Default::default()
            })
            .expect("create");
        assert_eq!(created.id.as_str(), "s3");
        let fork = harness
            .fork_session(&SessionId::new("s1"), None)
            .expect("fork");
        assert_eq!(fork.id.as_str(), "s4");
        harness
            .rename_session(&SessionId::new("s1"), "Renamed")
            .expect("rename");
        harness
            .delete_session(&SessionId::new("s1"))
            .expect("delete");

        harness.stop().expect("disconnect");
        assert_eq!(harness.health().state, HealthState::Unavailable);
        assert!(matches!(
            harness.models().unwrap_err(),
            HarnessError::Unavailable(_)
        ));
    }

    #[test]
    fn a_draft_title_is_left_to_the_service_to_generate() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("draft-title");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches to the fake service");

        harness
            .create_session(NewSession {
                title: Some(DRAFT_TITLE.into()),
                ..Default::default()
            })
            .expect("create");

        let create = server
            .requests()
            .into_iter()
            .find(|request| request.starts_with("POST /api/session "))
            .expect("the create request");
        assert!(
            !create.contains("\"title\""),
            "the draft title must not ride the create, or v2 never auto-names the chat: {create}"
        );
    }

    #[test]
    fn a_prompt_switches_a_changed_choice_and_never_sends_the_own_agent_as_a_mention() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("prompt-choice");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches to the fake service");
        let session = SessionId::new("s1");

        // the session already runs build / p1/m1#low: no switch is needed
        harness
            .send_prompt(
                &session,
                Prompt {
                    text: "same choice".into(),
                    choice: ModelChoice {
                        agent: Some("build".into()),
                        model: Some("p1/m1".into()),
                        variant: Some("low".into()),
                    },
                    ..Default::default()
                },
            )
            .expect("prompt is accepted");
        let unchanged = server.requests();
        assert!(
            !unchanged
                .iter()
                .any(|request| request.starts_with("POST /api/session/s1/agent ")
                    || request.starts_with("POST /api/session/s1/model ")),
            "an unchanged choice must not re-switch the session: {unchanged:?}"
        );

        harness
            .send_prompt(
                &session,
                Prompt {
                    text: "changed choice".into(),
                    choice: ModelChoice {
                        agent: Some("plan".into()),
                        model: Some("p1/m1".into()),
                        variant: Some("high".into()),
                    },
                    ..Default::default()
                },
            )
            .expect("prompt is accepted");
        let requests = server.requests();
        let prompt = requests
            .iter()
            .find(|request| request.starts_with("POST /api/session/s1/prompt "))
            .expect("the prompt request");
        assert!(
            !prompt.contains("\"agents\""),
            "v2 `agents` is the @-mention list, not the session's own agent: {prompt}"
        );
        assert!(
            requests.iter().any(|request| {
                request.starts_with("POST /api/session/s1/agent ")
                    && request.contains("\"agent\":\"plan\"")
            }),
            "a changed agent is switched on the session: {requests:?}"
        );
        assert!(
            requests.iter().any(|request| {
                request.starts_with("POST /api/session/s1/model ")
                    && request.contains("\"variant\":\"high\"")
            }),
            "a changed model/variant is switched on the session: {requests:?}"
        );
    }

    #[test]
    fn a_prompt_sends_attachments_as_data_url_files() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("prompt-attachments");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches to the fake service");

        harness
            .send_prompt(
                &SessionId::new("s1"),
                Prompt {
                    text: "hata".into(),
                    attachments: vec![Attachment {
                        filename: "ref.png".into(),
                        mime: "image/png".into(),
                        bytes: Arc::new(vec![0x89, b'P', b'N', b'G']),
                    }],
                    ..Default::default()
                },
            )
            .expect("prompt with an attachment is accepted");

        let prompt = server
            .requests()
            .into_iter()
            .find(|request| request.starts_with("POST /api/session/s1/prompt "))
            .expect("the prompt request");
        assert!(
            prompt.contains("\"files\""),
            "attachments travel in the prompt's files list: {prompt}"
        );
        assert!(
            prompt.contains("\"name\":\"ref.png\"")
                && prompt.contains("\"uri\":\"data:image/png;base64,iVBORw==\""),
            "the attachment is a named data URL: {prompt}"
        );
        assert!(
            !prompt.contains("\"agents\""),
            "files must not turn into @-mentioned agents: {prompt}"
        );
    }

    #[test]
    fn a_prompt_streams_text_reasoning_tools_and_idle() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("stream");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let events = harness.events();
        let session = SessionId::new("s1");
        harness
            .send_prompt(
                &session,
                Prompt {
                    text: "hi".into(),
                    ..Default::default()
                },
            )
            .expect("prompt is accepted");
        harness.interrupt(&session).expect("interrupt");
        harness.compact(&session, None).expect("compact");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut text = None;
        let mut reasoning = None;
        let mut tool = None;
        let mut idle = false;
        let mut steps = Vec::new();
        let mut permission_asked = 0;
        let mut form_asked = 0;
        let mut resolved = 0;
        let mut shell_output = None;
        while std::time::Instant::now() < deadline {
            while let Ok(event) = events.try_recv() {
                match event {
                    HarnessEvent::PartSnapshot { part } => match part.payload {
                        PartPayload::Text(value) if value.contains("Hello world") => {
                            text = Some(value);
                        }
                        PartPayload::Reasoning(value) => reasoning = Some(value),
                        PartPayload::Tool(snapshot) => {
                            if let ToolState::Completed { output } = &snapshot.state {
                                assert_eq!(
                                    snapshot.name, "bash",
                                    "the live row keeps the name only input.started carries"
                                );
                                tool = Some(output.clone());
                            }
                        }
                        PartPayload::StepStart => steps.push("start"),
                        PartPayload::StepFinish => steps.push("finish"),
                        _ => {}
                    },
                    HarnessEvent::SessionStatus {
                        state: SessionState::Idle,
                        ..
                    } => idle = true,
                    HarnessEvent::PermissionAsked { .. } => permission_asked += 1,
                    HarnessEvent::QuestionAsked { .. } => form_asked += 1,
                    HarnessEvent::QuestionResolved { .. } => resolved += 1,
                    HarnessEvent::CommandOutput {
                        result: Ok(output), ..
                    } => shell_output = Some(output),
                    _ => {}
                }
            }
            if text.is_some() && reasoning.is_some() && tool.is_some() && idle {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(text.as_deref(), Some("Hello world"));
        assert_eq!(reasoning.as_deref(), Some("think"));
        assert_eq!(tool.as_deref(), Some("ok"));
        assert_eq!(steps, ["start", "finish"]);
        assert_eq!(permission_asked, 1);
        assert_eq!(form_asked, 1);
        assert_eq!(resolved, 2);
        assert_eq!(shell_output.as_deref(), Some("done"));
        assert!(idle, "session.idle settled the turn");
    }

    #[test]
    fn a_v2_permission_and_form_round_trip() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("approvals");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        let permissions = harness.permissions(&session).expect("permissions");
        assert_eq!(permissions.len(), 1);
        assert_eq!(permissions[0].id, "p1");
        assert_eq!(permissions[0].action, "edit");
        assert_eq!(permissions[0].resources, ["src/main.rs"]);
        assert_eq!(permissions[0].diff.as_deref(), Some("@@ -1 +1 @@"));
        assert_eq!(permissions[0].message.as_deref(), Some("Allow edit?"));

        let forms = harness.forms(&session).expect("forms");
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].title, "Deploy where?");
        assert_eq!(forms[0].fields[0].kind, FormFieldKind::Text);
        assert!(forms[0].fields[0].required);
        assert_eq!(forms[0].fields[1].kind, FormFieldKind::Multiselect);
        assert_eq!(forms[0].fields[1].options, ["dev", "prod"]);

        harness
            .reply_permission(&session, "p1", PermissionDecision::Once)
            .expect("reply once");
        let mut answer = FormAnswer::default();
        answer.values.insert("target".into(), json!("prod"));
        answer.values.insert("envs".into(), json!(["dev"]));
        harness
            .reply_form(&session, "f1", answer.clone())
            .expect("multi-field answer");

        let requests = server.requests();
        assert!(requests.iter().any(|request| {
            request.contains("/api/session/s1/permission/p1/reply")
                && request.contains("\"decision\":\"once\"")
        }));
        assert!(requests.iter().any(|request| {
            request.contains("/api/session/s1/form/f1/reply")
                && request.contains("\"answer\"")
                && request.contains("\"target\":\"prod\"")
        }));

        let error = harness
            .reply_form(&session, "bad", answer)
            .expect_err("the fake rejects the bad form id");
        assert!(matches!(
            error,
            HarnessError::Failed(ref detail) if detail.contains("invalid answer")
        ));
    }

    /// A chat that existed before this launch restores from the same event log
    /// the service streams: user rows, assistant reasoning/text, its tool calls
    /// and the message's model. `idle` rows are bookkeeping and must not become
    /// transcript rows.
    #[test]
    fn a_v2_transcript_reads_the_message_log() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("history");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");

        let history = harness
            .transcript(&SessionId::new("s1"))
            .expect("the message log reads");
        assert_eq!(
            history.len(),
            2,
            "the idle row is log bookkeeping, not transcript"
        );
        assert_eq!(history[0].message.role, MessageRole::User);
        assert!(matches!(
            &history[0].parts[0].payload,
            PartPayload::Text(text) if text == "hello"
        ));
        let user_kinds: Vec<&str> = history[0]
            .parts
            .iter()
            .map(|part| part.payload.as_wire())
            .collect();
        assert_eq!(user_kinds, ["text", "file"]);
        assert!(matches!(
            &history[0].parts[1].payload,
            PartPayload::File(file)
                if file.filename == "note.txt"
                    && file.url == "data:text/plain;base64,aGVsbG8="
        ));

        let assistant = &history[1];
        assert_eq!(assistant.message.role, MessageRole::Assistant);
        assert_eq!(assistant.message.provider.as_deref(), Some("p1"));
        assert_eq!(assistant.message.model.as_deref(), Some("m1"));
        assert_eq!(
            assistant.message.variant.as_deref(),
            Some("max"),
            "the effort tier rides the message's model reference",
        );
        assert_eq!(assistant.message.completed_ms, Some(12));
        let kinds: Vec<&str> = assistant
            .parts
            .iter()
            .map(|part| part.payload.as_wire())
            .collect();
        assert_eq!(kinds, ["reasoning", "text", "tool"]);
        assert!(matches!(
            &assistant.parts[2].payload,
            PartPayload::Tool(tool)
                if tool.name == "bash"
                    && matches!(&tool.state, ToolState::Completed { output } if output == "ok")
                    && tool
                        .input
                        .as_ref()
                        .and_then(|input| input.get("command"))
                        .and_then(Value::as_str)
                        == Some("ls")
        ));
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.starts_with("GET /api/session/s1/message")),
            "the history read is the service's message log"
        );
    }

    #[test]
    fn a_v2_command_and_diff_round_trip() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("command-diff");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        harness
            .run_command(
                &session,
                CommandRun {
                    name: "review".into(),
                    text: "check the diff".into(),
                },
            )
            .expect("command");
        assert!(server.requests().iter().any(|request| {
            request.contains("/api/session/s1/command")
                && request.contains("\"name\":\"review\"")
                && request.contains("\"text\":\"check the diff\"")
        }));

        let diffs = harness.diff(&session).expect("diff");
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "src/main.rs");
        assert!(diffs[0].patch.contains("-old"));
        assert!(diffs[0].patch.contains("+new"));
    }

    #[test]
    fn a_v2_skill_and_command_reach_their_own_harness_registries() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("v2-skill-vs-command");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        // Skills must never go to POST /command (which only searches v2's
        // command registry and answers 404 for skills): the skill id rides
        // `skills: [{id}]` on /prompt, with the user's argument text intact.
        harness
            .send_prompt(
                &session,
                Prompt {
                    text: "/skill-one check prod".into(),
                    skill: Some(CommandRun {
                        name: "sk1".into(),
                        text: "check prod".into(),
                    }),
                    ..Default::default()
                },
            )
            .expect("skill prompt accepted");
        let requests = server.requests();
        let skill_req = requests
            .iter()
            .find(|request| request.contains("POST /api/session/s1/prompt"))
            .expect("skill hit /prompt route");
        assert!(
            skill_req.contains("\"skills\":[{\"id\":\"sk1\"}]"),
            "skill attachment uses the skill id (sk1), not its display name: {skill_req}"
        );
        assert!(skill_req.contains("\"text\":\"check prod\""));
        assert!(
            !requests
                .iter()
                .any(|request| request.contains("POST /api/session/s1/command"))
        );

        // Commands go to /api/session/{id}/command with {name, text} and also
        // pass the user's composer choice through apply_prompt_choice.
        server.clear_requests();
        harness
            .send_prompt(
                &session,
                Prompt {
                    text: "/review fast".into(),
                    command: Some(CommandRun {
                        name: "review".into(),
                        text: "fast".into(),
                    }),
                    ..Default::default()
                },
            )
            .expect("command prompt accepted");
        let requests = server.requests();
        assert!(requests.iter().any(|request| {
            request.contains("POST /api/session/s1/command")
                && request.contains("\"name\":\"review\"")
                && request.contains("\"text\":\"fast\"")
        }));
        assert!(
            !requests
                .iter()
                .any(|request| request.contains("POST /api/session/s1/prompt"))
        );
    }

    #[test]
    fn a_v2_catalog_reads_the_session_or_workspace_location() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("v2-catalog-location");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        // s1's own location.directory is /tmp/work in FakeV2; the shared
        // adapter's config.directory is None, so without session/directory
        // resolution the catalog query would omit location[directory].
        harness.commands(Some(&session), None).expect("commands");
        harness.skills(Some(&session), None).expect("skills");
        let requests = server.requests();
        for route in ["/api/command?", "/api/skill?"] {
            assert!(
                requests
                    .iter()
                    .any(|request| request.starts_with(&format!("GET {route}"))
                        && request.contains("location%5Bdirectory%5D=%2Ftmp%2Fwork")),
                "catalog {route} must be scoped to session directory /tmp/work: {requests:?}"
            );
        }

        server.requests().clear();
        harness
            .commands(None, Some(std::path::Path::new("/tmp/explicit-ws")))
            .expect("explicit dir commands");
        assert!(server.requests().iter().any(|request| {
            request.starts_with("GET /api/command?") && request.contains("location%5Bdirectory%5D=")
        }));
    }

    #[test]
    fn a_v2_inbox_revert_shell_and_background_round_trip() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("v2-surfaces");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        let items = harness.inbox(&session).expect("inbox");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, InboxKind::User);
        assert_eq!(items[0].delivery, InboxDelivery::Queue);
        assert_eq!(items[1].kind, InboxKind::Synthetic);
        assert_eq!(items[1].delivery, InboxDelivery::Steer);

        harness
            .update_inbox(&session, "i1", InboxDelivery::Steer)
            .expect("steer");
        harness.cancel_inbox(&session, "i1").expect("cancel");
        harness.stage_revert(&session, "m1").expect("stage revert");
        harness.commit_revert(&session).expect("commit revert");
        harness.clear_revert(&session).expect("clear revert");
        harness.run_shell(&session, "ls -la").expect("shell");
        harness.background_session(&session).expect("background");

        let requests = server.requests();
        assert!(requests.iter().any(|request| {
            request.contains("PATCH /api/session/s1/inbox/i1")
                && request.contains("\"delivery\":\"steer\"")
        }));
        assert!(
            requests
                .iter()
                .any(|request| request.contains("DELETE /api/session/s1/inbox/i1"))
        );
        assert!(requests.iter().any(|request| {
            request.contains("POST /api/session/s1/revert/stage")
                && request.contains("\"messageID\":\"m1\"")
        }));
        assert!(
            requests
                .iter()
                .any(|request| request.contains("POST /api/session/s1/revert/commit"))
        );
        assert!(
            requests
                .iter()
                .any(|request| request.contains("DELETE /api/session/s1/revert"))
        );
        assert!(requests.iter().any(|request| {
            request.contains("POST /api/session/s1/shell") && request.contains("ls -la")
        }));
        assert!(
            requests
                .iter()
                .any(|request| request.contains("POST /api/session/s1/background"))
        );
    }

    #[test]
    fn a_v2_skill_activation_and_mcp_management_round_trip() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("v2-skills-mcp");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s1");

        harness
            .activate_skill(&session, "sk1")
            .expect("activate skill");
        let servers = harness.mcp_servers().expect("mcp servers");
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "files");
        assert_eq!(servers[0].status, McpStatus::Connected);
        assert_eq!(servers[1].status, McpStatus::Pending);

        let mut env = std::collections::BTreeMap::new();
        env.insert("TOKEN".to_string(), "t".to_string());
        harness
            .add_mcp(McpConfig {
                name: "files".into(),
                command: Some("npx server".into()),
                url: None,
                env,
            })
            .expect("add mcp");
        harness.connect_mcp("files").expect("connect");
        harness.disconnect_mcp("files").expect("disconnect");
        harness.remove_mcp("files").expect("remove");

        let error = harness
            .add_mcp(McpConfig {
                name: "bad".into(),
                command: Some("npx bad".into()),
                url: None,
                env: Default::default(),
            })
            .expect_err("the fake rejects the bad MCP server");
        assert!(matches!(
            error,
            HarnessError::Failed(ref detail) if detail.contains("boom")
        ));

        let requests = server.requests();
        assert!(requests.iter().any(|request| {
            request.contains("POST /api/experimental/session/s1/skill")
                && request.contains("\"id\":\"sk1\"")
        }));
        assert!(requests.iter().any(|request| {
            request.contains("PUT /api/experimental/mcp/files")
                && request.contains("\"type\":\"local\"")
                && request.contains("\"npx\"")
                && request.contains("\"server\"")
                && request.contains("\"TOKEN\":\"t\"")
        }));
        assert!(
            requests
                .iter()
                .any(|request| { request.contains("POST /api/experimental/mcp/files/connect") })
        );
        assert!(
            requests
                .iter()
                .any(|request| { request.contains("POST /api/experimental/mcp/files/disconnect") })
        );
        assert!(
            requests
                .iter()
                .any(|request| { request.contains("DELETE /api/experimental/mcp/files") })
        );
    }

    /// D: a frame split mid-character must decode to the character, not to
    /// `\u{FFFD}`. The old decoder ran `from_utf8_lossy` on each socket read,
    /// so a UTF-8 sequence straddling two reads was destroyed for good.
    #[test]
    fn a_frame_split_mid_character_survives_the_socket_boundary() {
        let payload = json!({
            "type": "session.text.delta",
            "data": {
                "sessionID": "s1",
                "assistantMessageID": "m1",
                "ordinal": 1,
                "delta": "İstanbul 🚀",
            }
        });
        let frame = format!("data: {payload}\n\n");
        // split inside the two-byte "İ" (0xC4 0xB0) so neither chunk is valid
        // UTF-8 on its own, exactly what a socket read can produce
        let split = frame.find('İ').expect("the character is present") + 1;
        assert!(frame.is_char_boundary(split - 1) && !frame.is_char_boundary(split));
        let mut buffer: Vec<u8> = Vec::new();

        buffer.extend_from_slice(&frame.as_bytes()[..split]);
        assert!(
            next_sse_frame(&buffer).is_none(),
            "half a frame is not a frame"
        );
        buffer.extend_from_slice(&frame.as_bytes()[split..]);

        let (complete, consumed) = next_sse_frame(&buffer).expect("the whole frame arrives");
        assert_eq!(consumed, frame.len());
        let value = sse_data(&complete).expect("the frame is JSON");
        let mut state = V2StreamState::default();
        let event = translate_v2_event(&value, &mut state).expect("the delta translates");
        let HarnessEvent::PartSnapshot { part } = event else {
            panic!("a text delta is a part snapshot: {event:?}");
        };
        let PartPayload::Text(text) = part.payload else {
            panic!("a text delta is text");
        };
        assert_eq!(text, "İstanbul 🚀", "the split character is intact");
        assert!(
            !text.contains('\u{FFFD}'),
            "no replacement character: {text}"
        );
    }

    /// D: the delimiter is found on bytes, so a `\r` at the end of one read
    /// and its `\n` at the start of the next still separate two frames.
    #[test]
    fn a_crlf_split_across_reads_still_separates_frames() {
        let first = json!({"type": "session.idle", "data": {"sessionID": "s1"}});
        let second = json!({"type": "session.idle", "data": {"sessionID": "s2"}});
        let wire = format!("data: {first}\r\n\r\ndata: {second}\r\n\r\n");
        // the split lands between the `\r` and the `\n` of the blank line
        // that ends the first frame
        let split = wire.find("\r\n\r\n").expect("a CRLF blank line") + 1;
        let mut buffer: Vec<u8> = Vec::new();
        buffer.extend_from_slice(&wire.as_bytes()[..split]);
        assert!(
            next_sse_frame(&buffer).is_none(),
            "a lone `\r` is not the end of a frame"
        );

        buffer.extend_from_slice(&wire.as_bytes()[split..]);
        let (frame, consumed) = next_sse_frame(&buffer).expect("the first frame is whole");
        assert_eq!(
            sse_data(&frame).expect("the first frame is JSON")["data"]["sessionID"],
            "s1"
        );
        buffer.drain(..consumed);
        let (frame, _) = next_sse_frame(&buffer).expect("the second frame is whole");
        assert_eq!(
            sse_data(&frame).expect("the second frame is JSON")["data"]["sessionID"],
            "s2"
        );
    }

    /// E: an unknown `session.status` word is not news. Mapping it to `Retry`
    /// pinned the chat "Running" forever, because no idle event follows a
    /// status the adapter never understood.
    #[test]
    fn an_unknown_session_status_is_dropped_not_read_as_busy() {
        let mut state = V2StreamState::default();
        let known = json!({
            "type": "session.status",
            "data": { "sessionID": "s1", "status": { "type": "busy" } }
        });
        assert_eq!(
            translate_v2_event(&known, &mut state),
            Some(HarnessEvent::SessionStatus {
                session: SessionId::new("s1"),
                state: SessionState::Busy,
            })
        );
        let idle = json!({
            "type": "session.status",
            "data": { "sessionID": "s1", "status": { "type": "idle" } }
        });
        assert_eq!(
            translate_v2_event(&idle, &mut state),
            Some(HarnessEvent::SessionStatus {
                session: SessionId::new("s1"),
                state: SessionState::Idle,
            })
        );
        let unknown = json!({
            "type": "session.status",
            "data": { "sessionID": "s1", "status": { "type": "hibernating" } }
        });
        assert_eq!(
            translate_v2_event(&unknown, &mut state),
            None,
            "an unknown status is not news and must not pin a spinner"
        );
    }

    #[test]
    fn v2_structured_errors_and_session_events_translate() {
        let mut state = V2StreamState::default();
        let error = json!({
            "type": "session.execution.failed",
            "data": {
                "sessionID": "s1",
                "error": {
                    "type": "provider",
                    "message": "rate limited",
                    "retryAfterMs": 1000
                }
            }
        });
        assert_eq!(
            translate_v2_event(&error, &mut state),
            Some(HarnessEvent::Error {
                session: Some(SessionId::new("s1")),
                message: "rate limited".into(),
                retryable: true,
            })
        );

        let created = json!({
            "type": "session.created",
            "data": {
                "info": {
                    "id": "s2",
                    "title": "Child",
                    "parentID": "s1",
                    "agent": "build",
                    "time": { "updated": 7 },
                    "location": { "directory": "/tmp/work" }
                }
            }
        });
        assert_eq!(
            translate_v2_event(&created, &mut state),
            Some(HarnessEvent::SessionCreated {
                session: SessionId::new("s2"),
                title: Some("Child".into()),
                parent: Some(SessionId::new("s1")),
                agent: Some("build".into()),
            })
        );

        let live_created = json!({
            "type": "session.created",
            "data": {
                "sessionID": "s5",
                "parentID": "s1",
                "agent": "build",
                "projectID": "p1",
                "location": { "directory": "/tmp/work" }
            }
        });
        assert_eq!(
            translate_v2_event(&live_created, &mut state),
            Some(HarnessEvent::SessionCreated {
                session: SessionId::new("s5"),
                title: None,
                parent: Some(SessionId::new("s1")),
                agent: Some("build".into()),
            }),
            "the live flat sessionID shape is accepted too"
        );

        let skill = json!({
            "type": "session.skill.activated",
            "data": {
                "sessionID": "s1",
                "id": "sk1",
                "name": "deploy",
                "text": "activated"
            }
        });
        assert_eq!(
            translate_v2_event(&skill, &mut state),
            Some(HarnessEvent::CommandOutput {
                session: SessionId::new("s1"),
                result: Ok("Skill activated: deploy".into()),
            })
        );

        let ended = json!({
            "type": "session.execution.succeeded",
            "data": { "sessionID": "s1" }
        });
        assert_eq!(
            translate_v2_event(&ended, &mut state),
            Some(HarnessEvent::SessionStatus {
                session: SessionId::new("s1"),
                state: SessionState::Idle,
            })
        );
        let interrupted = json!({
            "type": "session.execution.interrupted",
            "data": { "sessionID": "s1", "reason": "user" }
        });
        assert_eq!(
            translate_v2_event(&interrupted, &mut state),
            Some(HarnessEvent::SessionStatus {
                session: SessionId::new("s1"),
                state: SessionState::Idle,
            }),
            "an interrupted turn must clear the running state"
        );
    }

    #[test]
    fn an_interrupted_turn_is_an_error_and_a_superseded_one_is_not() {
        let event = |kind: &str, reason: Option<&str>| json!({ "type": kind, "data": { "sessionID": "s1", "reason": reason } });
        for kind in [
            "session.execution.interrupted",
            "session.execution.cancelled",
        ] {
            assert_eq!(
                interruption_error(&event(kind, Some("shutdown"))),
                Some(HarnessEvent::Error {
                    session: Some(SessionId::new("s1")),
                    message: "turn interrupted (shutdown)".into(),
                    retryable: false,
                })
            );
            assert_eq!(interruption_error(&event(kind, Some("superseded"))), None);
        }
        assert_eq!(
            interruption_error(&event("session.execution.succeeded", None)),
            None
        );
    }

    /// A card answers with labels and typed text; the service wants the
    /// option's value and a number, a boolean or a list.
    #[test]
    fn a_form_answer_takes_the_values_and_types_its_fields_ask_for() {
        let form = json!({ "fields": [
            { "key": "where", "type": "string",
              "options": [{ "value": "prod-eu", "label": "Production" }] },
            { "key": "envs", "type": "multiselect",
              "options": [{ "value": "d", "label": "Dev" }, { "value": "p", "label": "Prod" }] },
            { "key": "count", "type": "integer" },
            { "key": "ratio", "type": "number" },
            { "key": "sure", "type": "boolean" },
            { "key": "note", "type": "string" },
            { "key": "odd", "type": "integer" },
        ]});
        let mut answer = FormAnswer::default();
        for (key, value) in [
            ("where", json!("Production")),
            ("envs", json!("Prod")),
            ("count", json!("3")),
            ("ratio", json!("1.5")),
            ("sure", json!("Yes")),
            ("note", json!([])),
            ("odd", json!("many")),
        ] {
            answer.values.insert(key.into(), value);
        }
        shape_form_answer(&form, &mut answer);
        assert_eq!(answer.values.get("where"), Some(&json!("prod-eu")));
        assert_eq!(answer.values.get("envs"), Some(&json!(["p"])));
        assert_eq!(answer.values.get("count"), Some(&json!(3)));
        assert_eq!(answer.values.get("ratio"), Some(&json!(1.5)));
        assert_eq!(answer.values.get("sure"), Some(&json!(true)));
        assert_eq!(answer.values.get("note"), None, "nothing was entered");
        assert_eq!(
            answer.values.get("odd"),
            Some(&json!("many")),
            "what cannot be read is left for the service to refuse"
        );
    }

    /// A dropped answer does not say whether the service ran the request, so
    /// only a read is asked again.
    #[test]
    fn a_post_whose_answer_was_lost_is_not_sent_twice() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("lost-answer");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");

        let listener = TcpListener::bind("127.0.0.1:0").expect("dropping listener");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let drops = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the request arrives");
            let mut chunk = [0u8; 1024];
            let _ = stream.read(&mut chunk);
        });
        *harness.base_url.lock().expect("v2 base") = Some(url);
        let session = SessionId::new("s1");
        harness
            .reply_permission(&session, "p1", PermissionDecision::Once)
            .expect_err("the answer was lost");
        drops.join().expect("the listener saw it");
        assert!(
            !server
                .requests()
                .iter()
                .any(|request| request.contains("/permission/p1/reply")),
            "the rediscovered service must not get the request a second time"
        );
    }

    #[test]
    fn a_renamed_session_reaches_the_store_as_a_title_change() {
        let mut state = V2StreamState::default();
        // the envelope the live 2.3.2 service sends after the first turn
        // auto-names a chat, and when the user renames one
        let renamed = json!({
            "id": "evt_1",
            "created": 1,
            "type": "session.renamed",
            "location": { "directory": "/tmp/work" },
            "data": { "sessionID": "s1", "title": "Generated title" },
            "durable": { "aggregateID": "s1", "seq": 15, "version": 1 }
        });
        assert_eq!(
            translate_v2_event(&renamed, &mut state),
            Some(HarnessEvent::SessionChanged {
                session: SessionId::new("s1"),
                title: Some("Generated title".into()),
                parent: None,
                agent: None,
            })
        );
    }

    #[test]
    fn a_stopped_service_is_started_and_attached() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("start");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let cli = fake_cli(xdg.dir(), &server.url, true);
        let mut harness = v2_harness(&cli);
        harness.start().expect("starts and attaches");
        assert_eq!(harness.health().state, HealthState::Ready);
        assert!(xdg.dir().join("started").exists(), "service start ran");
    }

    /// Reading never wakes a service its owner stopped; sending does.
    #[test]
    fn only_a_prompt_or_a_start_wakes_a_stopped_service() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("stopped");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let cli = fake_cli(xdg.dir(), &server.url, true);
        let started = xdg.dir().join("started");
        let mut harness = v2_harness(&cli);
        let error = harness.start_attached().unwrap_err();
        assert!(format!("{error:?}").contains("stopped"), "{error:?}");
        assert!(!started.exists());

        harness.start().expect("an explicit start");
        std::fs::remove_file(&started).expect("the owner stops it");
        let gone = || Some("http://127.0.0.1:1".to_string());
        xdg.write_registration("http://127.0.0.1:1", "secret");
        *harness.base_url.lock().expect("base") = gone();
        assert!(harness.sessions().is_err());
        assert!(!started.exists(), "a list does not start it");
        let _ = harness.create_session(NewSession::default());
        assert!(started.exists(), "a new chat does");

        std::fs::remove_file(&started).expect("stopped again");
        *harness.base_url.lock().expect("base") = gone();
        let _ = harness.revive();
        assert!(started.exists(), "Start on a tracked instance does");
    }

    #[test]
    fn missing_cli_and_missing_registration_are_distinct_states() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("missing");
        let missing = xdg.dir().join("not-an-opencode");
        let mut harness = v2_harness(&missing.to_string_lossy());
        let error = harness.start().unwrap_err();
        assert!(matches!(
            error,
            HarnessError::Unavailable(ref detail) if detail.contains("CLI not found")
        ));

        let server = FakeV2::start("secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        let error = harness.start().unwrap_err();
        assert!(matches!(
            error,
            HarnessError::Unavailable(ref detail) if detail.contains("registration file is missing")
        ));
    }

    #[test]
    fn bad_credentials_are_unavailable() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("bad");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "wrong");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        let error = harness.start().unwrap_err();
        assert!(matches!(
            error,
            HarnessError::Unavailable(ref detail) if detail.contains("registration password")
        ));
        assert_eq!(harness.health().state, HealthState::Unavailable);
    }

    #[test]
    fn a_401_rereads_the_rotated_registration_file() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("rotate");
        let server = FakeV2::start("new-secret");
        xdg.write_registration(&server.url, "old-secret");
        server.rotate_on_unauthorized(xdg.registration_path(), "new-secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("the rotated password is re-read");
        assert_eq!(harness.health().state, HealthState::Ready);
    }

    fn wait_for_refused(addr: &str) {
        for _ in 0..200 {
            if TcpStream::connect(addr).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("old service endpoint never went away");
    }

    #[test]
    fn cached_credentials_recover_after_a_restart_at_a_new_url() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("restart-recover");
        let old = FakeV2::start("secret");
        xdg.write_registration(&old.url, "secret");
        let cli = fake_cli(xdg.dir(), &old.url, false);
        let mut harness = v2_harness(&cli);
        harness.start().expect("attaches to the old service");
        assert_eq!(harness.health().state, HealthState::Ready);

        // The old service dies and a replacement comes up on another URL. The
        // CLI reports it stopped until started again, while the registration
        // file already names the new service.
        let old_addr = old.url.trim_start_matches("http://").to_string();
        drop(old);
        wait_for_refused(&old_addr);
        let fresh = FakeV2::start("rotated");
        xdg.write_registration(&fresh.url, "rotated");
        std::fs::write(xdg.dir().join("service-url"), &fresh.url).expect("service URL");
        std::fs::remove_file(xdg.dir().join("started")).expect("service stopped");

        harness
            .start()
            .expect("cached start rediscovers and attaches the new service");
        assert_eq!(harness.health().state, HealthState::Ready);
        assert!(
            xdg.dir().join("started").exists(),
            "rediscovery starts the stopped attached service"
        );
        let agents = harness
            .agents()
            .expect("the rediscovered service answers catalogs");
        assert_eq!(agents[0].name, "build");
        assert!(
            fresh
                .requests()
                .iter()
                .any(|request| request.starts_with("GET /api/info")),
            "start verified the rediscovered endpoint"
        );
        let mut pumped = false;
        for _ in 0..100 {
            if fresh
                .requests()
                .iter()
                .any(|request| request.starts_with("GET /api/event"))
            {
                pumped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pumped, "event pump reattached to the rediscovered service");

        // A healthy cached endpoint is trusted without spawning the service.
        std::fs::remove_file(xdg.dir().join("started")).expect("marker");
        harness
            .start()
            .expect("healthy cached endpoint stays attached");
        assert_eq!(harness.health().state, HealthState::Ready);
        assert!(
            !xdg.dir().join("started").exists(),
            "a healthy cached start must not spawn the service"
        );
    }

    #[test]
    fn request_connect_failures_rediscover_the_restarted_service() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("request-recover");
        let old = FakeV2::start("secret");
        xdg.write_registration(&old.url, "secret");
        let cli = fake_cli(xdg.dir(), &old.url, false);
        let mut harness = v2_harness(&cli);
        harness.start().expect("attaches to the old service");

        let old_addr = old.url.trim_start_matches("http://").to_string();
        drop(old);
        wait_for_refused(&old_addr);
        let fresh = FakeV2::start("secret");
        // The registration file is stale (still the dead URL); only service
        // discovery can find the replacement endpoint.
        std::fs::write(xdg.dir().join("service-url"), &fresh.url).expect("service URL");

        let agents = harness
            .agents()
            .expect("a connect failure rediscovers the restarted service");
        assert_eq!(agents[0].name, "build");
        assert!(
            fresh
                .requests()
                .iter()
                .any(|request| request.starts_with("GET /api/agent")),
            "the retried request reached the rediscovered service"
        );
    }

    #[test]
    fn observe_turn_reads_v2_pending_asks_and_reports_a_missing_session() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("observe");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches to the fake service");
        let request = crate::harness::TurnObservationRequest::new(vec!["hello".into()]);
        let observation = harness
            .observe_turn(&SessionId::new("s-obs"), &request)
            .expect("observe existing session");
        match observation {
            crate::harness::TurnObservation::Waiting {
                permissions,
                questions,
                cursor,
            } => {
                assert_eq!(
                    permissions.len(),
                    1,
                    "the pending v2 permission is restored"
                );
                assert_eq!(permissions[0].id, "p-obs");
                assert_eq!(questions.len(), 1, "the pending v2 question is restored");
                assert_eq!(questions[0].id, "f-obs");
                assert!(cursor.is_some(), "the last transcript message is reported");
            }
            other => panic!("expected pending asks, got {other:?}"),
        }
        let missing = harness
            .observe_turn(&SessionId::new("missing-session"), &request)
            .expect("a missing session is evidence, not an adapter failure");
        assert_eq!(
            missing,
            crate::harness::TurnObservation::MissingSession,
            "a 404 session is reported as missing rather than indeterminate"
        );
    }

    #[test]
    fn observe_turn_uses_the_services_authoritative_active_map() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("observe-active");
        let server = FakeV2::start("secret");
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches to the fake service");
        let request = crate::harness::TurnObservationRequest::new(vec!["original prompt".into()]);
        let active = SessionId::new("s-active");
        server.set_active(&["s-active"]);
        let fresh = harness
            .observe_turn(&active, &request)
            .expect("fresh observation");
        assert_eq!(
            fresh,
            crate::harness::TurnObservation::Active {
                cursor: Some("m-active".into())
            },
            "the service's active map proves a running turn after a fresh attach"
        );
        server.set_active(&[]);
        let idle = harness
            .observe_turn(&active, &request)
            .expect("idle observation");
        assert!(
            matches!(idle, crate::harness::TurnObservation::IdleWithPrompt { .. }),
            "absence from the active map is authoritative idle, not unknown; got {idle:?}"
        );
    }

    /// One session of the fake service: `rows` is its transcript, oldest first.
    fn seed_session(server: &FakeV2, id: &str, mut rows: Vec<Value>) {
        rows.reverse();
        let path = format!("/api/session/{id}");
        server.set_body(&path, json!({"data": {"id": id, "title": "t"}}));
        server.set_body(
            &format!("{path}/message"),
            json!({"data": rows, "cursor": {}}),
        );
        server.set_body(&format!("{path}/permission"), json!({"data": []}));
        server.set_body(&format!("{path}/form"), json!({"data": []}));
    }

    fn user_row(text: &str) -> Value {
        json!({"id": "u1", "time": {"created": 10}, "type": "user", "text": text})
    }

    fn assistant_row(text: &str) -> Value {
        json!({"id": "a1", "time": {"created": 11}, "type": "assistant", "content": [
            {"type": "text", "text": text},
            {"type": "tool", "id": "t1", "name": "bash", "state": {"status": "completed",
                "input": {"command": "ls"}, "content": [{"type": "text", "text": "ok"}]}}
        ]})
    }

    /// Everything the adapter reports until `last`, without the keepalives.
    fn events_until(
        harness: &OpenCodeV2Harness,
        last: impl Fn(&HarnessEvent) -> bool,
    ) -> Vec<HarnessEvent> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        loop {
            match harness.rx.try_recv() {
                Ok(event) => {
                    let done = last(&event);
                    events.push(event);
                    if done {
                        return events;
                    }
                }
                Err(_) => {
                    assert!(std::time::Instant::now() < deadline, "got only {events:?}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn is_idle(event: &HarnessEvent) -> bool {
        matches!(
            event,
            HarnessEvent::SessionStatus {
                state: SessionState::Idle,
                ..
            }
        )
    }

    fn texts(events: &[HarnessEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                HarnessEvent::PartSnapshot { part } => match &part.payload {
                    PartPayload::Text(text) => Some(text.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// The stream drops mid-answer and the turn goes on. The run must not be
    /// told its harness is gone, and the answer must not close over the hole.
    #[test]
    fn a_dropped_stream_keeps_the_turn_and_shows_no_text_with_a_hole() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("stream-gap");
        let delta = |text: &str| {
            json!({"type": "session.text.delta", "data":
            {"sessionID": "s-gap", "assistantMessageID": "a1", "ordinal": 0, "delta": text}})
        };
        let server = FakeV2::start_with_sse(
            "secret",
            vec![
                delta("the end"),
                json!({"type": "session.text.ended", "data": {"sessionID": "s-gap",
                    "assistantMessageID": "a1", "ordinal": 0, "text": "Hello world, the end"}}),
                json!({"type": "session.execution.succeeded", "data": {"sessionID": "s-gap"}}),
            ],
            Duration::from_secs(60),
        );
        server.cut_streams.lock().expect("cuts").push_back(vec![
            json!({"type": "session.execution.started", "data": {"sessionID": "s-gap"}}),
            json!({"type": "session.step.started", "data":
                {"sessionID": "s-gap", "assistantMessageID": "a1"}}),
            delta("Hello wor"),
        ]);
        seed_session(
            &server,
            "s-gap",
            vec![user_row("go"), assistant_row("Hello world, the end")],
        );
        server.set_active(&["s-gap"]);
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let events = events_until(&harness, is_idle);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, HarnessEvent::Reconnecting { attempt: 1 }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, HarnessEvent::Disconnected { .. })),
            "{events:?}"
        );
        assert_eq!(
            texts(&events),
            ["Hello wor", "Hello world, the end"],
            "{events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(event,
                HarnessEvent::PartSnapshot { part } if matches!(&part.payload,
                    PartPayload::Tool(tool) if matches!(tool.state, ToolState::Completed { .. })))),
            "a tool that finished in the gap is not left running: {events:?}"
        );
    }

    /// The stored text of a block that is still running is empty; reading it
    /// must not take back what the person already sees.
    #[test]
    fn a_running_block_keeps_its_text_until_the_whole_one_is_stored() {
        let mut state = V2StreamState::default();
        let session = SessionId::new("s");
        let event = |kind: &str, field: &str, text: &str| {
            json!({"type": kind, "data":
            {"sessionID": "s", "assistantMessageID": "a1", "ordinal": 0, field: text}})
        };
        let delta = |text: &str| event("session.text.delta", "delta", text);
        assert!(translate_v2_event(&delta("Hel"), &mut state).is_some());
        state.stream_dropped();
        let stored = |text: &str| HistoryPart {
            id: "a1:text".into(),
            payload: PartPayload::Text(text.into()),
        };
        assert!(!state.adopt_stored(&session, "a1", &stored("")));
        assert!(translate_v2_event(&delta("rld"), &mut state).is_none());
        assert_eq!(state.reread, None);
        let ended = event("session.text.ended", "text", "Hello world");
        assert!(translate_v2_event(&ended, &mut state).is_none());
        assert_eq!(state.reread, Some(session.clone()));
        assert!(state.adopt_stored(&session, "a1", &stored("Hello world")));

        // A message whose start this connection saw has no hole.
        let step = json!({"type": "session.step.started",
            "data": {"sessionID": "s", "assistantMessageID": "a2"}});
        translate_v2_event(&step, &mut state);
        let fresh = json!({"type": "session.text.delta", "data":
            {"sessionID": "s", "assistantMessageID": "a2", "ordinal": 0, "delta": "New"}});
        assert!(translate_v2_event(&fresh, &mut state).is_some());
    }

    /// The turn failed and its question was answered while nobody listened.
    #[test]
    fn what_ended_during_the_gap_is_reported_after_the_reattach() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("stream-gap-end");
        let server = FakeV2::start_with_sse("secret", Vec::new(), Duration::from_secs(60));
        server.cut_streams.lock().expect("cuts").push_back(vec![
            json!({"type": "session.execution.started", "data": {"sessionID": "s-gap"}}),
            json!({"type": "permission.asked", "data": {"id": "p1", "sessionID": "s-gap",
                "action": "edit", "resources": ["a"], "message": "Allow?"}}),
        ]);
        seed_session(
            &server,
            "s-gap",
            vec![
                user_row("go"),
                assistant_row("half"),
                json!({"id": "i1", "time": {"created": 12}, "type": "idle",
                    "outcome": "failed", "error": {"type": "api", "message": "boom"}}),
            ],
        );
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let events = events_until(&harness, is_idle);
        assert!(events.iter().any(|event| matches!(event,
            HarnessEvent::PermissionReplied { request, .. } if request == "p1")));
        assert!(events.iter().any(|event| matches!(event,
            HarnessEvent::Error { message, .. } if message == "boom")));
    }

    /// A service that stays away is reported gone once, not on every attempt.
    #[test]
    fn a_service_that_stays_away_is_reported_gone_once() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("stream-gone");
        let server = FakeV2::start_with_sse("secret", Vec::new(), Duration::ZERO);
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        *harness.password.lock().expect("password") = Some("wrong".into());
        *harness.base_url.lock().expect("base") = Some("http://127.0.0.1:1".into());
        drop(server);
        events_until(&harness, |event| {
            matches!(event, HarnessEvent::Disconnected { .. })
        });
        std::thread::sleep(Duration::from_millis(200));
        let mut later = Vec::new();
        while let Ok(event) = harness.rx.try_recv() {
            later.push(event);
        }
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn the_live_probe_reads_the_turn_without_starting_a_service() {
        let _lock = lock_home();
        let xdg = XdgGuard::new("live-probe");
        let server = FakeV2::start_with_sse("secret", Vec::new(), Duration::from_secs(60));
        xdg.write_registration(&server.url, "secret");
        let mut harness = v2_harness(&fake_cli(xdg.dir(), &server.url, false));
        harness.start().expect("attaches");
        let session = SessionId::new("s-gap");
        let request = TurnObservationRequest::new(vec!["go".into()]);
        let mut probe = || harness.probe_active_turn(&session, &request);

        assert_eq!(
            probe().expect("unknown session"),
            TurnObservation::MissingSession
        );
        let idle = |outcome: &str| {
            json!({"id": "i1", "time": {"created": 12}, "type": "idle",
            "outcome": outcome, "error": {"message": "boom"}})
        };
        seed_session(
            &server,
            "s-gap",
            vec![user_row("go"), assistant_row("done"), idle("succeeded")],
        );
        server.set_active(&["s-gap"]);
        assert!(matches!(
            probe().expect("running"),
            TurnObservation::Active { .. }
        ));
        server.set_active(&[]);
        assert!(matches!(probe().expect("finished"),
            TurnObservation::Completed { result, .. } if result == "done"));
        // Half an answer and a recorded failure is no completed turn.
        seed_session(
            &server,
            "s-gap",
            vec![user_row("go"), assistant_row("half"), idle("failed")],
        );
        assert!(matches!(
            probe().expect("failed"),
            TurnObservation::Indeterminate { .. }
        ));
        server.set_body(
            "/api/session/s-gap/permission",
            json!({"data": [{"id": "p9", "sessionID": "s-gap", "action": "edit",
                "resources": ["a"], "message": "Allow?"}]}),
        );
        assert!(matches!(
            probe().expect("asking"),
            TurnObservation::Waiting { .. } | TurnObservation::Indeterminate { .. }
        ));
        let events = events_until(
            &harness,
            |event| matches!(event, HarnessEvent::PermissionAsked { request } if request.id == "p9"),
        );
        assert!(events.iter().any(|event| matches!(event,
            HarnessEvent::Error { message, .. } if message == "boom")));
        // A probe of a dead service is an error, never a cold start.
        drop(server);
        *harness.base_url.lock().expect("base") = Some("http://127.0.0.1:1".into());
        assert!(harness.probe_active_turn(&session, &request).is_err());
    }
}
