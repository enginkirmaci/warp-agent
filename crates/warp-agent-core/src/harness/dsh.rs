//! DeepSeek Harness (`dsh web`) through the harness interface.
//!
//! A behaviour-preserving extraction of the app's dsh client: one managed
//! `dsh web` singleton, the launch-token/cookie exchange, the WebSocket pump
//! and the fold that turns dsh's durable session events into the same
//! message/part shapes the transcript already renders. The typed stream is the
//! app-level vocabulary; the legacy `"dsh"` net key never leaves this module.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender, unbounded};
use serde_json::{Value, json};

use super::bridge::history_from_stored;
use super::interface::Harness;
use super::opencode::translate_event;
use super::shared::{PendingApprovals, filediffs, form_answers, partition_commands};
use super::types::*;
use crate::dsh::{
    DshHandle, agent_presets, commands as dsh_commands, create_session, execute_command,
    find_files as dsh_find_files, list_sessions as dsh_list_sessions, model_catalog,
    send_message as dsh_send_message,
};
use crate::oc::{ExitProbe, ServerProcess, StreamStatus, UiEvent, child_exited, find_free_port};

const HEALTH_POLL: Duration = Duration::from_secs(10);

/// How the managed `dsh web` child is launched; the registry carries this spec.
pub(crate) fn launch_spec() -> LaunchSpec {
    LaunchSpec {
        args: launch_args,
        env: launch_env,
        readiness: Readiness::LaunchCredential,
        timeout: Duration::from_secs(40),
        auth_timeout: Duration::ZERO,
        capture_line: Some(|line| crate::dsh::token_from_line(line).map(str::to_string)),
        timeout_message: "dsh web did not print its URL within 40 s.",
    }
}

fn launch_args(port: u16) -> Vec<String> {
    [
        "web".to_string(),
        "--no-open".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ]
    .to_vec()
}

fn launch_env() -> Vec<(&'static str, &'static str)> {
    Vec::new()
}

/// The archive request a chat deletion sends. `stopActivity` is what makes
/// deletion also stop a turn (and its running subagent descendants) the chat
/// still holds; without it dsh refuses the archive with
/// `workspace/session-active` and the run outlives the row the app removed.
fn archive_request(session: &str) -> serde_json::Value {
    serde_json::json!({
        "request": { "sessionId": session, "stopActivity": true },
    })
}

/// The managed dsh adapter.
pub struct DshHarness {
    id: HarnessId,
    config: HarnessConfig,
    runtime: tokio::runtime::Runtime,
    process: Option<ServerProcess>,
    handle: Option<DshHandle>,
    health: Arc<Mutex<HarnessHealth>>,
    tx: Sender<HarnessEvent>,
    rx: Receiver<HarnessEvent>,
    stop: Option<Sender<()>>,
    pump: Option<tokio::task::JoinHandle<()>>,
    forward: Option<tokio::task::JoinHandle<()>>,
    health_task: Option<tokio::task::JoinHandle<()>>,
    pending: Arc<PendingApprovals>,
}

impl DshHarness {
    pub fn new(config: HarnessConfig) -> Self {
        let (tx, rx) = unbounded();
        Self {
            id: HarnessId::new("dsh"),
            config,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
            process: None,
            handle: None,
            health: Arc::new(Mutex::new(HarnessHealth {
                state: HealthState::Starting,
                detail: None,
            })),
            tx,
            rx,
            stop: None,
            pump: None,
            forward: None,
            health_task: None,
            pending: PendingApprovals::new(),
        }
    }

    fn handle(&self) -> Result<DshHandle, HarnessError> {
        self.handle
            .clone()
            .ok_or_else(|| HarnessError::Unavailable("dsh is not running".into()))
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

    fn summary(&self, info: crate::oc::SessionInfo, directory: Option<PathBuf>) -> SessionSummary {
        SessionSummary {
            id: SessionId::new(info.id),
            title: info.title,
            parent: info.parent_id.map(SessionId::new),
            directory,
            updated_ms: info.updated_ms,
            created_ms: info.created_ms,
            running: info.running,
            origin: info.origin,
        }
    }

    fn spawn_forward(&mut self, ui_rx: Receiver<UiEvent>) {
        let tx = self.tx.clone();
        let health = Arc::clone(&self.health);
        let pending = Arc::clone(&self.pending);
        let task = self.runtime.spawn(async move {
            while let Ok(event) = ui_rx.recv().await {
                match event {
                    UiEvent::Event { event, .. } => {
                        if let Some(typed) = translate_event(&event) {
                            pending.observe(&typed);
                            let _ = tx.try_send(typed);
                        }
                    }
                    UiEvent::StreamStatus { status, .. } => match status {
                        StreamStatus::Connected => {
                            *health.lock().expect("health") = HarnessHealth::ready();
                            let _ = tx.try_send(HarnessEvent::Connected);
                        }
                        StreamStatus::Reconnecting { attempt } => {
                            *health.lock().expect("health") =
                                HarnessHealth::unavailable("dsh is reconnecting");
                            let _ = tx.try_send(HarnessEvent::Reconnecting { attempt });
                        }
                        StreamStatus::Failed => {
                            *health.lock().expect("health") =
                                HarnessHealth::unavailable("dsh event stream is down");
                            let _ = tx.try_send(HarnessEvent::Disconnected {
                                reason: Some("event stream is down".into()),
                            });
                        }
                    },
                    UiEvent::HealthChanged { healthy, .. } => {
                        let state = match healthy {
                            Some(true) => HarnessHealth::ready(),
                            _ => HarnessHealth::unavailable("dsh health check failed"),
                        };
                        *health.lock().expect("health") = state.clone();
                        let _ = tx.try_send(HarnessEvent::Health(state));
                    }
                    UiEvent::ServerCrashed { .. } => {
                        *health.lock().expect("health") =
                            HarnessHealth::unavailable("dsh web exited");
                        let _ = tx.try_send(HarnessEvent::Exited);
                    }
                    _ => {}
                }
            }
        });
        self.forward = Some(task);
    }

    fn spawn_health(&mut self, handle: DshHandle, stop_rx: Receiver<()>, exit_probe: ExitProbe) {
        let tx = self.tx.clone();
        let health = Arc::clone(&self.health);
        let task = self.runtime.spawn(async move {
            loop {
                // the first probe runs before the wait: a start that already
                // lost its child reports it, and the gauge fills immediately
                if child_exited(&exit_probe) {
                    *health.lock().expect("health") = HarnessHealth::unavailable("dsh web exited");
                    let _ = tx.try_send(HarnessEvent::Exited);
                    return;
                }
                let healthy = tokio::select! {
                    _ = stop_rx.recv() => return,
                    healthy = handle.alive() => healthy,
                };
                let state = if healthy {
                    HarnessHealth::ready()
                } else {
                    HarnessHealth::unavailable("dsh health check failed")
                };
                *health.lock().expect("health") = state.clone();
                let _ = tx.try_send(HarnessEvent::Health(state));
                tokio::select! {
                    _ = stop_rx.recv() => return,
                    _ = tokio::time::sleep(HEALTH_POLL) => {}
                }
            }
        });
        self.health_task = Some(task);
    }

    fn sessions_raw(&self, handle: &DshHandle) -> Result<Vec<SessionSummary>, HarnessError> {
        let sessions = self.block_on(dsh_list_sessions(handle, None))?;
        Ok(sessions
            .into_iter()
            .map(|(info, directory)| SessionSummary {
                id: SessionId::new(info.id),
                title: info.title,
                parent: info.parent_id.map(SessionId::new),
                directory: directory.map(PathBuf::from),
                updated_ms: info.updated_ms,
                created_ms: info.created_ms,
                running: info.running,
                origin: info.origin,
            })
            .collect())
    }
}

/// Turn evidence from dsh's follow state. A session can only be terminal,
/// idle-continuable or never-accepted when the follow proves the current turn
/// ended (or the session has no open turn and complete history); otherwise
/// pending-ask state is unknown and the conservative outcome is Indeterminate.
fn dsh_turn_observation(
    history: &[HistoryMessage],
    request: &TurnObservationRequest,
    active: bool,
    turn_done: Option<bool>,
    history_complete: Option<bool>,
    permissions: Vec<PermissionRequest>,
    questions: Vec<FormRequest>,
) -> TurnObservation {
    let turn_completed = turn_done == Some(true);
    let ask_state_known =
        !permissions.is_empty() || !questions.is_empty() || turn_done == Some(true);
    let allow_never_accepted = !active && turn_done == Some(true) && history_complete == Some(true);
    super::observation::classify_turn_observation(super::observation::TurnEvidence {
        history,
        request,
        active: Some(active),
        turn_completed,
        message_completion_is_terminal: true,
        permissions,
        questions,
        allow_never_accepted,
        ask_state_known,
    })
}

impl Harness for DshHarness {
    fn id(&self) -> HarnessId {
        self.id.clone()
    }

    fn health(&self) -> HarnessHealth {
        self.health.lock().expect("health lock").clone()
    }

    fn start(&mut self) -> Result<(), HarnessError> {
        if self.handle.is_some() {
            return Ok(());
        }
        let process = if let Some(reattach) = self.config.reattach.clone() {
            let Some(token) = reattach.token.clone() else {
                let detail = "dsh adoption requires its stored launch credential".to_string();
                self.set_health(HarnessHealth::unavailable(detail.clone()));
                return Err(HarnessError::Unavailable(detail));
            };
            // Adoption seam: verify the stored endpoint/auth without spawning,
            // then wrap the verified child. The credential is never logged.
            if self
                .runtime
                .block_on(crate::dsh::connect_with_token(&reattach.base_url, &token))
                .is_err()
            {
                let detail = "adopted dsh endpoint/auth verification failed".to_string();
                self.set_health(HarnessHealth::unavailable(detail.clone()));
                return Err(HarnessError::Unavailable(detail));
            }
            ServerProcess::adopt(&reattach.base_url, Some(token), reattach.identity)
        } else {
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
                |line| tracing::debug!("dsh: {line}"),
            ));
            match result {
                Ok(process) => process,
                Err(err) => {
                    let detail = format!("{err:#}");
                    self.set_health(HarnessHealth::unavailable(detail.clone()));
                    return Err(HarnessError::Failed(detail));
                }
            }
        };
        let token = process
            .token
            .clone()
            .ok_or_else(|| HarnessError::Failed("dsh web started without a launch token".into()))?;
        let exit_probe = process.exit_probe();
        let (frame_tx, frame_rx) = async_channel::bounded(64);
        let handle = DshHandle::new(&process.base_url, &token, frame_tx);
        let (ui_tx, ui_rx) = unbounded();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        self.process = Some(process);
        self.handle = Some(handle.clone());
        self.stop = Some(stop_tx);
        self.set_health(HarnessHealth::ready());
        self.pump = Some(self.runtime.spawn(crate::dsh::run_pump(
            handle.clone(),
            self.id.as_str().to_string(),
            ui_tx,
            stop_rx.clone(),
            frame_rx,
        )));
        self.spawn_forward(ui_rx);
        self.spawn_health(handle, stop_rx, exit_probe);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), HarnessError> {
        if self.stop.is_none() && self.process.is_none() && self.handle.is_none() {
            return Ok(());
        }
        if let Some(stop) = self.stop.take() {
            stop.close();
        }
        if let Some(task) = self.pump.take() {
            task.abort();
        }
        if let Some(task) = self.forward.take() {
            task.abort();
        }
        if let Some(task) = self.health_task.take() {
            task.abort();
        }
        if let Some(mut process) = self.process.take() {
            process.stop();
        }
        self.handle = None;
        self.set_health(HarnessHealth::unavailable("stopped"));
        let _ = self.tx.try_send(HarnessEvent::Disconnected {
            reason: Some("stopped".into()),
        });
        Ok(())
    }

    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError> {
        let handle = self.handle()?;
        // the model catalog moved from the session namespace to `models` in
        // dsh 0.2.3-alpha.3; the old route answers a plain-text 404
        let value = self.block_on(handle.rpc("models/catalog", json!({})))?;
        let mut providers = BTreeMap::new();
        for group in value
            .get("groups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = group.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = group.get("name").and_then(Value::as_str).unwrap_or(id);
            providers.insert(id.to_string(), name.to_string());
        }
        Ok(providers
            .into_iter()
            .map(|(id, name)| Provider { id, name })
            .collect())
    }

    fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
        let handle = self.handle()?;
        let models = self.block_on(model_catalog(&handle))?;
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
        let handle = self.handle()?;
        let agents = self.block_on(agent_presets(&handle))?;
        Ok(agents
            .into_iter()
            .map(|agent| Agent {
                name: agent.name,
                mode: agent.mode,
                hidden: agent.hidden,
            })
            .collect())
    }

    fn commands(
        &mut self,
        session: Option<&SessionId>,
        _directory: Option<&std::path::Path>,
    ) -> Result<Vec<Command>, HarnessError> {
        let handle = self.handle()?;
        let fallback = handle.any_session();
        let session = session
            .map(|session| session.as_str())
            .or(fallback.as_deref());
        let commands = self.block_on(dsh_commands(&handle, session))?;
        Ok(partition_commands(commands).0)
    }

    fn skills(
        &mut self,
        session: Option<&SessionId>,
        _directory: Option<&std::path::Path>,
    ) -> Result<Vec<Skill>, HarnessError> {
        let handle = self.handle()?;
        let fallback = handle.any_session();
        let session = session
            .map(|session| session.as_str())
            .or(fallback.as_deref());
        let commands = self.block_on(dsh_commands(&handle, session))?;
        Ok(partition_commands(commands).1)
    }

    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
        let handle = self.handle()?;
        self.sessions_raw(&handle)
    }

    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError> {
        self.sessions()?
            .into_iter()
            .find(|summary| &summary.id == session)
            .ok_or_else(|| HarnessError::Unavailable(format!("session {session} not found")))
    }

    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError> {
        let handle = self.handle()?;
        let messages = self.block_on(handle.messages(session.as_str()))?;
        Ok(history_from_stored(session, messages))
    }

    fn observe_turn(
        &mut self,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> Result<TurnObservation, HarnessError> {
        let summary = match self.session(session) {
            Ok(summary) => summary,
            Err(HarnessError::Unavailable(message)) if message.contains("not found") => {
                return Ok(TurnObservation::MissingSession);
            }
            Err(error) => return Err(error),
        };
        // Establish the follow/transcript first so its state is current
        // before reading the in-memory ask trackers.
        let history = self.transcript(session)?;
        let permissions = self.permissions(session)?;
        let questions = self.forms(session)?;
        let handle = self.handle()?;
        let turn_done = handle.session_turn_done(session.as_str());
        let history_complete = handle.session_history_complete(session.as_str());
        Ok(dsh_turn_observation(
            &history,
            request,
            summary.running,
            turn_done,
            history_complete,
            permissions,
            questions,
        ))
    }

    fn managed_child(&self) -> Option<HarnessReattach> {
        self.process.as_ref().and_then(ServerProcess::reattach)
    }

    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError> {
        if spec.parent.is_some() {
            return Err(HarnessError::Unsupported(
                "create_session with a parent on dsh",
            ));
        }
        let handle = self.handle()?;
        let directory = spec.directory.or_else(|| self.config.directory.clone());
        let folder = directory
            .as_ref()
            .map(|directory| directory.to_string_lossy().into_owned());
        let title = spec.title.unwrap_or_else(|| "New chat".into());
        let info = self.block_on(create_session(&handle, folder.as_deref(), &title))?;
        Ok(self.summary(info, directory))
    }

    fn fork_session(
        &mut self,
        _session: &SessionId,
        _before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError> {
        // the app's dsh fork is a UI flow (create a session for a transcript
        // seed); the dsh API has no server-side fork
        Err(HarnessError::Unsupported("fork_session"))
    }

    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        self.block_on(handle.rpc(
            "session/rename",
            json!({ "request": { "sessionId": session.as_str(), "title": title } }),
        ))
        .map(|_| ())
    }

    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        let reply = self.block_on(handle.rpc(
            "workspace/archiveSession",
            archive_request(session.as_str()),
        ))?;
        let ids: Vec<String> = reply
            .get("archivedSessionIds")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|id| id.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_else(|| vec![session.as_str().to_string()]);
        handle.note_archived(&ids);
        Ok(())
    }

    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError> {
        if prompt.background {
            return Err(HarnessError::Unsupported("background_prompt"));
        }
        let handle = self.handle()?;
        let session_id = session.as_str().to_string();
        let error_session = session.clone();
        let tx = self.tx.clone();
        let attachments: Vec<(String, String, std::sync::Arc<Vec<u8>>)> = prompt
            .attachments
            .into_iter()
            .map(|attachment| (attachment.filename, attachment.mime, attachment.bytes))
            .collect();
        self.runtime.spawn(async move {
            if let Err(err) = dsh_send_message(
                &handle,
                &session_id,
                &prompt.text,
                prompt.choice.model.as_deref(),
                prompt.choice.variant.as_deref(),
                prompt.choice.agent.as_deref(),
                &attachments,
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

    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        // A subagent is its own activation, not part of the parent's turn:
        // dsh's own client cancels one through `subagents/interruptByUser`,
        // and `session/cancel` against a child is refused. The parent map the
        // list already fills is what tells the two apart.
        if handle.is_child(session.as_str()) {
            let (method, args) = interrupt_call(true, session.as_str());
            return self.block_on(handle.rpc(method, args)).map(|_| ());
        }
        // The map can be cold (a restored tile, or the first stop after
        // launch), so do not trust it alone: dsh answers a child addressed as
        // a plain session with exactly two codes, and either one means "this
        // is a subagent, use its own endpoint". Retrying on them makes Stop
        // work without waiting for a list refresh — the failure it replaces
        // was a visible "session not found" while the child kept working.
        let (method, args) = interrupt_call(false, session.as_str());
        match self.block_on(handle.rpc(method, args)) {
            Ok(_) => Ok(()),
            Err(err) if is_subagent_refusal(&err) => {
                handle.note_child(session.as_str());
                let (method, args) = interrupt_call(true, session.as_str());
                self.block_on(handle.rpc(method, args)).map(|_| ())
            }
            Err(err) => Err(err),
        }
    }

    fn compact(&mut self, session: &SessionId, _model: Option<&str>) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        let text = self.block_on(execute_command(&handle, session.as_str(), "/compact"))?;
        let _ = self.tx.try_send(HarnessEvent::CommandOutput {
            session: session.clone(),
            result: Ok(text),
        });
        Ok(())
    }

    fn run_command(
        &mut self,
        session: &SessionId,
        command: CommandRun,
    ) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        let line = if command.text.is_empty() {
            format!("/{}", command.name)
        } else {
            format!("/{} {}", command.name, command.text)
        };
        let session_id = session.as_str().to_string();
        let error_session = session.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = match execute_command(&handle, &session_id, &line).await {
                Ok(text) => Ok(text),
                Err(err) => Err(format!("{err:#}")),
            };
            let _ = tx.try_send(HarnessEvent::CommandOutput {
                session: error_session,
                result,
            });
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
        _session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError> {
        let response = match decision {
            PermissionDecision::Once => "once",
            PermissionDecision::Always => "always",
            PermissionDecision::Reject => "reject",
        };
        let handle = self.handle()?;
        self.block_on(handle.answer_approval(request, response))?;
        self.pending.remove_permission(request);
        Ok(())
    }

    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError> {
        Ok(self.pending.forms_for(session))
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
        let handle = self.handle()?;
        let result = if answers.iter().all(Vec::is_empty) {
            self.block_on(handle.reject_question(&pending.id))
        } else {
            self.block_on(handle.answer_question(&pending.id, &answers))
        };
        result?;
        self.pending.remove_form(form);
        Ok(())
    }

    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError> {
        let handle = self.handle()?;
        let messages = self.block_on(handle.messages(session.as_str()))?;
        Ok(filediffs(messages))
    }

    fn find_files(&mut self, query: &str) -> Result<Vec<String>, HarnessError> {
        let handle = self.handle()?;
        self.block_on(dsh_find_files(&handle, query))
    }

    fn forget_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        let handle = self.handle()?;
        handle.forget_session(session.as_str());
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
        Err(HarnessError::Unsupported("mcp_servers"))
    }

    fn add_mcp(&mut self, _config: McpConfig) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("add_mcp"))
    }

    fn connect_mcp(&mut self, _name: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("connect_mcp"))
    }

    fn disconnect_mcp(&mut self, _name: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("disconnect_mcp"))
    }

    fn remove_mcp(&mut self, _name: &str) -> Result<(), HarnessError> {
        Err(HarnessError::Unsupported("remove_mcp"))
    }

    fn events(&self) -> Receiver<HarnessEvent> {
        self.rx.clone()
    }
}

/// The RPC that stops one session's work: a subagent through its own
/// interruption endpoint, a chat through the turn cancel. Split out so the
/// routing is testable without a live host.
fn interrupt_call(is_child: bool, session_id: &str) -> (&'static str, serde_json::Value) {
    if is_child {
        (
            "subagents/interruptByUser",
            json!({ "childSessionId": session_id }),
        )
    } else {
        (
            "session/cancel",
            json!({ "request": { "sessionId": session_id } }),
        )
    }
}

/// Whether a failed `session/cancel` means "this id is a subagent". dsh raises
/// `session/agent-busy` (reason: subagent routing) for an owned child and
/// `session/not-found` for one that is not attached as a plain agent; both are
/// the cue to retry through `subagents/interruptByUser`. A genuine
/// `session/not-found` for a deleted chat retries too and fails again, which
/// costs one extra call and reports the same error.
fn is_subagent_refusal(err: &HarnessError) -> bool {
    let text = err.to_string();
    text.contains("(session/agent-busy)") || text.contains("(session/not-found)")
}

impl Drop for DshHarness {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DshHarness, archive_request, dsh_turn_observation, filediffs, interrupt_call,
        is_subagent_refusal, translate_event,
    };
    use crate::dsh::{DshHandle, MessageAcc};
    use crate::harness::{
        FormField, FormFieldKind, FormRequest, Harness, HarnessConfig, HarnessError, HarnessEvent,
        HarnessReattach, HealthState, HistoryMessage, HistoryPart, ManagedChildIdentity,
        MessageRole, MessageSnapshot, PartPayload, PermissionDecision, PermissionRequest,
        SessionId, TurnObservation, TurnObservationRequest,
    };
    use crate::oc::StoredMessage;
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    fn history_message(
        id: &str,
        role: MessageRole,
        text: &str,
        completed_ms: Option<i64>,
    ) -> HistoryMessage {
        HistoryMessage {
            message: MessageSnapshot {
                id: id.into(),
                session: SessionId::new("s1"),
                role,
                created_ms: 1,
                completed_ms,
                provider: None,
                model: None,
                variant: None,
                error: None,
                tokens: None,
                cost_micros: None,
            },
            parts: vec![HistoryPart {
                id: format!("{id}:part"),
                payload: PartPayload::Text(text.into()),
            }],
        }
    }

    fn request() -> TurnObservationRequest {
        TurnObservationRequest::new(vec!["original prompt".into()])
    }

    fn permission() -> PermissionRequest {
        PermissionRequest {
            id: "p1".into(),
            session: SessionId::new("s1"),
            action: "bash".into(),
            resources: vec!["ls".into()],
            message: None,
            diff: None,
        }
    }

    fn question() -> FormRequest {
        FormRequest {
            id: "f1".into(),
            session: SessionId::new("s1"),
            title: "Proceed?".into(),
            fields: vec![FormField {
                id: "choice".into(),
                title: "Pick".into(),
                kind: FormFieldKind::Text,
                required: true,
                options: Vec::new(),
            }],
        }
    }

    #[test]
    fn a_missing_executable_reports_a_typed_start_failure() {
        let mut harness = DshHarness::new(HarnessConfig::new("warp-agent-missing-dsh"));
        assert!(matches!(
            harness.start().unwrap_err(),
            HarnessError::Failed(_)
        ));
        assert_eq!(harness.health().state, HealthState::Unavailable);
        harness.stop().expect("a failed start still stops");
    }

    /// A subagent's Stop must not send the parent's cancel: the host refuses
    /// `session/cancel` on a child, and the child would keep working.
    #[test]
    fn a_subagent_stop_uses_its_own_endpoint_and_a_chat_keeps_the_cancel() {
        let (method, args) = interrupt_call(true, "child-1");
        assert_eq!(method, "subagents/interruptByUser");
        assert_eq!(args.get("childSessionId"), Some(&json!("child-1")));
        assert!(args.get("request").is_none(), "a child takes the bare id");

        let (method, args) = interrupt_call(false, "session-root");
        assert_eq!(method, "session/cancel");
        assert_eq!(
            args.pointer("/request/sessionId"),
            Some(&json!("session-root"))
        );
    }

    /// Stop must still reach a subagent whose parent the list never named. dsh
    /// refuses a child addressed as a plain session with exactly these codes,
    /// and the reply is what turns "session not found" into the child endpoint
    /// instead of a visible failure while the child keeps working.
    #[test]
    fn a_refused_cancel_is_recognised_as_a_subagent() {
        let busy = HarnessError::Failed(
            "dsh session/cancel: session \"c\" is owned by subagent routing (session/agent-busy)"
                .into(),
        );
        assert!(is_subagent_refusal(&busy));

        let missing = HarnessError::Failed(
            "dsh session/cancel: session \"c\" not found (not attached) (session/not-found)".into(),
        );
        assert!(is_subagent_refusal(&missing));

        // a real failure is not retried as a subagent
        let other = HarnessError::Failed("dsh session/cancel: boom (gateway/internal)".into());
        assert!(!is_subagent_refusal(&other));
    }

    #[test]
    fn deleting_a_chat_asks_dsh_to_stop_its_running_work() {
        let request = archive_request("session-1");
        assert_eq!(
            request.pointer("/request/sessionId"),
            Some(&json!("session-1"))
        );
        assert_eq!(request.pointer("/request/stopActivity"), Some(&json!(true)));
    }

    #[test]
    fn dsh_approval_and_question_waterfalls_translate() {
        let permission = translate_event(&json!({
            "type": "permission.v2.asked",
            "properties": {
                "id": "evt-1",
                "sessionID": "ses-1",
                "action": "bash",
                "resources": ["run ls"],
            },
        }))
        .expect("an approval request translates");
        assert!(matches!(
            permission,
            HarnessEvent::PermissionAsked { request }
                if request.id == "evt-1"
                    && request.session == SessionId::new("ses-1")
                    && request.resources == ["run ls"]
        ));

        let question = translate_event(&json!({
            "type": "question.asked",
            "properties": {
                "id": "evt-2",
                "sessionID": "ses-1",
                "questions": [{
                    "question": "Pick",
                    "header": "Pick",
                    "multiSelect": true,
                    "options": [{ "label": "a", "description": "" }],
                }],
            },
        }))
        .expect("a question translates");
        assert!(matches!(
            question,
            HarnessEvent::QuestionAsked { request }
                if request.id == "evt-2" && request.fields.len() == 1
                    && request.fields[0].kind == FormFieldKind::Multiselect
        ));

        let replied = translate_event(&json!({
            "type": "permission.v2.replied",
            "properties": { "id": "evt-1" },
        }))
        .expect("a permission reply translates");
        assert!(matches!(
            replied,
            HarnessEvent::PermissionReplied {
                decision: PermissionDecision::Once,
                ..
            }
        ));
    }

    #[test]
    fn dsh_error_text_survives_the_translation() {
        let error = translate_event(&json!({
            "type": "session.error",
            "properties": {
                "sessionID": "ses-1",
                "error": { "name": "provider", "message": "the model refused the turn" },
            },
        }))
        .expect("an error translates");
        assert!(matches!(
            error,
            HarnessEvent::Error { message, .. } if message == "the model refused the turn"
        ));
    }

    #[test]
    fn dsh_hunks_become_a_filediff() {
        let messages = vec![StoredMessage {
            id: "msg-1".into(),
            role: "assistant".into(),
            created_ms: 1,
            info: json!({}),
            parts: vec![json!({
                "type": "tool",
                "state": {
                    "metadata": {
                        "diffs": [{
                            "path": "src/main.rs",
                            "oldText": "old line",
                            "newText": "new line",
                        }],
                    },
                },
            })],
        }];
        let diffs = filediffs(messages);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "src/main.rs");
        assert!(diffs[0].patch.contains("-old line"));
        assert!(diffs[0].patch.contains("+new line"));
    }

    #[test]
    fn dsh_message_and_part_frames_translate() {
        let message = translate_event(&json!({
            "type": "message.updated",
            "properties": {
                "sessionID": "ses-1",
                "info": {
                    "id": "msg-1",
                    "sessionID": "ses-1",
                    "role": "assistant",
                    "time": { "created": 1 },
                },
            },
        }))
        .expect("a message translates");
        assert!(matches!(
            message,
            HarnessEvent::MessageSnapshot { message } if message.role == MessageRole::Assistant
        ));

        let part = translate_event(&json!({
            "type": "message.part.updated",
            "properties": {
                "sessionID": "ses-1",
                "part": {
                    "id": "part-1",
                    "sessionID": "ses-1",
                    "messageID": "msg-1",
                    "type": "text",
                    "text": "hello from dsh",
                },
            },
        }))
        .expect("a part translates");
        assert!(matches!(
            part,
            HarnessEvent::PartSnapshot { part }
                if part.payload == PartPayload::Text("hello from dsh".into())
        ));
    }

    #[test]
    fn dsh_observation_requires_follow_completion_and_pending_asks_win() {
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message("a1", MessageRole::Assistant, "the answer", None),
        ];
        // A followed turn with turn/end is terminal even though dsh stored
        // messages carry no completed_ms.
        assert_eq!(
            dsh_turn_observation(
                &history,
                &request(),
                false,
                Some(true),
                Some(true),
                vec![],
                vec![]
            ),
            TurnObservation::Completed {
                result: "the answer".into(),
                cursor: Some("a1".into())
            }
        );
        // Active evidence or a pending ask beats terminal narration.
        assert_eq!(
            dsh_turn_observation(
                &history,
                &request(),
                true,
                Some(false),
                Some(true),
                vec![],
                vec![]
            ),
            TurnObservation::Active {
                cursor: Some("a1".into())
            }
        );
        assert_eq!(
            dsh_turn_observation(
                &history,
                &request(),
                false,
                Some(false),
                Some(true),
                vec![permission()],
                vec![question()]
            ),
            TurnObservation::Waiting {
                permissions: vec![permission()],
                questions: vec![question()],
                cursor: Some("a1".into())
            }
        );
    }

    #[test]
    fn dsh_observation_without_follow_proof_is_indeterminate() {
        let history = vec![history_message(
            "u1",
            MessageRole::User,
            "original prompt",
            None,
        )];
        // No turn/end marker: ask state is unknown, so idle narration must not
        // become a continuation.
        assert!(matches!(
            dsh_turn_observation(
                &history,
                &request(),
                false,
                Some(false),
                Some(false),
                vec![],
                vec![]
            ),
            TurnObservation::Indeterminate { ref reason } if reason.contains("ask")
        ));
        // Without a completed/quiet full transcript, prompt absence is not
        // proof for NeverAccepted.
        let empty = Vec::new();
        assert!(matches!(
            dsh_turn_observation(
                &empty,
                &request(),
                false,
                Some(true),
                Some(false),
                vec![],
                vec![]
            ),
            TurnObservation::Indeterminate { .. }
        ));
        assert_eq!(
            dsh_turn_observation(
                &empty,
                &request(),
                false,
                Some(true),
                Some(true),
                vec![],
                vec![]
            ),
            TurnObservation::NeverAccepted
        );
    }

    fn dsh_session_message(session: &str, id: &str, role: &str, text: &str) -> MessageAcc {
        MessageAcc {
            id: id.into(),
            role: role.into(),
            created_ms: 1,
            info: json!({
                "id": id,
                "sessionID": session,
                "role": role,
                "time": { "created": 1 },
            }),
            parts: vec![json!({
                "id": format!("{id}:part"),
                "sessionID": session,
                "messageID": id,
                "type": "text",
                "text": text,
            })],
            part_at: HashMap::new(),
        }
    }

    struct FakeDshList {
        url: String,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDshList {
        fn start() -> Self {
            Self::start_with_connect(true)
        }

        fn start_with_connect(accept_connect: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("fake dsh listener");
            listener.set_nonblocking(true).expect("nonblocking");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Accepted sockets may inherit the listener's
                            // nonblocking mode (and the first read can race
                            // the client's send on Windows). Read the complete
                            // request headers blocking instead of answering an
                            // empty/partial request with the wrong route.
                            let _ = stream.set_nonblocking(false);
                            let mut buffer = [0u8; 4096];
                            let mut request = String::new();
                            loop {
                                match stream.read(&mut buffer) {
                                    Ok(0) => break,
                                    Ok(read) => {
                                        request.push_str(&String::from_utf8_lossy(&buffer[..read]));
                                        if request.contains("\r\n\r\n") {
                                            break;
                                        }
                                    }
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::WouldBlock =>
                                    {
                                        std::thread::sleep(Duration::from_millis(1));
                                    }
                                    Err(_) => break,
                                }
                            }
                            let path = request
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            if path.starts_with("/connect") {
                                if accept_connect {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 200 OK\r\nSet-Cookie: dsh-auth-test=1; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                                    );
                                } else {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                }
                                let _ = stream.flush();
                                continue;
                            }
                            let body = json!({
                                "result": {
                                    "ok": true,
                                    "value": {
                                        "items": [
                                            {"sessionId": "s1", "title": "Chat", "running": false},
                                            {"sessionId": "s2", "title": "Done", "running": false},
                                        ]
                                    }
                                }
                            })
                            .to_string();
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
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
            }
        }
    }

    impl Drop for FakeDshList {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn dsh_harness_observation_reads_followed_state_and_in_memory_asks() {
        let server = FakeDshList::start();
        let (tx, _rx) = async_channel::unbounded();
        let handle = DshHandle::new(&server.url, "token", tx);
        handle.mark_archived_seeded();
        handle.seed_session_for_test(
            "s1",
            vec![dsh_session_message("s1", "u1", "user", "original prompt")],
            false,
            true,
        );
        handle.seed_session_for_test(
            "s2",
            vec![
                dsh_session_message("s2", "u2", "user", "original prompt"),
                dsh_session_message("s2", "a2", "assistant", "done"),
            ],
            true,
            true,
        );
        let mut harness = DshHarness::new(HarnessConfig::new("fake"));
        harness.handle = Some(handle);
        let request = TurnObservationRequest::new(vec!["original prompt".into()]);
        let s1 = SessionId::new("s1");

        // An open turn with no known pending ask cannot prove ask-absence, so
        // the followed idle-looking transcript must not become a continuation.
        let unknown = harness
            .observe_turn(&s1, &request)
            .expect("followed state observation");
        assert!(
            matches!(unknown, TurnObservation::Indeterminate { ref reason } if reason.contains("ask")),
            "open turn ask state must be indeterminate, got {unknown:?}"
        );

        harness.pending.observe(&HarnessEvent::PermissionAsked {
            request: PermissionRequest {
                id: "p-obs".into(),
                session: s1.clone(),
                action: "bash".into(),
                resources: vec!["ls".into()],
                message: None,
                diff: None,
            },
        });
        let waiting = harness
            .observe_turn(&s1, &request)
            .expect("pending-ask observation");
        assert!(
            matches!(
                waiting,
                TurnObservation::Waiting { ref permissions, .. }
                    if permissions.len() == 1 && permissions[0].id == "p-obs"
            ),
            "in-memory pending asks must be read after follow, got {waiting:?}"
        );

        let completed = harness
            .observe_turn(&SessionId::new("s2"), &request)
            .expect("completed observation");
        assert_eq!(
            completed,
            TurnObservation::Completed {
                result: "done".into(),
                cursor: Some("a2".into())
            }
        );
    }

    #[test]
    fn dsh_reattach_uses_the_stored_endpoint_and_token_without_spawning() {
        let server = FakeDshList::start();
        let attachment = HarnessReattach {
            base_url: server.url.clone(),
            token: Some("dsh-launch-secret".into()),
            identity: ManagedChildIdentity {
                pid: 0,
                start_time: 0,
                argv: Vec::new(),
                executable: None,
                cwd: None,
            },
        };
        let mut harness = DshHarness::new(HarnessConfig {
            executable: "warp-agent-missing-dsh".into(),
            directory: None,
            reattach: Some(attachment.clone()),
        });
        harness
            .start()
            .expect("adopted dsh attaches with the stored launch token, never a new process");
        assert_eq!(
            harness.managed_child().map(|child| child.identity),
            Some(attachment.identity)
        );
        harness.stop().expect("adopted dsh stops");
    }

    #[test]
    fn dsh_reattach_rejects_a_wrong_launch_token_without_spawning() {
        let server = FakeDshList::start_with_connect(false);
        let attachment = HarnessReattach {
            base_url: server.url.clone(),
            token: Some("dsh-wrong-launch-secret".into()),
            identity: ManagedChildIdentity {
                pid: 0,
                start_time: 0,
                argv: Vec::new(),
                executable: None,
                cwd: None,
            },
        };
        let mut harness = DshHarness::new(HarnessConfig {
            executable: "warp-agent-missing-dsh".into(),
            directory: None,
            reattach: Some(attachment),
        });
        let error = harness
            .start()
            .expect_err("a rejected token must not attach or spawn");
        let text = format!("{error:?} {error}");
        assert!(
            text.to_ascii_lowercase().contains("endpoint/auth"),
            "the failure names endpoint/auth verification: {text}"
        );
        assert!(
            !text.contains("dsh-wrong-launch-secret"),
            "the launch credential never appears in the error"
        );
        assert!(harness.managed_child().is_none());
    }
}
