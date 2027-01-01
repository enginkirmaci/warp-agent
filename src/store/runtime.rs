//! The protocol-4 runtime client seam for the Store.
//!
//! Production startup attaches the CLI-owned runtime before the window opens
//! and constructs the Store over this client. Commands go through the client
//! adapter (`ClientSender`); runtime events arrive on the client lane and are
//! applied here (or pumped by the app). There is no in-process runtime or
//! older transport behind this module.

use super::*;
use crate::client::{
    ClientError, ClientEvent, ClientRuntime, ClientSender, ClientState, RunPrompt,
    RunPromptAttachment,
};
use crate::harness::HarnessId;
use serde_json::{Value, json};

/// The per-chat knobs a forwarded `new-chat` gui-call carries. Grouped so the
/// store methods stay under the argument-count lint and the fields move
/// together through the seed path.
#[derive(Clone, Debug, Default)]
pub struct DoorModel {
    pub model: Option<String>,
    pub harness: Option<HarnessId>,
    pub variant: Option<String>,
}

/// One top-level row from the runtime status snapshot after external,
/// disabled-harness and subagent rows have been filtered out.
struct StatusSession {
    id: String,
    title: String,
    running: bool,
    updated_ms: i64,
    created_ms: i64,
}

/// How often one unconfirmed prompt is asked about before the person is told.
const MAX_PROMPT_RESENDS: u8 = 3;

/// The clock a message the person just sent is stamped with, until the
/// transcript brings the server's own.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// A submission key no other launch can mint: process ids and counters both
/// repeat, and a repeated key makes the runtime answer with the old run.
pub(super) fn idempotency_key(prefix: &str, sequence: usize) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{}-{nanos}-{sequence}", std::process::id())
}

/// The workspace a forwarded GUI command names: `general` (or empty) is the
/// built-in Tasks workspace; anything else must exist on disk.
fn resolve_gui_workspace(workspace: &str) -> Result<String, String> {
    if workspace.is_empty() || workspace == "general" {
        return Ok(crate::paths::AppPaths::general_workspace_path()
            .to_string_lossy()
            .into_owned());
    }
    let normalized = super::normalize_dir(workspace);
    if !std::path::Path::new(&normalized).exists() {
        return Err(format!("folder does not exist: {normalized}"));
    }
    Ok(normalized)
}

/// `(command, skill)` slash routing resolved for one `run-prompt`.
type SlashRouting = (Option<(String, String)>, Option<(String, String)>);

impl Store {
    /// Construct the production store over an attached protocol-4 runtime.
    ///
    /// No in-process runtime, harness, door or listener exists in this mode.
    /// The runtime's `settings`/`status`/`models`/`asks` snapshots initialize
    /// the store; UI presentation state (`ui.json`) is the only file the
    /// store may write.
    pub fn new_runtime(
        cx: &mut App,
        sender: ClientSender,
        runtime: ClientRuntime,
        flow_sender: crate::flow::FlowSender,
    ) -> Entity<Self> {
        let entity = Self::build(cx, flow_sender);
        entity.update(cx, |store, cx| {
            store.runtime_ensure = Some(std::sync::Arc::new(|| {
                warpui_kit_platform::agent::ensure_started_within(
                    &warp_agent_core::paths::AppPaths::config_dir(),
                    &warpui_kit_platform::registry::file(),
                    std::time::Duration::from_secs(15),
                )
                .map_err(|error| error.to_string())
            }));
            store.client = Some(sender.clone());
            store.client_runtime = Some(runtime);
            store.bootstrap_runtime(cx);
            // A foreground drain task for request replies, mirroring the
            // attach-drain loop (the 1 Hz tick is the backstop).
            cx.spawn(async move |store, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(50))
                        .await;
                    let alive = store
                        .update(cx, |store, cx| {
                            store.drain_runtime(cx);
                            store.client_runtime.is_some()
                        })
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                }
            })
            .detach();
            // restored presentation workspaces probe their repository so the
            // sidebar can nest existing worktree chats once the probe answers
            let folders: Vec<String> = store
                .workspaces
                .iter()
                .map(|workspace| workspace.folder_path().to_string())
                .collect();
            for folder in folders {
                store.probe_repository(&folder);
            }
        });
        entity
    }

    fn spawn_reply(
        _cx: &mut Context<Self>,
        sender: ClientSender,
        tx: async_channel::Sender<RuntimeOutcome>,
        tag: RuntimeOutcomeTag,
        make: impl FnOnce(ClientSender) -> crate::client::ClientReply + Send + 'static,
    ) {
        // Await the reply on a dedicated worker, never on the GPUI thread or a
        // GPUI background task: the adapter wakes it from its own OS thread,
        // and the Store drains the outcome lane on its UI pump/tick.
        let _ = std::thread::Builder::new()
            .name("runtime-reply".into())
            .spawn(move || {
                let result = make(sender).recv_blocking();
                let outcome = match tag {
                    RuntimeOutcomeTag::Prompt { prompt } => {
                        RuntimeOutcome::Prompt { prompt, result }
                    }
                    RuntimeOutcomeTag::Settings => RuntimeOutcome::Settings { result },
                    RuntimeOutcomeTag::AskReply { kind, id, is_auto } => RuntimeOutcome::AskReply {
                        kind,
                        id,
                        is_auto,
                        result,
                    },
                    RuntimeOutcomeTag::Cancelled { run, session } => RuntimeOutcome::Cancelled {
                        run,
                        session,
                        result,
                    },
                    RuntimeOutcomeTag::Interrupted { session } => {
                        RuntimeOutcome::Interrupted { session, result }
                    }
                };
                let _ = tx.send_blocking(outcome);
            });
    }

    /// Run one protocol-4 harness/catalog/control call on a worker thread and
    /// hand its answer to the store's outcome lane. The closure may make more
    /// than one request (the command catalog asks for commands and skills).
    pub(super) fn spawn_call(
        sender: ClientSender,
        tx: async_channel::Sender<RuntimeOutcome>,
        call: RuntimeCall,
        make: impl FnOnce(ClientSender) -> Result<Value, ClientError> + Send + 'static,
    ) {
        let _ = std::thread::Builder::new()
            .name("runtime-call".into())
            .spawn(move || {
                let result = make(sender);
                let _ = tx.send_blocking(RuntimeOutcome::Call { call, result });
            });
    }

    fn request_settings(&mut self, cx: &mut Context<Self>, set: bool) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        let tx = self.runtime_tx.clone();
        let settings = set.then(|| self.settings.clone());
        Self::spawn_reply(cx, sender, tx, RuntimeOutcomeTag::Settings, move |sender| {
            if let Some(settings) = settings {
                sender.settings_set(serde_json::to_value(settings).unwrap_or_else(|_| json!({})))
            } else {
                sender.settings()
            }
        });
    }

    pub(super) fn runtime_refresh_models(&mut self, harness: HarnessId) {
        let Some(sender) = self.client.clone() else {
            self.models_refreshing = None;
            return;
        };
        let tx = self.runtime_tx.clone();
        let harness_name = harness.as_str().to_string();
        let _ = std::thread::Builder::new()
            .name("runtime-models".into())
            .spawn(move || {
                let result = sender.models(Some(&harness_name), true).recv_blocking();
                let outcome = match result {
                    Ok(value) => RuntimeOutcome::Models {
                        result: Ok(value),
                        initial: false,
                    },
                    Err(error) => RuntimeOutcome::Models {
                        result: Err(error),
                        initial: false,
                    },
                };
                let _ = tx.send_blocking(outcome);
                // The Chat defaults refresh control re-reads both catalogs:
                // model/variant rows and the selected harness's agent presets.
                // The protocol exposes the presets through the harness
                // namespace; keep them paired with the same refresh.
                let result = sender
                    .harness_call_with_timeout(
                        "agents",
                        json!({"harness": harness_name}),
                        crate::client::CATALOG_CALL_TIMEOUT,
                    )
                    .recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Agents {
                    result,
                    initial: false,
                });
            });
    }

    fn bootstrap_runtime(&mut self, cx: &mut Context<Self>) {
        self.request_runtime_snapshots(cx);
    }

    /// Fetch the fast state bundle on one worker in deterministic order:
    /// settings then status (external ownership known before filtering),
    /// subscribe before the asks/runs fetches, runs last. Live Push/Ask events
    /// are buffered until this bundle is applied, then replayed in order.
    ///
    /// The models and agents catalogues are not part of the bundle: once the
    /// fast state is applied, [`Self::request_runtime_catalogs`] fetches them
    /// on an independent worker. A cold or failing opencode v1 catalogue
    /// therefore cannot delay or cascade into subscribe/status/asks/runs.
    pub(super) fn request_runtime_snapshots(&mut self, _cx: &mut Context<Self>) {
        let Some(sender) = self.client.clone() else {
            self.runtime_reconciling = false;
            return;
        };
        self.runtime_reconciling = true;
        let tx = self.runtime_tx.clone();
        let _ = std::thread::Builder::new()
            .name("runtime-snapshots".into())
            .spawn(move || {
                // Status first so external ownership is known before live
                // pushes; subscribe before the asks/runs fetches so a run
                // completing during reconciliation is not lost. Live pushes
                // are buffered by the Store until this bundle is applied and
                // then replayed.
                let settings = sender.settings().recv_blocking();
                let status = sender.status().recv_blocking();
                let subscribe = sender
                    .subscribe("gui", crate::client::SubscriptionFilter::default())
                    .recv_blocking();
                let asks = sender.asks().recv_blocking();
                let runs = sender.runs(Some(100)).recv_blocking();
                let snapshots = RuntimeSnapshots {
                    subscribe,
                    settings,
                    status,
                    asks,
                    runs,
                };
                let _ = tx.send_blocking(RuntimeOutcome::Snapshots { snapshots });
            });
    }

    /// Fetch the two catalogues that can wait on a cold harness start on their
    /// own worker, once the fast state bundle is in. Each answer is a separate
    /// outcome, so the model list and the agent presets are applied as soon as
    /// they arrive and a failure of one cannot strand the other or the status,
    /// ask and run snapshots.
    fn request_runtime_catalogs(&mut self) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        let tx = self.runtime_tx.clone();
        // Probes wait for this pair to answer so an attach is deterministic;
        // each answer is still applied on its own outcome.
        self.runtime_catalogs_in_flight = true;
        self.runtime_catalogs_models = false;
        self.runtime_catalogs_agents = false;
        // The agent picker reads the selected harness's presets; the runtime
        // owns them, so ask with the default harness from the settings
        // snapshot that was just applied.
        let default_harness = self.settings.default_harness_id().as_str().to_string();
        let _ = std::thread::Builder::new()
            .name("runtime-catalogs".into())
            .spawn(move || {
                let models = sender.models(None, false).recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Models {
                    result: models,
                    initial: true,
                });
                let agents = sender
                    .harness_call_with_timeout(
                        "agents",
                        json!({"harness": default_harness}),
                        crate::client::CATALOG_CALL_TIMEOUT,
                    )
                    .recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Agents {
                    result: agents,
                    initial: true,
                });
            });
    }

    /// Save all settings through the runtime (`settings-set`).
    pub fn save_settings(&mut self, cx: &mut Context<Self>) {
        self.request_settings(cx, true);
    }

    /// Test seam: replace the headless-host ensure used on unexpected loss.
    pub fn set_runtime_ensure(&mut self, ensure: RuntimeEnsure) {
        self.runtime_ensure = Some(ensure);
    }

    /// Drain one-shot runtime request results (also called by the 1 Hz tick).
    pub fn drain_runtime(&mut self, cx: &mut Context<Self>) {
        while let Ok(outcome) = self.runtime_rx.try_recv() {
            self.on_runtime_outcome(outcome, cx);
        }
    }

    /// Test seam: the initial snapshot bundle has been applied (or failed and
    /// been surfaced), so a probe can seed its own state deterministically.
    #[doc(hidden)]
    pub fn probe_runtime_settled(&self) -> bool {
        !self.runtime_reconciling
    }

    /// Test seam: the durable run id the last runs snapshot mapped to a
    /// session, so a probe can assert that snapshot landed independently of a
    /// slow catalogue.
    #[doc(hidden)]
    pub fn probe_runtime_run_for(&self, session_id: &str) -> Option<String> {
        self.runtime_session_runs.get(session_id).cloned()
    }

    /// Test seam: the independent initial catalogue fetch (models and agents)
    /// has answered and been applied, so an attach can be asserted
    /// deterministically without racing the cold-start calls.
    #[doc(hidden)]
    pub fn probe_runtime_catalogs_settled(&self) -> bool {
        !self.runtime_catalogs_in_flight
            && self.runtime_catalogs_models
            && self.runtime_catalogs_agents
    }

    /// Record one initial catalogue answer. A person's explicit refresh
    /// (`initial == false`) says nothing about whether the attach bundle has
    /// settled yet, so it never opens that gate.
    fn runtime_catalog_settled(&mut self, models: bool, initial: bool) {
        if !initial || !self.runtime_catalogs_in_flight {
            return;
        }
        if models {
            self.runtime_catalogs_models = true;
        } else {
            self.runtime_catalogs_agents = true;
        }
        if self.runtime_catalogs_models && self.runtime_catalogs_agents {
            self.runtime_catalogs_in_flight = false;
        }
    }

    /// Test seam: the durable run id the last `run-prompt` answer mapped to a
    /// tile, so a probe can wait for that admission before pushing the
    /// run-state that binds the tile's session.
    #[doc(hidden)]
    pub fn probe_runtime_tile_run(&self, tile_key: &str) -> Option<String> {
        self.runtime_latest_run_by_tile.get(tile_key).cloned()
    }

    pub(super) fn runtime_fail(&mut self, detail: impl Into<String>, cx: &mut Context<Self>) {
        let detail = detail.into();
        // Every user-visible runtime failure must leave a line in the shared
        // ~/.warp/logs/warpagent-*.log: the alert alone is invisible to
        // support once the window is gone.
        tracing::warn!("Warp Agent runtime: {detail}");
        self.last_runtime_error = Some(detail.clone());
        self.announce(&format!("Warp Agent runtime: {detail}"), true, cx);
    }

    fn runtime_apply_settings_result(
        &mut self,
        result: Result<Value, ClientError>,
        cx: &mut Context<Self>,
    ) {
        match result.and_then(|value| {
            serde_json::from_value::<crate::settings::AppSettings>(
                value.get("settings").cloned().unwrap_or(value),
            )
            .map_err(|error| ClientError::Protocol(format!("settings snapshot: {error}")))
        }) {
            Ok(settings) => {
                self.settings = settings;
                if self.mcp_names.is_empty() {
                    // no server was told anything yet: the names' arrival is
                    // what asserts the switch
                    self.mcp_master_applied = self.settings.mcp_disabled;
                }
                self.apply_settings_presentation(cx);
                self.fonts = theme::active_tokens();
                self.accent = theme::accent_colors();
                self.repaint(cx);
            }
            Err(error) => self.runtime_fail(format!("settings failed: {error}"), cx),
        }
    }

    fn on_runtime_outcome(&mut self, outcome: RuntimeOutcome, cx: &mut Context<Self>) {
        match outcome {
            RuntimeOutcome::Prompt { prompt, result } => match result {
                Ok(value) => {
                    let tile_key = prompt.tile_key.clone();
                    let bound_on_send = prompt.session.is_some();
                    let run = value
                        .get("run")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    // A re-asked prompt can already be over: its run-state went
                    // to the lost connection, so the answer stands in for it.
                    let over = prompt.resends > 0
                        && value
                            .get("state")
                            .and_then(Value::as_str)
                            .is_some_and(|state| {
                                matches!(
                                    state,
                                    "completed" | "failed" | "interrupted" | "cancelled"
                                )
                            });
                    if over && value.get("session").is_some_and(Value::is_string) {
                        self.prompt_in_flight.remove(&tile_key);
                        self.runtime_tile_runs.insert(run.clone(), tile_key);
                        self.runtime_on_run_state(&value, cx);
                        self.runtime_refresh_open_transcripts();
                        return;
                    }
                    if run.is_empty() {
                        if bound_on_send
                            || self
                                .tile_by_key(&tile_key)
                                .is_some_and(|tile| tile.session_id.is_some())
                        {
                            self.prompt_in_flight.remove(&tile_key);
                        }
                        return;
                    }
                    if self.runtime_superseded_runs.contains(&run) {
                        // A newer prompt already replaced this run on the tile:
                        // ignore its late admission ack rather than reviving
                        // the old run as the tile's latest.
                        return;
                    }
                    let entry = self.runtime_runs.entry(run.clone()).or_default();
                    let known_session = entry.session.clone();
                    let known_workspace = entry.workspace.clone();
                    entry.tile_key = tile_key.clone();
                    self.runtime_latest_run_by_tile
                        .insert(tile_key.clone(), run.clone());
                    self.runtime_tile_runs.insert(run.clone(), tile_key.clone());
                    let tile_has_session = self
                        .tile_by_key(&tile_key)
                        .is_some_and(|tile| tile.session_id.is_some());
                    if let Some(session) = known_session {
                        self.prompt_in_flight.remove(&tile_key);
                        self.pending_draft_runs.remove(&run);
                        self.runtime_session_runs.insert(session.clone(), run);
                        if !tile_has_session {
                            let harness = self
                                .tile_by_key(&tile_key)
                                .map(|tile| tile.harness.clone())
                                .or_else(|| self.ui.harness_by_session.get(&session).cloned())
                                .unwrap_or_else(|| self.settings.default_harness_id());
                            if let Some(tile) = self.tile_by_key_mut(&tile_key) {
                                tile.session_id = Some(session.clone());
                            }
                            // The prompt's draft may have been closed while its
                            // run was being accepted: never bind the session to
                            // a tile key that is no longer in the grid.
                            if self.tile_by_key(&tile_key).is_some() {
                                self.tile_by_session
                                    .insert(session.clone(), tile_key.clone());
                            }
                            self.ui
                                .harness_by_session
                                .insert(session.clone(), harness.clone());
                            if let Some(path) = known_workspace.clone() {
                                self.workspace_by_session
                                    .insert(session.clone(), path.clone());
                                self.runtime_session_workspace
                                    .insert(session.clone(), path.clone());
                            }
                            self.runtime_register_session(
                                &session,
                                &harness,
                                known_workspace.as_deref(),
                                cx,
                            );
                            self.remember_session_composer(&session);
                        }
                    } else if bound_on_send || tile_has_session {
                        // A bound prompt needs no session discovery; a draft
                        // whose run-state already named its session does not
                        // either. Anything else waits for run-state below.
                        self.prompt_in_flight.remove(&tile_key);
                    } else if self.tile_by_key(&tile_key).is_none() {
                        // The draft tile closed while its prompt was accepted.
                        self.prompt_in_flight.remove(&tile_key);
                    } else {
                        let reply_terminal = value
                            .get("state")
                            .and_then(Value::as_str)
                            .is_some_and(|state| {
                                matches!(
                                    state,
                                    "completed" | "failed" | "interrupted" | "cancelled"
                                )
                            });
                        if reply_terminal || self.runtime_seen_runs.contains(&run) {
                            // The run ended before it ever named a session: no
                            // run-state will bind this draft later, so roll
                            // back instead of leaving the tile gated forever.
                            self.prompt_in_flight.remove(&tile_key);
                            self.handle_rejected_prompt(
                                prompt,
                                "the run ended before a chat session was created".into(),
                                cx,
                            );
                            return;
                        }
                        // Accepted and still running without a session yet:
                        // keep the refusal metadata by run id so a terminal
                        // run-state that never names a session can roll back.
                        self.pending_draft_runs.insert(run, prompt);
                    }
                }
                // The connection ended or stopped answering with the prompt on
                // the wire: the runtime may have accepted it, so this is not a
                // refusal.
                Err(error @ (ClientError::Disconnected(_) | ClientError::Timeout)) => {
                    self.hold_unconfirmed_prompt(prompt, error, cx)
                }
                Err(error) => self.handle_rejected_prompt(prompt, error.to_string(), cx),
            },
            RuntimeOutcome::Settings { result } => self.runtime_apply_settings_result(result, cx),
            RuntimeOutcome::Models { result, initial } => match result {
                Ok(value) => {
                    self.runtime_apply_models(&value, initial, cx);
                    self.runtime_catalog_settled(true, initial);
                }
                Err(error) => {
                    self.runtime_fail(format!("models failed: {error}"), cx);
                    self.runtime_catalog_settled(true, initial);
                }
            },
            RuntimeOutcome::Agents { result, initial } => match result {
                Ok(value) => {
                    self.runtime_apply_agents(&value, initial, cx);
                    self.runtime_catalog_settled(false, initial);
                }
                Err(error) => {
                    self.runtime_fail(format!("agents failed: {error}"), cx);
                    self.runtime_catalog_settled(false, initial);
                }
            },
            RuntimeOutcome::AskReply {
                kind,
                id,
                is_auto,
                result,
            } => match result {
                Ok(_) => match kind {
                    "permission" => {
                        let label = self
                            .find_permission(&id)
                            .and_then(|card| card.in_flight_result())
                            .unwrap_or("answered");
                        self.resolve_permission(&id, label.into(), is_auto);
                    }
                    _ => self.resolve_question(&id, "answered"),
                },
                Err(error) => self.runtime_ask_reply_failed(kind, &id, &error.to_string(), cx),
            },
            RuntimeOutcome::Cancelled {
                run,
                session,
                result,
            } => match result {
                Err(error) => {
                    if let Some(session_id) = session.as_deref() {
                        self.user_stopped_by_session.remove(session_id);
                        self.quiet_stop_by_session.remove(session_id);
                    }
                    self.runtime_fail(format!("cancel {run} failed: {error}"), cx);
                }
                Ok(value) => {
                    let cancelled = value
                        .get("cancelled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if !cancelled {
                        // The durable run was already terminal: cancel was a
                        // no-op. If the chat still looks busy (a late Busy or
                        // an aborted turn that kept running on the server),
                        // stop it through the harness interrupt instead of
                        // leaving Stop permanently dead.
                        let still_current = session.as_deref().is_some_and(|session_id| {
                            self.runtime_session_runs
                                .get(session_id)
                                .map(String::as_str)
                                == Some(run.as_str())
                        });
                        match session.as_deref() {
                            Some(session_id) if still_current && self.is_busy(session_id) => {
                                self.runtime_interrupt_session(session_id, cx);
                            }
                            Some(session_id) => {
                                self.user_stopped_by_session.remove(session_id);
                                self.quiet_stop_by_session.remove(session_id);
                            }
                            None => {}
                        }
                    }
                }
            },
            RuntimeOutcome::Interrupted { session, result } => match result {
                Ok(_) => {
                    // A raw harness interrupt is the fallback for a busy
                    // session with no cancelable durable run. The server may
                    // already be idle, so no `session.idle` or run terminal
                    // frame is guaranteed to follow; clear the local running
                    // state and turn bookkeeping ourselves.
                    self.set_running(Some(&session), false);
                    self.turn_start_by_session.remove(&session);
                    self.user_stopped_by_session.remove(&session);
                    self.quiet_stop_by_session.remove(&session);
                    self.stopped_note_by_session.remove(&session);
                    if let Some(tile_key) =
                        self.tile_for_session(&session).map(|tile| tile.key.clone())
                    {
                        self.tile_note_remove(&tile_key, super::notes::STEP_NOTE, cx);
                    }
                }
                Err(error) => {
                    self.user_stopped_by_session.remove(&session);
                    self.quiet_stop_by_session.remove(&session);
                    self.runtime_fail(format!("stop {session} failed: {error}"), cx);
                }
            },
            RuntimeOutcome::Transcript { session_id, result } => match result {
                Ok(value) => {
                    let path = self
                        .workspace_by_session
                        .get(&session_id)
                        .cloned()
                        .or_else(|| self.selected_workspace.clone())
                        .unwrap_or_default();
                    self.runtimes
                        .entry(path.clone())
                        .or_insert(WorkspaceRuntime {
                            stream_status: crate::oc::StreamStatus::Connected,
                            healthy: None,
                        });
                    let messages = runtime_history_messages(&value, &session_id);
                    self.runtime_opening_sessions.remove(&session_id);
                    let notes = self
                        .runtime_recovered_notes
                        .remove(&session_id)
                        .unwrap_or_default();
                    self.on_ui_event(
                        UiEvent::MessagesLoaded {
                            ws_key: path,
                            session_id: session_id.clone(),
                            result: Ok(messages),
                        },
                        cx,
                    );
                    for note in notes {
                        if let Some(tile_key) = self.tile_by_session.get(&session_id).cloned() {
                            self.tile_note(&tile_key, &note.text, note.failed, cx);
                            if let Some(run) = note.run.as_deref() {
                                // The queued recovered note reached its chat's
                                // tile: only now is the run durably handled.
                                self.persist_handled_run(run);
                            }
                        }
                    }
                }
                Err(error) => {
                    self.runtime_opening_sessions.remove(&session_id);
                    self.revealed_external_sessions.remove(&session_id);
                    self.runtime_fail(format!("chat open failed: {error}"), cx);
                }
            },
            RuntimeOutcome::TranscriptRefresh { session_id, result } => match result {
                Ok(value) => {
                    let messages = runtime_history_messages(&value, &session_id);
                    if let Some(key) = self.tile_for_session(&session_id).map(|t| t.key.clone()) {
                        let changed = self
                            .with_tile(&key, |tile, store, _| tile.catch_up(&messages, store))
                            .unwrap_or(false);
                        if changed {
                            self.mark_stream_dirty(key, cx);
                        }
                    }
                }
                // The chat keeps what it shows; opening it again reads it anew.
                Err(error) => tracing::warn!("transcript refresh failed: {error}"),
            },
            RuntimeOutcome::WorkspaceChatsDeleted {
                path,
                deleted,
                failed,
            } => {
                for session in &deleted {
                    self.forget_session(session, cx);
                }
                if let Some((_, error)) = failed.first() {
                    for (session, _) in &failed {
                        self.removing_sessions.remove(session);
                    }
                    self.announce(
                        &format!(
                            "{} of the chats in {path} could not be deleted, so the folder stays: {error}",
                            failed.len()
                        ),
                        true,
                        cx,
                    );
                    self.request_runtime_snapshots(cx);
                }
                self.save_state();
                self.repaint(cx);
            }
            RuntimeOutcome::Deleted { session_id, result } => match result {
                Ok(_) => {
                    self.forget_session(&session_id, cx);
                    self.save_state();
                    self.repaint(cx);
                }
                Err(error) => self.runtime_fail(format!("delete failed: {error}"), cx),
            },
            RuntimeOutcome::RunDetail {
                run,
                session,
                state,
                fallback_error,
                result,
            } => {
                self.runtime_recovered_runs.insert(run.clone());
                let quiet_cancel = state == "cancelled"
                    && (self.quiet_stop_by_session.contains(&session)
                        || self.user_stopped_by_session.contains(&session)
                        || self.steer_requested_by_session.contains(&session));
                if quiet_cancel {
                    self.runtime_seen_runs.insert(run.clone());
                    self.persist_handled_run(&run);
                } else {
                    let detail = result.unwrap_or_else(|_| {
                        if fallback_error.is_empty() {
                            json!({})
                        } else {
                            json!({"error": fallback_error})
                        }
                    });
                    let text = runtime_recovered_note(&run, &state, &detail);
                    let failed = matches!(state.as_str(), "failed" | "interrupted" | "cancelled");
                    let delivered =
                        self.runtime_recovered_note(&session, &text, failed, Some(&run), cx);
                    // Only a note applied to an open tile makes the run durably
                    // handled. A queued closed-chat note persists when its
                    // transcript loads, so quitting before then recovers it again.
                    if delivered {
                        self.persist_handled_run(&run);
                    }
                }
            }
            RuntimeOutcome::Snapshots { snapshots } => {
                if let Err(error) = snapshots.subscribe {
                    self.runtime_fail(format!("subscribe failed: {error}"), cx);
                }
                self.runtime_apply_settings_result(snapshots.settings, cx);
                match snapshots.status {
                    Ok(value) => self.runtime_apply_status(&value, cx),
                    Err(error) => self.runtime_fail(format!("status failed: {error}"), cx),
                }
                match snapshots.asks {
                    Ok(value) => self.runtime_apply_asks_snapshot(&value, cx),
                    Err(error) => self.runtime_fail(format!("asks failed: {error}"), cx),
                }
                match snapshots.runs {
                    Ok(value) => self.runtime_apply_runs_snapshot(&value, cx),
                    Err(error) => self.runtime_fail(format!("runs failed: {error}"), cx),
                }
                self.runtime_reconciling = false;
                let pending = std::mem::take(&mut self.runtime_pending_events);
                self.runtime_replaying_pushes = true;
                for event in pending {
                    match event {
                        RuntimeBufferedEvent::Push(frame) => {
                            self.runtime_on_push(&frame, cx);
                        }
                        RuntimeBufferedEvent::Ask { action, frame } => {
                            self.runtime_on_ask(&action, &frame, cx);
                        }
                    }
                }
                self.runtime_replaying_pushes = false;
                // The catalogues are independent of the fast state and of each
                // other: fetch them now, off this path, and apply each answer
                // as its own outcome.
                self.request_runtime_catalogs();
                self.confirm_held_prompts(cx);
                // What streamed while nobody listened is only in the
                // harness's transcript.
                if std::mem::take(&mut self.runtime_refresh_due) {
                    self.runtime_refresh_open_transcripts();
                }
            }
            RuntimeOutcome::UiEvent(event) => self.on_ui_event(event, cx),
            RuntimeOutcome::PromptOptimize {
                tile_key,
                token,
                outcome,
            } => self.on_prompt_optimize_outcome(&tile_key, token, outcome, cx),
            RuntimeOutcome::PromptTemplateLoaded {
                id,
                content,
                customized,
            } => {
                self.prompt_template_loaded = Some(prompt_template_worker::PromptTemplateLoaded {
                    id,
                    content,
                    customized,
                });
                self.repaint(cx);
            }
            RuntimeOutcome::PromptTemplateFailed { error } => {
                self.announce(&error, true, cx);
            }
            RuntimeOutcome::Call { call, result } => self.on_runtime_call(call, result, cx),
            RuntimeOutcome::Ensure { result } => {
                self.runtime_ensuring = false;
                match result {
                    Ok(()) => {
                        if !self.runtime_attached
                            && !self.runtime_intentional_shutdown
                            && let Some(sender) = self.client.clone()
                        {
                            sender.reconnect();
                        }
                    }
                    Err(error) => {
                        self.runtime_fail(format!("reconnect ensure failed: {error}"), cx);
                    }
                }
            }
        }
    }

    /// Keeps a prompt whose answer never came. Giving the text back would
    /// invite a second turn of a prompt the runtime may already be running;
    /// asking again with the same idempotency key returns the one durable run.
    fn hold_unconfirmed_prompt(
        &mut self,
        prompt: PendingPrompt,
        error: ClientError,
        cx: &mut Context<Self>,
    ) {
        if prompt.resends >= MAX_PROMPT_RESENDS {
            self.handle_rejected_prompt(
                prompt,
                format!("{error}; check the chat before sending it again, it may have started"),
                cx,
            );
            return;
        }
        tracing::warn!("prompt admission is unconfirmed ({error}); asking again by its key");
        if prompt.session.is_none() {
            self.prompt_in_flight.insert(prompt.tile_key.clone());
        }
        self.unconfirmed_prompts.push(prompt);
        if self.runtime_attached && !self.runtime_reconciling {
            self.confirm_held_prompts(cx);
        }
    }

    /// Asks the attached runtime about every held prompt, by the key it was
    /// first sent with.
    fn confirm_held_prompts(&mut self, cx: &mut Context<Self>) {
        if self.unconfirmed_prompts.is_empty() {
            return;
        }
        let Some(sender) = self.client.clone() else {
            return;
        };
        for mut prompt in std::mem::take(&mut self.unconfirmed_prompts) {
            prompt.resends += 1;
            if prompt.session.is_none() {
                self.prompt_in_flight.insert(prompt.tile_key.clone());
            }
            let request = prompt.request.clone();
            Self::spawn_reply(
                cx,
                sender.clone(),
                self.runtime_tx.clone(),
                RuntimeOutcomeTag::Prompt { prompt },
                move |sender| sender.run_prompt(request),
            );
        }
    }

    /// Rolls back the optimistic half of a rejected `run-prompt`. A concurrent
    /// busy refusal keeps the message by parking it back in the queue; any
    /// other refusal gives the text and attachments back to the composer when
    /// the tile is still open and leaves one error note on that tile.
    fn handle_rejected_prompt(
        &mut self,
        prompt: PendingPrompt,
        error: String,
        cx: &mut Context<Self>,
    ) {
        let PendingPrompt {
            tile_key,
            session,
            user_key,
            payload,
            prior_payload,
            prior_turn_start,
            from_queue,
            previous_run,
            steer,
            request: _,
            resends: _,
        } = prompt;
        // The dispatch did not replace the older run: its terminal frame must
        // still be honoured, or a refused prompt can leave the queue parked.
        if let Some(previous) = previous_run.as_deref() {
            self.runtime_superseded_runs.remove(previous);
        }
        // The runtime refuses a follow-up while it still owns a running turn.
        // That refusal is not a lost message and not the end of the original
        // turn: its spinner, Stop button, retry payload and turn start stay.
        let busy = error.to_ascii_lowercase().contains("already running");
        // The optimistic user bubble is not in the server's transcript.
        if let Some(user_key) = user_key
            && let Some(tile) = self.tile_by_key_mut(&tile_key)
        {
            tile.items.retain(|item| {
                !matches!(item.as_ref(), ChatItem::UserMessage { key, .. } if *key == user_key)
            });
        }
        if busy && let Some(session_id) = session {
            // Restore what this optimistic dispatch replaced on the still-
            // running original turn, then park the refused prompt in the
            // production queue. A drained entry goes back to the front so
            // prompt order survives a concurrent turn boundary.
            match prior_payload {
                Some(prior) => {
                    self.last_prompt_by_session
                        .insert(session_id.clone(), prior);
                }
                None => {
                    self.last_prompt_by_session.remove(&session_id);
                }
            }
            if let Some(prior_start) = prior_turn_start {
                self.turn_start_by_session
                    .insert(session_id.clone(), prior_start);
            }
            if steer {
                // Keep the explicit-drain intent for the retried prompt.
                self.steer_requested_by_session.insert(session_id.clone());
            }
            self.prompt_in_flight.remove(&tile_key);
            self.enqueue_prompt(
                &tile_key,
                &session_id,
                payload.text,
                payload.attachments,
                from_queue,
            );
            if previous_run
                .as_deref()
                .is_some_and(|previous| self.run_is_terminal(previous))
            {
                // The older run had already settled while its terminal frame
                // was suppressed as superseded. It will not report again, so
                // close the optimistic running state and drain the re-queued
                // prompt now (the stale busy row heals on the next submit).
                self.user_stopped_by_session.remove(&session_id);
                self.quiet_stop_by_session.remove(&session_id);
                self.set_running(Some(&session_id), false);
                let steer_now = self.steer_requested_by_session.remove(&session_id);
                if steer_now {
                    self.resume_user_queue(&session_id, cx);
                } else {
                    self.try_drain_queue(&session_id, cx);
                }
            }
            self.repaint(cx);
            return;
        }
        // Any other refusal is this attempt's failure alone: clear the
        // optimistic run state and retry payload it installed.
        if let Some(session_id) = session.as_deref() {
            self.last_prompt_by_session.remove(session_id);
            self.turn_start_by_session.remove(session_id);
            self.set_running(Some(session_id), false);
        }
        self.prompt_in_flight.remove(&tile_key);
        // Any other refusal: put the unsent message back in the composer
        // instead of dropping it with the retracted bubble.
        let tile_open = if let Some(tile) = self.tile_by_key_mut(&tile_key) {
            if !payload.text.trim().is_empty() {
                // Text typed since the send stays, after the returned message.
                tile.input = if tile.input.trim().is_empty() {
                    payload.text.clone()
                } else {
                    format!("{}\n\n{}", payload.text, tile.input)
                };
                tile.history_index = 0;
                tile.reset_history();
            }
            for attachment in &payload.attachments {
                if !tile
                    .attachments
                    .iter()
                    .any(|known| known.key == attachment.key)
                {
                    tile.attachments.push(attachment.clone());
                }
            }
            true
        } else {
            false
        };
        if !tile_open && let Some(session_id) = session.as_deref() {
            // The chat was closed while its prompt was in flight: keep the
            // text as its saved draft so reopening restores the composer.
            let empty = self
                .ui
                .drafts
                .get(session_id)
                .is_none_or(|draft| draft.trim().is_empty());
            if empty {
                self.ui
                    .drafts
                    .insert(session_id.to_string(), payload.text.clone());
                self.ui.save();
            }
        }
        self.last_runtime_error = Some(error.clone());
        if tile_open {
            tracing::warn!("prompt was not accepted: {error}");
            self.tile_note(
                &tile_key,
                &format!("Prompt was not accepted: {error}"),
                true,
                cx,
            );
        } else {
            self.runtime_fail(error, cx);
        }
        self.repaint(cx);
    }

    /// Whether a durable run is known to have reached a terminal state in this
    /// GUI process (live run-state frame or the runs snapshot).
    pub(super) fn run_is_terminal(&self, run: &str) -> bool {
        self.runtime_runs
            .get(run)
            .is_some_and(|entry| entry.terminal)
            || self.runtime_seen_runs.contains(run)
    }

    /// Fetch the runs snapshot after (re)attach and recover visible terminal
    /// results / active run mappings without resending prompts. Runs arrive
    /// newest-first: the first occurrence of a session owns its latest run.
    fn runtime_apply_runs_snapshot(&mut self, value: &Value, _cx: &mut Context<Self>) {
        let Some(runs) = value.get("runs").and_then(Value::as_array) else {
            return;
        };
        let mut seen_sessions: HashSet<String> = HashSet::new();
        for run in runs {
            if run.get("background").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(id) = run.get("run").and_then(Value::as_str) else {
                continue;
            };
            let session = run
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !session.is_empty() && self.runtime_external_sessions.contains(&session) {
                continue;
            }
            let state = run
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let terminal = matches!(
                state.as_str(),
                "completed" | "failed" | "interrupted" | "cancelled"
            );
            let entry = self.runtime_runs.entry(id.to_string()).or_default();
            entry.terminal = terminal;
            if !session.is_empty() {
                entry.session = Some(session.clone());
            }
            if !session.is_empty() && seen_sessions.insert(session.clone()) {
                self.runtime_session_runs
                    .insert(session.clone(), id.to_string());
                if let Some(tile_key) = self.tile_by_session.get(&session).cloned() {
                    self.runtime_latest_run_by_tile
                        .insert(tile_key.clone(), id.to_string());
                    self.runtime_tile_runs.insert(id.to_string(), tile_key);
                }
                // A recovered/reattached turn may never have delivered its
                // Busy frame to this GUI process; the durable run itself is
                // authoritative for showing Running/Stop and allowing Steer.
                if !terminal {
                    self.set_running(Some(&session), true);
                }
            }
            let quiet_cancel = state == "cancelled"
                && !session.is_empty()
                && (self.quiet_stop_by_session.contains(&session)
                    || self.user_stopped_by_session.contains(&session)
                    || self.steer_requested_by_session.contains(&session));
            if quiet_cancel {
                // The person stopped this turn from this GUI; a stale
                // cancelled run recovered during a reconnect is not an error
                // worth a red "Recovered run" banner.
                self.runtime_seen_runs.insert(id.to_string());
                self.persist_handled_run(id);
            }
            if terminal
                && !quiet_cancel
                && !session.is_empty()
                && !self.runtime_seen_runs.contains(id)
                && !self.runtime_recovered_runs.contains(id)
                && self.client.is_some()
            {
                let visible = self.tile_by_session.contains_key(&session)
                    || self.workspace_visible_session(&session);
                if visible && let Some(sender) = self.client.clone() {
                    let fallback_error = run
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let run_id = id.to_string();
                    let session = session.clone();
                    let state = state.clone();
                    let tx = self.runtime_tx.clone();
                    self.runtime_seen_runs.insert(run_id.clone());
                    self.runtime_recovered_runs.insert(run_id.clone());
                    let _ = std::thread::Builder::new()
                        .name("runtime-run-detail".into())
                        .spawn(move || {
                            let result = sender.run(&run_id).recv_blocking();
                            let _ = tx.send_blocking(RuntimeOutcome::RunDetail {
                                run: run_id,
                                session,
                                state,
                                fallback_error,
                                result,
                            });
                        });
                }
            }
        }
    }

    fn workspace_visible_session(&self, session: &str) -> bool {
        self.workspaces.iter().any(|workspace| {
            workspace.state.sessions.iter().any(|id| id == session)
                || workspace.state.open_sessions.iter().any(|id| id == session)
        })
    }

    fn workspace_open_session(&self, session: &str) -> bool {
        self.workspaces
            .iter()
            .any(|workspace| workspace.state.open_sessions.iter().any(|id| id == session))
    }

    /// Adds a recovered terminal note to its open tile or queues it for a
    /// closed-but-visible chat. Returns true only when the note was applied
    /// directly to an open tile; a queued note returns false and its run is
    /// persisted as handled when the transcript outcome delivers it.
    fn runtime_recovered_note(
        &mut self,
        session: &str,
        text: &str,
        failed: bool,
        run: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(tile_key) = self.tile_by_session.get(session).cloned() {
            let exists = self.tile_by_key(&tile_key).is_some_and(|tile| {
                tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text: existing, .. }
                        if existing == text)
                })
            });
            if !exists {
                self.tile_note(&tile_key, text, failed, cx);
            }
            self.runtime_recovered_notes.remove(session);
            return true;
        }
        if self.workspace_visible_session(session) {
            // Closed but visible chat: keep the recovered note until its tile is
            // opened; an already-saved open chat is fetched right away.
            self.runtime_recovered_notes
                .entry(session.to_string())
                .or_default()
                .push(RecoveredNote {
                    text: text.to_string(),
                    failed,
                    run: run.map(str::to_string),
                });
            if self.workspace_open_session(session) {
                self.runtime_open_session(session, cx);
            }
        } else {
            let _ = self.runtime_recovered_notes.remove(session);
        }
        false
    }

    /// After an intentional stop the window never starts a host, but it does
    /// watch for the next one. The adapter keeps retrying once asked; the
    /// pause lets the stopping host finish going away.
    fn runtime_wait_for_next_host(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |store, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            let _ = store.update(cx, |store, _| {
                if !store.runtime_attached
                    && let Some(sender) = store.client.clone()
                {
                    sender.reconnect();
                }
            });
        })
        .detach();
    }

    fn runtime_maybe_ensure(&mut self, _cx: &mut Context<Self>) {
        if self.runtime_intentional_shutdown
            || self.runtime_ensuring
            || self.runtime_ensure_attempts >= 3
        {
            return;
        }
        let Some(ensure) = self.runtime_ensure.clone() else {
            return;
        };
        self.runtime_ensuring = true;
        self.runtime_ensure_attempts += 1;
        let tx = self.runtime_tx.clone();
        let _ = std::thread::Builder::new()
            .name("runtime-ensure".into())
            .spawn(move || {
                let result = ensure();
                let _ = tx.send_blocking(RuntimeOutcome::Ensure { result });
            });
    }

    /// After unexpected loss and reattach: request a fresh serialized snapshot
    /// bundle (status first, subscribe before slow fetches, runs last); the
    /// adapter does not auto-resubscribe on a new connection.
    fn runtime_on_push(&mut self, frame: &Value, cx: &mut Context<Self>) {
        if frame.get("event").and_then(Value::as_str) == Some("run-state") {
            self.runtime_on_run_state(frame, cx);
        } else if frame.get("event").and_then(Value::as_str) == Some("harness-event") {
            self.runtime_apply_harness_frame(frame, cx);
        } else if frame.get("event").and_then(Value::as_str) == Some("status") {
            let data = frame.get("data").cloned().unwrap_or_else(|| frame.clone());
            self.runtime_apply_status(&data, cx);
        } else if frame.get("event").and_then(Value::as_str) == Some("subscribe-overflow") {
            self.runtime_schedule_resync(cx);
        }
    }

    /// The door dropped pushes this client was too slow for: read the whole
    /// state again. One pass a second answers any number of overflows.
    fn runtime_schedule_resync(&mut self, cx: &mut Context<Self>) {
        if self.runtime_resync_scheduled {
            return;
        }
        self.runtime_resync_scheduled = true;
        tracing::warn!("runtime event stream overflowed; re-reading the runtime state");
        cx.spawn(async move |store, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let _ = store.update(cx, |store, cx| {
                store.runtime_resync_scheduled = false;
                if store.runtime_attached {
                    store.runtime_refresh_due = true;
                    store.request_runtime_snapshots(cx);
                }
            });
        })
        .detach();
    }

    /// Re-reads the transcript of every open chat; the tile folds in what it
    /// missed.
    fn runtime_refresh_open_transcripts(&mut self) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        let wanted: Vec<(String, Value)> = self
            .open_tiles
            .iter()
            .filter(|tile| !tile.background)
            .filter_map(|tile| tile.session_id.clone())
            .map(|session| {
                let params = json!({
                    "harness": self.session_harness(&session).as_str(),
                    "session": session,
                    "workspace": self.workspace_by_session.get(&session),
                });
                (session, params)
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        let tx = self.runtime_tx.clone();
        let _ = std::thread::Builder::new()
            .name("runtime-transcripts".into())
            .spawn(move || {
                for (session_id, params) in wanted {
                    let result = sender.harness_call("transcript", params).recv_blocking();
                    let _ =
                        tx.send_blocking(RuntimeOutcome::TranscriptRefresh { session_id, result });
                }
            });
    }

    fn runtime_on_reattached(&mut self, cx: &mut Context<Self>) {
        self.runtime_intentional_shutdown = false;
        self.runtime_ensure_attempts = 0;
        self.runtime_ensuring = false;
        self.runtime_refresh_due = true;
        // Pending prompt workers from the old connection cannot be trusted to
        // answer on this one; a fresh connection starts with no stale gate.
        self.prompt_in_flight.clear();
        self.pending_draft_runs.clear();
        self.request_runtime_snapshots(cx);
    }

    /// Drops the chat rows a just-disabled harness owned. The runtime will
    /// still report those session records, so the status filter drops them;
    /// doing it at the toggle keeps the sidebar honest before the next push.
    pub(super) fn prune_disabled_harness_chats(
        &mut self,
        harness: &HarnessId,
        cx: &mut Context<Self>,
    ) {
        let mut disabled: HashSet<String> = self
            .ui
            .harness_by_session
            .iter()
            .filter(|(_, mapped)| *mapped == harness)
            .map(|(session, _)| session.clone())
            .collect();
        for workspace in &self.workspaces {
            for session in &workspace.state.sessions {
                if self.session_harness(session) == *harness {
                    disabled.insert(session.clone());
                }
            }
        }
        if disabled.is_empty() {
            return;
        }
        let tile_keys: Vec<String> = self
            .tile_by_session
            .iter()
            .filter(|(session, _)| disabled.contains(*session))
            .map(|(_, key)| key.clone())
            .collect();
        for key in tile_keys {
            self.detach_tile(&key, cx);
        }
        for id in &disabled {
            self.workspace_by_session.remove(id);
            self.runtime_session_workspace.remove(id);
            self.title_by_session.remove(id);
            self.ui.harness_by_session.remove(id);
            self.runtime_set_subagent_listing(id, None, 0);
            self.subagent_by_session.remove(id);
            self.running_by_session.remove(id);
            self.turn_start_by_session.remove(id);
            self.user_stopped_by_session.remove(id);
            self.quiet_stop_by_session.remove(id);
            self.stopped_note_by_session.remove(id);
            self.drop_pending(std::slice::from_ref(id));
            self.drop_retries(std::slice::from_ref(id));
            for workspace in &mut self.workspaces {
                workspace.state.sessions.retain(|session| session != id);
                workspace.chats.retain(|chat| chat.id != *id);
            }
        }
        self.sessions.retain(|chat| !disabled.contains(&chat.id));
        self.sync_run_rows();
        self.refresh_tile_agents();
        self.save_state();
        self.repaint(cx);
    }

    /// Keeps the listed-children map in step with the status snapshot: a
    /// child is filed under one parent, never in two lists, and a row that is
    /// no longer a child disappears from every list.
    fn runtime_set_subagent_listing(
        &mut self,
        session_id: &str,
        parent_id: Option<&str>,
        updated_ms: i64,
    ) {
        self.subagent_chats.remove(session_id);
        for children in self.subagent_chats.values_mut() {
            children.retain(|child| child.session_id != session_id);
        }
        if let Some(parent_id) = parent_id {
            let children = self
                .subagent_chats
                .entry(parent_id.to_string())
                .or_default();
            children.push(SubagentChat {
                session_id: session_id.to_string(),
                parent_session_id: parent_id.to_string(),
                updated_ms,
            });
            children.sort_by_key(|child| std::cmp::Reverse(child.updated_ms));
        }
        self.subagent_chats
            .retain(|_, children| !children.is_empty());
    }

    #[allow(clippy::type_complexity)]
    fn runtime_apply_status(&mut self, value: &Value, cx: &mut Context<Self>) {
        if let Some(harnesses) = value.get("harnesses").and_then(Value::as_array) {
            self.runtime_harnesses.clear();
            for harness in harnesses {
                let Some(id) = harness.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let state = harness
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("stopped")
                    .to_string();
                self.runtime_harnesses
                    .insert(HarnessId::new(id), RuntimeHarness { state });
            }
        }
        let Some(workspaces) = value.get("workspaces").and_then(Value::as_array) else {
            return;
        };
        let mut active_sessions: HashSet<String> = HashSet::new();
        let mut changes: Vec<(String, Vec<StatusSession>, bool)> = Vec::new();
        for workspace in workspaces {
            let Some(path) = workspace.get("path").and_then(Value::as_str) else {
                continue;
            };
            let connected = workspace
                .get("connected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut rows: Vec<StatusSession> = Vec::new();
            for session in workspace
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                // External clients (Flow) are never shown as GUI chats.
                if session.get("ownership").and_then(Value::as_str) == Some("external") {
                    if let Some(id) = session.get("id").and_then(Value::as_str) {
                        self.runtime_external_sessions.insert(id.to_string());
                        if let Some(title) = session.get("title").and_then(Value::as_str) {
                            self.title_by_session
                                .insert(id.to_string(), title.to_string());
                        }
                        // A session explicitly revealed as a debug tile keeps
                        // its metadata fresh and survives status pruning,
                        // without joining the sidebar's `rows`/`chats`.
                        if self.revealed_external_sessions.contains(id) {
                            let harness = session
                                .get("harness")
                                .and_then(Value::as_str)
                                .map(HarnessId::new)
                                .unwrap_or_else(|| self.settings.default_harness_id());
                            let title = session
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("New chat")
                                .to_string();
                            active_sessions.insert(id.to_string());
                            self.workspace_by_session
                                .insert(id.to_string(), path.to_string());
                            self.runtime_session_workspace
                                .insert(id.to_string(), path.to_string());
                            self.title_by_session.insert(id.to_string(), title);
                            self.ui.harness_by_session.insert(id.to_string(), harness);
                        }
                    }
                    continue;
                }
                let Some(id) = session.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if self.removing_sessions.contains(id) {
                    continue;
                }
                // The host's word on ownership: a session of ours is an
                // ordinary chat however it was opened.
                self.runtime_external_sessions.remove(id);
                self.revealed_external_sessions.remove(id);
                let harness = session
                    .get("harness")
                    .and_then(Value::as_str)
                    .map(HarnessId::new)
                    .unwrap_or_else(|| self.settings.default_harness_id());
                // A chat whose harness is disabled can never be listed or
                // resumed: the runtime would still report its record, so the
                // GUI drops it here rather than growing a ghost sidebar row.
                if !self.harness_enabled(&harness) {
                    self.ui.harness_by_session.remove(id);
                    self.title_by_session.remove(id);
                    continue;
                }
                let title = session
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("New chat")
                    .to_string();
                let running = session
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let parent = session
                    .get("parent")
                    .and_then(Value::as_str)
                    .filter(|parent| !parent.is_empty() && *parent != id)
                    .map(str::to_string);
                let origin_subagent =
                    session.get("origin").and_then(Value::as_str) == Some("subagent");
                let updated_ms = session
                    .get("updated_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                self.runtime_origin_sessions.insert(id.to_string());
                active_sessions.insert(id.to_string());
                self.workspace_by_session
                    .insert(id.to_string(), path.to_string());
                self.runtime_session_workspace
                    .insert(id.to_string(), path.to_string());
                self.title_by_session.insert(id.to_string(), title.clone());
                self.ui
                    .harness_by_session
                    .insert(id.to_string(), harness.clone());
                if parent.is_some() || origin_subagent {
                    // A subagent is never a sidebar chat: file it under its
                    // parent for the Agents tree and keep it out of the list.
                    self.track_session_parent(
                        Some(id),
                        parent.as_deref(),
                        true,
                        origin_subagent.then_some("subagent"),
                        origin_subagent.then_some("subagent"),
                    );
                    self.runtime_set_subagent_listing(id, parent.as_deref(), updated_ms);
                    continue;
                }
                self.track_session_parent(Some(id), None, true, None, None);
                self.runtime_set_subagent_listing(id, None, updated_ms);
                rows.push(StatusSession {
                    id: id.to_string(),
                    title,
                    running,
                    updated_ms,
                    created_ms: session
                        .get("created_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                });
            }
            if self.ui.removed_workspaces.iter().any(|gone| gone == path) {
                if rows.is_empty() {
                    continue;
                }
                // a chat turned up in it (another client, or a delete that
                // failed): a folder with work in it is never hidden
                self.ui.removed_workspaces.retain(|gone| gone != path);
            }
            changes.push((path.to_string(), rows, connected));
        }
        let mut changed = false;
        for (path, rows, connected) in changes {
            // The runtime reports whether a harness is running for this
            // workspace: it is this workspace's live runtime fact, never a
            // GUI-owned server process.
            if connected {
                self.runtimes.insert(
                    path.clone(),
                    WorkspaceRuntime {
                        stream_status: crate::oc::StreamStatus::Connected,
                        healthy: None,
                    },
                );
                // A replacement managed child can come up after its workspace
                // was reported disconnected (and its failed stream note was
                // written). The fresh connected snapshot is then the recovery
                // signal that settles that note; do not leave a stale red
                // "Event stream is down." over a healthy, working chat.
                self.settle_reconnect_note(&path, cx);
            } else {
                self.runtimes.remove(&path);
            }
            if let Some(ws) = self.workspace_by_path_mut(&path) {
                ws.is_running = connected;
            }
            if !self.workspaces.iter().any(|w| w.folder_path() == path) {
                let state = WorkspaceState {
                    path: path.clone(),
                    ..Default::default()
                };
                self.workspaces
                    .push(WorkspaceItem::new(state, &self.ui.favorites));
                changed = true;
            }
            let previous: HashSet<String> = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == path)
                .map(|w| w.state.sessions.iter().cloned().collect())
                .unwrap_or_default();
            // A rename being typed is the window's own state; the snapshot
            // knows nothing of it.
            let editing: HashMap<String, String> = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == path)
                .into_iter()
                .flat_map(|w| &w.chats)
                .filter(|chat| chat.is_editing)
                .map(|chat| (chat.id.clone(), chat.draft_title.clone()))
                .collect();
            let mut ids = Vec::new();
            let mut chats = Vec::new();
            for row in &rows {
                let id = &row.id;
                // A durable nonterminal run is authoritative proof the chat
                // is working even when the harness status row never saw Busy
                // (recovered/reattached turns, a lost SSE frame, a first send
                // from a draft). Never let a stale running=false status clear
                // it, and show Stop/Steer for it.
                let active_run = self
                    .runtime_session_runs
                    .get(id)
                    .is_some_and(|run| !self.run_is_terminal(run))
                    || self.runtime_runs.iter().any(|(run, entry)| {
                        !entry.terminal
                            && entry.session.as_deref() == Some(id.as_str())
                            && !self.runtime_superseded_runs.contains(run)
                    });
                // A terminal latest run means any later `running` flag is a
                // late/stale Busy with no durable run behind it; let the
                // authoritative `row.running` clear it even when a lost
                // `session.idle` left `turn_start_by_session` populated.
                let latest_run_terminal = self
                    .runtime_session_runs
                    .get(id)
                    .is_some_and(|run| self.run_is_terminal(run));
                if active_run {
                    self.set_running(Some(id), true);
                } else if !self.turn_start_by_session.contains_key(id) || latest_run_terminal {
                    self.set_running(Some(id), row.running);
                }
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
                chats.push(SessionItem {
                    id: id.clone(),
                    title: row.title.clone(),
                    updated_ms: row.updated_ms,
                    created_ms: row.created_ms,
                    is_pinned: self.ui.pins.contains_key(id),
                    is_selected: self
                        .focused_tile
                        .as_deref()
                        .and_then(|key| self.tile_by_key(key))
                        .and_then(|tile| tile.session_id.as_deref())
                        == Some(id.as_str()),
                    is_running: row.running || active_run || self.running_by_session.contains(id),
                    is_editing: editing.contains_key(id),
                    draft_title: editing.get(id).cloned().unwrap_or_default(),
                });
            }
            chats.sort_by_key(super::sidebar::session_recency);
            if let Some(ws) = self.workspace_by_path_mut(&path) {
                if ws.state.sessions != ids || ws.chats.len() != chats.len() {
                    changed = true;
                }
                ws.state.sessions = ids.clone();
                ws.chats = chats.clone();
            }
            let stale: Vec<String> = previous
                .into_iter()
                .filter(|id| !ids.contains(id))
                .filter(|id| !active_sessions.contains(id))
                .collect();
            for id in stale {
                if !active_sessions.contains(&id) {
                    self.workspace_by_session.remove(&id);
                    self.title_by_session.remove(&id);
                    self.ui.harness_by_session.remove(&id);
                    self.runtime_session_workspace.remove(&id);
                    self.runtime_set_subagent_listing(&id, None, 0);
                    self.subagent_by_session.remove(&id);
                }
            }
            if self.selected_workspace.as_deref() == Some(path.as_str()) {
                self.sessions = chats;
                self.update_sidebar_selection();
            }
        }
        // Remove stale runtime-owned sessions from any workspace we no longer
        // saw in the snapshot as well (the runtime snapshot is authoritative).
        let all_known: HashSet<String> = self
            .workspaces
            .iter()
            .flat_map(|w| w.state.sessions.iter().cloned())
            .collect();
        let stale_global: Vec<String> = self
            .workspace_by_session
            .keys()
            .filter(|id| !all_known.contains(*id) && !active_sessions.contains(*id))
            .cloned()
            .collect();
        for id in stale_global {
            self.workspace_by_session.remove(&id);
            self.title_by_session.remove(&id);
            self.ui.harness_by_session.remove(&id);
            self.runtime_session_workspace.remove(&id);
            self.runtime_set_subagent_listing(&id, None, 0);
            self.subagent_by_session.remove(&id);
        }
        // Only workspaces/sessions previously owned by a runtime snapshot are
        // pruned when absent now. Presentation workspaces (General, ui.json,
        // open-workspace) are preserved; their stale runtime-origin rows are
        // still removed unless the session is in flight.
        let snapshot_paths: HashSet<String> = value
            .get("workspaces")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|workspace| workspace.get("path").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        for path in &snapshot_paths {
            self.runtime_origin_workspaces.insert(path.clone());
        }
        let stale_workspaces: Vec<String> = self
            .workspaces
            .iter()
            .map(|workspace| workspace.folder_path().to_string())
            .filter(|path| {
                self.runtime_origin_workspaces.contains(path) && !snapshot_paths.contains(path)
            })
            .collect();
        if !stale_workspaces.is_empty() {
            self.workspaces.retain(|workspace| {
                !stale_workspaces.contains(&workspace.folder_path().to_string())
            });
            self.ui
                .workspaces
                .retain(|workspace| !stale_workspaces.contains(&workspace.path));
            if self
                .selected_workspace
                .as_ref()
                .is_some_and(|selected| stale_workspaces.contains(selected))
            {
                self.selected_workspace = None;
            }
            for path in &stale_workspaces {
                self.runtime_origin_workspaces.remove(path);
                for (id, workspace) in self.workspace_by_session.clone() {
                    if &workspace == path {
                        self.workspace_by_session.remove(&id);
                        self.runtime_session_workspace.remove(&id);
                        self.title_by_session.remove(&id);
                        self.ui.harness_by_session.remove(&id);
                    }
                }
            }
            changed = true;
        }
        // Presentation workspaces absent from the snapshot keep their local
        // identity, but runtime-origin rows not active/in-flight are stale.
        let stale_sessions: Vec<String> = self
            .runtime_origin_sessions
            .iter()
            .filter(|session| {
                !active_sessions.contains(*session)
                    && !self.running_by_session.contains(*session)
                    && !self.turn_start_by_session.contains_key(*session)
            })
            .cloned()
            .collect();
        for session in &stale_sessions {
            self.workspace_by_session.remove(session);
            self.runtime_session_workspace.remove(session);
            self.title_by_session.remove(session);
            self.ui.harness_by_session.remove(session);
            self.runtime_set_subagent_listing(session, None, 0);
            self.subagent_by_session.remove(session);
            for workspace in &mut self.workspaces {
                workspace.state.sessions.retain(|id| id != session);
                workspace.chats.retain(|chat| chat.id != *session);
            }
        }
        let stale_tiles: Vec<String> = self
            .open_tiles
            .iter()
            .filter(|tile| {
                tile.session_id.as_ref().is_some_and(|session| {
                    self.runtime_origin_sessions.contains(session)
                        && !active_sessions.contains(session)
                        && !self.running_by_session.contains(session)
                        && !self.turn_start_by_session.contains_key(session)
                })
            })
            .map(|tile| tile.key.clone())
            .collect();
        for key in stale_tiles {
            if let Some(session) = self
                .tile_by_key(&key)
                .and_then(|tile| tile.session_id.clone())
            {
                self.runtime_origin_sessions.remove(&session);
            }
            self.detach_tile(&key, cx);
            changed = true;
        }
        if self.selected_workspace.is_none() {
            let selected = self
                .ui
                .active_workspace
                .clone()
                .filter(|path| {
                    self.workspaces
                        .iter()
                        .any(|workspace| workspace.folder_path() == path)
                })
                .or_else(|| {
                    self.workspaces
                        .iter()
                        .find(|workspace| workspace.is_general())
                        .map(|workspace| workspace.folder_path().to_string())
                })
                .or_else(|| {
                    self.workspaces
                        .first()
                        .map(|workspace| workspace.folder_path().to_string())
                });
            if let Some(path) = selected {
                self.selected_workspace = Some(path.clone());
                self.sessions = self
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.folder_path() == path)
                    .map(|workspace| workspace.chats.clone())
                    .unwrap_or_default();
                self.update_sidebar_selection();
                changed = true;
            } else {
                self.sessions.clear();
            }
        }
        self.is_server_running = self
            .selected_workspace
            .as_deref()
            .is_some_and(|path| self.runtimes.contains_key(path));
        if let Some(path) = self.selected_workspace.clone()
            && !self.mcp_names.contains_key(&path)
        {
            self.runtime_refresh_mcp_names(&path, cx);
        }
        self.sync_run_rows();
        self.refresh_tile_agents();
        if changed && !self.runtime_reconciling {
            self.save_state();
        }
        self.reconcile_open_sessions(cx);
        // A reconnect or a status snapshot can be the first proof that a
        // session went idle (its idle/terminal frame was lost). Queued prompts
        // for an open, live, not-busy session drain from this authoritative
        // state; a queue parked by an explicit Stop stays parked.
        let mut queued_sessions = Vec::new();
        for entry in &self.queue {
            if !queued_sessions.contains(&entry.session_id) {
                queued_sessions.push(entry.session_id.clone());
            }
        }
        for session in queued_sessions {
            self.try_drain_queue(&session, cx);
        }
        self.repaint(cx);
    }

    /// Apply one models catalogue. `initial` marks the attach/reconnect
    /// catalogue fetch (as opposed to a person's refresh): it installs its
    /// list but must not clear a refresh spinner that began while it was in
    /// flight.
    fn runtime_apply_models(&mut self, value: &Value, initial: bool, cx: &mut Context<Self>) {
        let mut models = Vec::new();
        let mut infos: Vec<ModelInfo> = Vec::new();
        let mut kept: Vec<ModelInfo> = Vec::new();
        let mut variants = HashMap::new();
        let mut limits = HashMap::new();
        for entry in value
            .get("catalog")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(key) = entry.get("key").and_then(Value::as_str) else {
                continue;
            };
            let harness = entry
                .get("harness")
                .and_then(Value::as_str)
                .unwrap_or("opencode");
            if !models.iter().any(|known| known == key) {
                models.push(key.to_string());
            }
            let variant_list: Vec<String> = entry
                .get("variants")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if !variant_list.is_empty() {
                variants.insert(key.to_string(), variant_list.clone());
            }
            let limit = entry
                .get("context_limit")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            limits.insert(key.to_string(), limit);
            infos.push(ModelInfo {
                key: key.to_string(),
                harness: HarnessId::new(harness),
                variants: variant_list,
                context_limit: limit,
            });
        }
        if !initial && !infos.is_empty() {
            // A person's refresh asks one harness; the others keep their lists.
            for known in &self.model_infos {
                if infos.iter().any(|info| info.harness == known.harness) {
                    continue;
                }
                if !models.contains(&known.key) {
                    models.push(known.key.clone());
                }
                if let Some(list) = self.variants_by_model.get(&known.key) {
                    variants
                        .entry(known.key.clone())
                        .or_insert_with(|| list.clone());
                }
                limits
                    .entry(known.key.clone())
                    .or_insert(known.context_limit);
                kept.push(known.clone());
            }
            infos.extend(kept);
        }
        if !models.is_empty() {
            self.models = models;
        }
        if !infos.is_empty() {
            self.model_infos = infos;
            self.variants_by_model = variants;
            self.context_limit_by_model = limits;
            // The catalogue can land after a restored chat's tile (and its
            // transcript) already exists: the picker must pick up the real
            // variant list then, not keep the placeholder it was created with.
            let variants_by_model = self.variants_by_model.clone();
            let context_limits = self.context_limit_by_model.clone();
            let prefer_highest = self.settings.default_variant_highest;
            for tile in &mut self.open_tiles {
                tile.apply_variant_list(&variants_by_model, prefer_highest);
                // The header's context readout reads the catalogue's limit; a
                // restored chat's transcript often lands before this catalogue,
                // so the limit (and the percentage it unlocks) must be re-read
                // here or it stays on `N tok` for the chat's whole life.
                tile.apply_context_limit(&context_limits);
            }
        }
        if !initial {
            self.models_refreshing = None;
        }
        self.repaint(cx);
    }

    fn runtime_ws_key(&self, session: Option<&str>) -> String {
        session
            .and_then(|session| self.runtime_session_workspace.get(session).cloned())
            .or_else(|| session.and_then(|session| self.workspace_by_session.get(session).cloned()))
            .or_else(|| self.selected_workspace.clone())
            .unwrap_or_default()
    }

    fn runtime_register_session(
        &mut self,
        session: &str,
        harness: &HarnessId,
        workspace: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = workspace.map(str::to_string).or_else(|| {
            self.runtime_session_workspace
                .get(session)
                .or_else(|| self.workspace_by_session.get(session))
                .cloned()
        }) else {
            return;
        };
        if !self.workspaces.iter().any(|w| w.folder_path() == path) {
            let state = WorkspaceState {
                path: path.clone(),
                ..Default::default()
            };
            self.workspaces
                .push(WorkspaceItem::new(state, &self.ui.favorites));
        }
        let title = self
            .title_by_session
            .get(session)
            .cloned()
            .unwrap_or_else(|| "New chat".into());
        self.title_by_session
            .insert(session.to_string(), title.clone());
        self.runtime_origin_sessions.insert(session.to_string());
        self.workspace_by_session
            .insert(session.to_string(), path.clone());
        self.runtime_session_workspace
            .insert(session.to_string(), path.clone());
        self.ui
            .harness_by_session
            .insert(session.to_string(), harness.clone());
        let pinned = self.ui.pins.contains_key(session);
        let selected = self
            .focused_tile
            .as_deref()
            .and_then(|key| self.tile_by_key(key))
            .and_then(|tile| tile.session_id.as_deref())
            == Some(session);
        let running = self.running_by_session.contains(session);
        if let Some(ws) = self.workspace_by_path_mut(&path) {
            if !ws.state.sessions.contains(&session.to_string()) {
                ws.state.sessions.insert(0, session.to_string());
            }
            if !ws.chats.iter().any(|chat| chat.id == session) {
                ws.chats.insert(
                    0,
                    SessionItem {
                        id: session.to_string(),
                        title,
                        updated_ms: 0,
                        created_ms: 0,
                        is_pinned: pinned,
                        is_selected: selected,
                        is_running: running,
                        is_editing: false,
                        draft_title: String::new(),
                    },
                );
            }
        }
        if self.selected_workspace.as_deref() == Some(path.as_str()) {
            self.sessions = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == path)
                .map(|w| w.chats.clone())
                .unwrap_or_default();
            self.update_sidebar_selection();
        }
        self.save_state();
        self.repaint(cx);
    }

    fn runtime_on_run_state(&mut self, frame: &Value, cx: &mut Context<Self>) {
        let Some(run) = frame.get("run").and_then(Value::as_str) else {
            return;
        };
        let session = frame.get("session").and_then(Value::as_str);
        let workspace = frame.get("workspace").and_then(Value::as_str);
        // Hidden background runs and external Flow sessions stay out of the
        // GUI chat/run stream (their own surfaces own them).
        if frame.get("background").and_then(Value::as_bool) == Some(true)
            || session.is_some_and(|session| {
                self.runtime_external_sessions.contains(session)
                    && !self.revealed_external_sessions.contains(session)
            })
        {
            return;
        }
        let state = frame.get("state").and_then(Value::as_str).unwrap_or("");
        let quiet_cancel = state == "cancelled"
            && session.is_some_and(|sid| {
                self.quiet_stop_by_session.contains(sid)
                    || self.user_stopped_by_session.contains(sid)
                    || self.steer_requested_by_session.contains(sid)
            });
        if matches!(state, "completed" | "failed" | "interrupted" | "cancelled") {
            let already_handled = self.runtime_seen_runs.contains(run);
            // A recovered detail dispatched from a snapshot owns delivery: the
            // run is persisted only once its note reaches an open tile.
            let recovery_pending = self.runtime_recovered_runs.contains(run);
            self.runtime_seen_runs.insert(run.to_string());
            let mut recovery_note_undelivered = false;
            // A terminal frame that raced snapshot reconciliation was buffered
            // and replayed: surface its result/reason as a recovered note when
            // no live transcript stream was observed for it.
            if self.runtime_replaying_pushes
                && !already_handled
                && !recovery_pending
                && !quiet_cancel
                && let Some(session) = session
            {
                let result = frame.get("result").and_then(Value::as_str).unwrap_or("");
                let error = frame.get("error").and_then(Value::as_str).unwrap_or("");
                if !result.is_empty() || !error.is_empty() {
                    self.runtime_recovered_runs.insert(run.to_string());
                    let detail = json!({"result": result, "error": error});
                    let text = runtime_recovered_note(run, state, &detail);
                    let failed = matches!(state, "failed" | "interrupted" | "cancelled");
                    let delivered =
                        self.runtime_recovered_note(session, &text, failed, Some(run), cx);
                    // A note queued for a closed-but-visible chat (or dropped
                    // because the chat is not visible yet) is persisted only
                    // when its Transcript outcome applies it to a tile.
                    recovery_note_undelivered = !delivered;
                }
            }
            // A terminal frame observed live (or replayed with no pending or
            // undelivered recovered note) is handled now: remember it across
            // GUI relaunches so it never returns as a "Recovered result" note.
            if !already_handled && !recovery_pending && !recovery_note_undelivered {
                self.persist_handled_run(run);
            }
        }
        let terminal = matches!(state, "completed" | "failed" | "interrupted" | "cancelled");
        let session_was_running = session.is_some_and(|sid| self.is_busy(sid));
        if self.runtime_superseded_runs.contains(run) {
            // A newer prompt already replaced this run on the tile. None of
            // its late frames may re-map the session, clear the new prompt's
            // optimistic Running state or drain another queue entry. That it
            // ended is still a fact: forgetting it would leave a run nobody
            // finishes, and every later status would call the chat busy.
            self.runtime_runs
                .entry(run.to_string())
                .or_default()
                .terminal = terminal;
            return;
        }
        {
            let entry = self.runtime_runs.entry(run.to_string()).or_default();
            entry.terminal = terminal;
            if let Some(session) = session {
                entry.session = Some(session.to_string());
                self.runtime_session_runs
                    .insert(session.to_string(), run.to_string());
                if let Some(workspace) = workspace {
                    entry.workspace = Some(workspace.to_string());
                    self.runtime_session_workspace
                        .insert(session.to_string(), workspace.to_string());
                }
            }
        }
        // A reopened chat has a new live tile: prefer it over the tile key a
        // run remembered, which may belong to the closed tile behind it.
        let tile_key = session
            .and_then(|session| self.open_tile_key_for_session(session))
            .or_else(|| self.runtime_tile_runs.get(run).cloned())
            .or_else(|| {
                self.runtime_runs
                    .get(run)
                    .map(|entry| entry.tile_key.clone())
            })
            .filter(|key| !key.is_empty());
        if let Some(tile_key) = tile_key {
            self.runtime_tile_runs
                .insert(run.to_string(), tile_key.clone());
            self.runtime_latest_run_by_tile
                .insert(tile_key.clone(), run.to_string());
            let entry = self.runtime_runs.entry(run.to_string()).or_default();
            entry.tile_key = tile_key.clone();
            if let Some(session) = session {
                entry.session = Some(session.to_string());
                self.runtime_session_runs
                    .insert(session.to_string(), run.to_string());
                if let Some(workspace) = workspace {
                    entry.workspace = Some(workspace.to_string());
                    self.runtime_session_workspace
                        .insert(session.to_string(), workspace.to_string());
                }
                let has_session = self
                    .tile_by_key(&tile_key)
                    .is_some_and(|tile| tile.session_id.is_some());
                if !has_session {
                    let harness = frame
                        .get("harness")
                        .and_then(Value::as_str)
                        .map(HarnessId::new)
                        .unwrap_or_default();
                    let path = workspace
                        .map(str::to_string)
                        .or_else(|| self.runtime_session_workspace.get(session).cloned());
                    if let Some(tile) = self.tile_by_key_mut(&tile_key) {
                        tile.session_id = Some(session.to_string());
                        tile.harness = harness.clone();
                    }
                    // A closed tile stays closed: the late run event must not
                    // resurrect its key as the session's clickable tile.
                    if self.tile_by_key(&tile_key).is_some() {
                        self.tile_by_session
                            .insert(session.to_string(), tile_key.clone());
                    }
                    if let Some(path) = path {
                        self.workspace_by_session
                            .insert(session.to_string(), path.clone());
                        self.runtime_session_workspace
                            .insert(session.to_string(), path);
                    }
                    self.ui
                        .harness_by_session
                        .insert(session.to_string(), harness);
                }
            }
            if let Some(session) = session {
                let harness = frame
                    .get("harness")
                    .and_then(Value::as_str)
                    .map(HarnessId::new)
                    .unwrap_or_else(|| self.settings.default_harness_id());
                self.runtime_register_session(session, &harness, workspace, cx);
                self.remember_session_composer(session);
                // The draft's first prompt now has its session: later Enters
                // queue against it as a normal bound chat.
                self.prompt_in_flight.remove(&tile_key);
                self.pending_draft_runs.remove(run);
            } else if matches!(state, "completed" | "failed" | "interrupted" | "cancelled") {
                // A run can terminate without ever naming a session (failed
                // before session creation, or cancelled while queued). It will
                // never bind this draft later, so release the gate now and
                // give the unsent prompt back to the composer.
                self.prompt_in_flight.remove(&tile_key);
                if let Some(pending) = self.pending_draft_runs.remove(run) {
                    self.handle_rejected_prompt(
                        pending,
                        "the run ended before a chat session was created".into(),
                        cx,
                    );
                }
            }
        }
        if let Some(session) = session {
            self.set_running(
                Some(session),
                matches!(state, "queued" | "running" | "waiting"),
            );
            if terminal {
                let steer = self.steer_requested_by_session.remove(session);
                let was_stopped = self.user_stopped_by_session.remove(session);
                if was_stopped {
                    // The SSE idle (and its "stopped in …" note) may still
                    // follow this terminal frame; remember the stop until
                    // that turn-duration note consumes it.
                    self.stopped_note_by_session.insert(session.to_string());
                }
                // A terminal run with no following idle (dead child, cancel
                // while queued, lost SSE idle) is still the turn boundary:
                // drain the next queued prompt unless an explicit plain Stop
                // parked the queue. A steer is an explicit send, so it also
                // drains when a stale status had already cleared `running`.
                if was_stopped || steer {
                    self.cancel_auto_retry(session);
                }
                if self.schedule_auto_retry(session, cx) {
                    // The failed prompt is re-sent first; the queue drains
                    // when that attempt ends.
                } else if steer || (session_was_running && !was_stopped) {
                    if steer {
                        // Like any user Drain it may wake a harness whose ready
                        // map has not caught up.
                        self.resume_user_queue(session, cx);
                    } else {
                        self.try_drain_queue(session, cx);
                    }
                }
            }
        }
        self.sync_run_rows();
        self.repaint(cx);
    }

    fn runtime_on_ask(&mut self, action: &str, frame: &Value, cx: &mut Context<Self>) {
        match action {
            "asked" | "updated" => {
                let Some(ask) = frame.get("ask") else {
                    return;
                };
                self.runtime_upsert_ask(ask, cx);
            }
            "resolved" => {
                let Some(resolution) = frame.get("resolution") else {
                    return;
                };
                let Some(id) = resolution.get("id").and_then(Value::as_str) else {
                    return;
                };
                let kind = resolution.get("kind").and_then(Value::as_str).unwrap_or("");
                let outcome = resolution
                    .get("outcome")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let outcome_kind = outcome.get("kind").and_then(Value::as_str).unwrap_or("");
                let auto = resolution
                    .get("auto_answered")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if outcome_kind == "withdrawn" {
                    match kind {
                        "question" => self.resolve_question(id, "withdrawn"),
                        _ => self.resolve_permission(id, "withdrawn".into(), false),
                    }
                } else if outcome_kind == "question" || kind == "question" {
                    let summary = outcome
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("answered");
                    self.resolve_question(id, summary);
                } else {
                    // The decision may have been made by another client (CLI,
                    // Station): the push is then the only place that names it.
                    let label = if auto {
                        "auto-allowed"
                    } else {
                        match outcome.get("decision").and_then(Value::as_str) {
                            Some("once") => "allowed once",
                            Some("always") => "always allowed",
                            Some("reject") => "denied",
                            _ => "answered",
                        }
                    };
                    self.resolve_permission(id, label.into(), auto);
                }
                // A resolved ask that was only parked (chat closed) must not
                // reappear as a decided card when that chat later opens.
                for pending in self.pending_by_session.values_mut() {
                    pending.retain(|card| card.id != id);
                }
                for pending in self.pending_questions_by_session.values_mut() {
                    pending.retain(|card| card.id != id);
                }
                self.repaint(cx);
            }
            "reply-failed" => {
                let detail = frame
                    .get("failure")
                    .and_then(|failure| failure.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("ask reply failed")
                    .to_string();
                if let Some(failure) = frame.get("failure")
                    && let Some(ask) = failure.get("ask")
                    && let Some(id) = ask.get("id").and_then(Value::as_str)
                {
                    self.runtime_apply_countdown(id, None);
                    let kind = ask
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("permission");
                    self.runtime_ask_reply_failed(kind, id, &detail, cx);
                    return;
                }
                self.runtime_fail(detail, cx);
            }
            _ => {}
        }
    }

    fn runtime_ask_reply_failed(
        &mut self,
        kind: &str,
        id: &str,
        error: &str,
        cx: &mut Context<Self>,
    ) {
        if kind == "permission" {
            for tile in &mut self.open_tiles {
                for item in &mut tile.items {
                    if let ChatItem::Permission(permission) = Arc::make_mut(item)
                        && permission.id == id
                    {
                        permission.answer = None;
                        permission.was_auto_answered = false;
                        permission.auto_countdown = None;
                    }
                }
            }
            for pending in self.pending_by_session.values_mut() {
                for permission in pending {
                    if permission.id == id {
                        permission.answer = None;
                        permission.was_auto_answered = false;
                        permission.auto_countdown = None;
                    }
                }
            }
        } else {
            for tile in &mut self.open_tiles {
                for item in &mut tile.items {
                    if let ChatItem::Question(question) = Arc::make_mut(item)
                        && question.id == id
                    {
                        question.resolution = None;
                        for field in &mut question.questions {
                            field.locked = false;
                        }
                    }
                }
            }
            for pending in self.pending_questions_by_session.values_mut() {
                for question in pending {
                    if question.id == id {
                        question.resolution = None;
                        for field in &mut question.questions {
                            field.locked = false;
                        }
                    }
                }
            }
        }
        self.runtime_fail(error.to_string(), cx);
        self.repaint(cx);
    }

    fn runtime_apply_asks_snapshot(&mut self, value: &Value, cx: &mut Context<Self>) {
        if let Some(policy) = value.get("auto_allow")
            && let Some(enabled) = policy.get("enabled").and_then(Value::as_bool)
        {
            self.auto_allow = enabled;
            self.settings.auto_allow_always = Some(enabled);
        }
        if let Some(asks) = value.get("asks").and_then(Value::as_array) {
            let present: HashSet<String> = asks
                .iter()
                .filter_map(|ask| ask.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            for ask in asks {
                self.runtime_upsert_ask(ask, cx);
            }
            // Asks resolved/withdrawn while disconnected disappear from the
            // snapshot: resolve absent local pending cards/parked copies.
            let mut local: Vec<(String, bool)> = Vec::new();
            for tile in &self.open_tiles {
                for item in &tile.items {
                    match item.as_ref() {
                        ChatItem::Permission(p) if p.is_pending() && !present.contains(&p.id) => {
                            local.push((p.id.clone(), true));
                        }
                        ChatItem::Question(q) if q.is_pending() && !present.contains(&q.id) => {
                            local.push((q.id.clone(), false));
                        }
                        _ => {}
                    }
                }
            }
            for pending in self.pending_by_session.values() {
                for p in pending {
                    if p.is_pending() && !present.contains(&p.id) {
                        local.push((p.id.clone(), true));
                    }
                }
            }
            for pending in self.pending_questions_by_session.values() {
                for q in pending {
                    if q.is_pending() && !present.contains(&q.id) {
                        local.push((q.id.clone(), false));
                    }
                }
            }
            for (id, permission) in local {
                if permission {
                    self.resolve_permission(&id, "withdrawn".into(), false);
                } else {
                    self.resolve_question(&id, "withdrawn");
                }
            }
        }
    }

    fn runtime_upsert_ask(&mut self, ask: &Value, cx: &mut Context<Self>) {
        let Some(id) = ask.get("id").and_then(Value::as_str) else {
            return;
        };
        let kind = ask
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("permission");
        let harness = ask
            .get("harness")
            .and_then(Value::as_str)
            .unwrap_or("opencode");
        let session = ask.get("session").and_then(Value::as_str).unwrap_or("");
        let owner = ask
            .get("owner_session")
            .and_then(Value::as_str)
            .unwrap_or(session);
        let directory = ask
            .get("directory")
            .and_then(Value::as_str)
            .or_else(|| {
                self.runtime_session_workspace
                    .get(session)
                    .map(String::as_str)
            })
            .or_else(|| self.workspace_by_session.get(session).map(String::as_str))
            .map(str::to_string);
        let harness_id = HarnessId::new(harness);
        if owner != session {
            self.subagent_by_session.insert(
                session.to_string(),
                SubagentInfo {
                    parent_session_id: owner.to_string(),
                    agent: "subagent".into(),
                },
            );
        }
        if let Some(directory) = &directory {
            for id in [session, owner] {
                self.workspace_by_session
                    .insert(id.to_string(), directory.clone());
                self.runtime_session_workspace
                    .insert(id.to_string(), directory.clone());
            }
            if !self.workspaces.iter().any(|w| w.folder_path() == directory)
                && !self.ui.removed_workspaces.contains(directory)
            {
                let state = WorkspaceState {
                    path: directory.clone(),
                    ..Default::default()
                };
                self.workspaces
                    .push(WorkspaceItem::new(state, &self.ui.favorites));
            }
        }
        self.ui
            .harness_by_session
            .insert(owner.to_string(), harness_id);
        self.ui
            .harness_by_session
            .insert(session.to_string(), HarnessId::new(harness));
        let request = ask.get("request").cloned().unwrap_or_else(|| json!({}));
        let countdown = ask.get("auto_countdown").and_then(Value::as_i64);
        match kind {
            "permission" => {
                let data = json!({
                    "id": id,
                    "sessionID": session,
                    "action": request.get("action").and_then(Value::as_str).unwrap_or("permission"),
                    "resources": request.get("resources").cloned().unwrap_or_else(|| json!([])),
                    "message": request.get("message").cloned(),
                    "diff": request.get("diff").cloned(),
                });
                // The runtime arms auto-allow before the ask reaches the GUI;
                // an armed countdown means the runtime will answer it, so the
                // alert filter must see that before the card can raise Needs you.
                self.on_permission_asked(&data, true, countdown.is_some(), cx);
            }
            "question" => {
                let questions: Vec<Value> = request
                    .get("fields")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|field| {
                        let options: Vec<Value> = field
                            .get("options")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .map(|option| json!({"label": option, "description": ""}))
                            .collect();
                        json!({
                            "id": field.get("id").cloned().unwrap_or(Value::Null),
                            "fieldID": field.get("id").cloned().unwrap_or(Value::Null),
                            "question": field.get("title").cloned().unwrap_or(Value::Null),
                            "header": field.get("title").cloned().unwrap_or(Value::Null),
                            "multiple": field.get("kind").and_then(Value::as_str) == Some("multiselect"),
                            "options": options,
                        })
                    })
                    .collect();
                let data = json!({
                    "id": id,
                    "sessionID": session,
                    "questions": questions,
                });
                self.on_question_asked(&data, cx);
            }
            _ => return,
        }
        let harness = HarnessId::new(harness);
        // Runtime owns the countdown: show the recorded value, never arm one.
        self.runtime_apply_countdown(id, countdown);
        self.ui
            .harness_by_session
            .insert(session.to_string(), harness);
        self.repaint(cx);
    }

    fn runtime_apply_countdown(&mut self, id: &str, countdown: Option<i64>) {
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Permission(permission) = Arc::make_mut(item)
                    && permission.id == id
                {
                    permission.auto_countdown = countdown;
                    permission.was_auto_answered = countdown.is_some();
                }
            }
        }
        for pending in self.pending_by_session.values_mut() {
            for permission in pending {
                if permission.id == id {
                    permission.auto_countdown = countdown;
                    permission.was_auto_answered = countdown.is_some();
                }
            }
        }
    }

    fn runtime_apply_harness_frame(&mut self, frame: &Value, cx: &mut Context<Self>) {
        let Some(kind) = frame.get("type").and_then(Value::as_str) else {
            return;
        };
        let session = frame.get("session").and_then(Value::as_str);
        if session.is_some_and(|session| {
            self.runtime_external_sessions.contains(session)
                && !self.revealed_external_sessions.contains(session)
        }) {
            return;
        }
        let data = frame.get("data").cloned().unwrap_or_else(|| json!({}));
        let ws_key = self.runtime_ws_key(session);
        // The runtime's ask lane is the one source of pending cards and
        // notices; raw harness ask frames are not a second UI source.
        if matches!(
            kind,
            "permission-asked" | "permission-replied" | "question-asked" | "question-resolved"
        ) {
            return;
        }
        match kind {
            "connected" => {
                self.runtime_set_stream_status(&ws_key, crate::oc::StreamStatus::Connected, cx);
                return;
            }
            "reconnecting" => {
                let attempt = data.get("attempt").and_then(Value::as_u64).unwrap_or(1) as u32;
                self.runtime_set_stream_status(
                    &ws_key,
                    crate::oc::StreamStatus::Reconnecting { attempt },
                    cx,
                );
                return;
            }
            "disconnected" | "exited" => {
                self.runtime_set_stream_status(&ws_key, crate::oc::StreamStatus::Failed, cx);
                return;
            }
            "health" => {
                let healthy = match data.get("state").and_then(Value::as_str) {
                    Some("ready") => Some(true),
                    Some("unavailable") | Some("starting") | Some("auth-required") => Some(false),
                    _ => return,
                };
                if let Some(runtime) = self.runtimes.get_mut(&ws_key)
                    && runtime.healthy != healthy
                {
                    runtime.healthy = healthy;
                    self.repaint(cx);
                }
                return;
            }
            "command-output" => {
                let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let text = if ok {
                    match data.get("text").and_then(Value::as_str) {
                        Some(text) if !text.trim().is_empty() => text.to_string(),
                        _ => "Command finished.".to_string(),
                    }
                } else {
                    data.get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("command failed")
                        .to_string()
                };
                if let Some(session) = session {
                    self.post_note_for_session(session, &text, !ok);
                    self.repaint(cx);
                }
                return;
            }
            "error" => {
                let message = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("harness error")
                    .to_string();
                let retryable = data
                    .get("retryable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let event = json!({
                    "type": "session.error",
                    "properties": {
                        "sessionID": session.unwrap_or_default(),
                        "error": {"data": {"message": message, "isRetryable": retryable}},
                    },
                });
                self.handle_stream_event(&ws_key, &event, cx);
                return;
            }
            "models-loaded" | "agents-loaded" | "commands-loaded" | "skills-loaded" => return,
            _ => {}
        }
        let event = match kind {
            "session-created" | "session-changed" => {
                let session_id = session.unwrap_or_default();
                let mut info = json!({"id": session_id});
                if let Some(title) = data.get("title").and_then(Value::as_str) {
                    info["title"] = json!(title);
                    self.title_by_session
                        .insert(session_id.to_string(), title.to_string());
                }
                if let Some(parent) = data.get("parent").and_then(Value::as_str) {
                    info["parentID"] = json!(parent);
                }
                if let Some(agent) = data.get("agent").and_then(Value::as_str) {
                    info["agent"] = json!(agent);
                }
                if let Some(workspace) = data.get("workspace").and_then(Value::as_str) {
                    info["workspace"] = json!(workspace);
                }
                json!({
                    "type": if kind == "session-created" { "session.created" } else { "session.updated" },
                    "properties": {"info": info},
                })
            }
            "session-deleted" => {
                self.on_ui_event(
                    UiEvent::SessionDeleted {
                        session_id: session.unwrap_or_default().to_string(),
                        result: Ok(()),
                    },
                    cx,
                );
                return;
            }
            "session-status" => {
                let session_id = session.unwrap_or_default();
                if data.get("state").and_then(Value::as_str) == Some("idle") {
                    json!({"type": "session.idle", "properties": {"sessionID": session_id}})
                } else {
                    json!({"type": "session.status", "properties": {
                        "sessionID": session_id,
                        "status": {"type": data.get("state").and_then(Value::as_str).unwrap_or("busy")},
                    }})
                }
            }
            "message" => {
                let mut info = data.clone();
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    info["id"] = json!(id);
                }
                info["sessionID"] = json!(session.unwrap_or_default());
                json!({"type": "message.updated", "properties": {
                    "sessionID": session.unwrap_or_default(),
                    "info": info,
                }})
            }
            "part" => json!({"type": "message.part.updated", "properties": {
                "sessionID": session.unwrap_or_default(),
                "part": runtime_part_json(frame, &data),
            }}),
            "part-removed" => json!({"type": "message.part.removed", "properties": {
                "sessionID": session.unwrap_or_default(),
                "partID": data.get("id").cloned().unwrap_or(Value::Null),
            }}),
            "todos" => json!({"type": "todo.updated", "properties": {
                "sessionID": session.unwrap_or_default(),
                "todos": data.get("todos").cloned().unwrap_or_else(|| json!([])),
            }}),
            _ => return,
        };
        self.handle_stream_event(&ws_key, &event, cx);
    }

    /// Apply one unsolicited protocol-4 event (called by the app pump).
    pub fn on_runtime_event(&mut self, event: ClientEvent, cx: &mut Context<Self>) {
        match event {
            ClientEvent::State(ClientState::Disconnected { reason }) => {
                let was_attached = self.runtime_attached;
                self.runtime_attached = false;
                self.prompt_in_flight.clear();
                self.pending_draft_runs.clear();
                self.last_runtime_error = Some(reason.clone());
                // This path announces directly instead of through
                // `runtime_fail`, so log it here (once per lost attachment;
                // the adapter logs the connect retries themselves so a host
                // that stays down does not flood the shared log).
                // The same holds for the note: every retry reports the loss again.
                if was_attached {
                    tracing::warn!("Warp Agent runtime disconnected: {reason}");
                    self.announce(
                        &format!("Warp Agent runtime disconnected: {reason}"),
                        true,
                        cx,
                    );
                }
                self.runtime_maybe_ensure(cx);
            }
            ClientEvent::State(ClientState::Attached) => {
                self.runtime_attached = true;
                self.runtime_on_reattached(cx);
            }
            ClientEvent::State(ClientState::Connecting) => {}
            ClientEvent::State(ClientState::OldOwner { version }) => {
                self.runtime_fail(
                    match version {
                        Some(version) => {
                            format!("old Warp Agent window owns the door (protocol {version})")
                        }
                        None => "old or unknown process owns the Warp Agent door".into(),
                    },
                    cx,
                );
            }
            ClientEvent::State(ClientState::AuthRefused) => {
                self.runtime_fail("the Warp Agent door refused the endpoint token", cx);
                self.runtime_maybe_ensure(cx);
            }
            ClientEvent::State(ClientState::Shutdown) => {
                self.runtime_intentional_shutdown = true;
                self.prompt_in_flight.clear();
                self.pending_draft_runs.clear();
                self.last_runtime_error = Some("the Warp Agent host shut down".into());
                tracing::info!("Warp Agent runtime host shut down");
            }
            ClientEvent::State(ClientState::Timeout) => {
                // The adapter already logged the handshake/write timeout that
                // produced this state, with its command and budget; a retry
                // state arriving every backoff tick must not repeat it here.
                self.runtime_maybe_ensure(cx);
            }
            ClientEvent::State(_) => {}
            ClientEvent::Push { frame, .. } => {
                if self.runtime_reconciling {
                    self.runtime_pending_events
                        .push(RuntimeBufferedEvent::Push(frame));
                } else {
                    self.runtime_on_push(&frame, cx);
                }
            }
            ClientEvent::Ask { action, frame } => {
                if self.runtime_reconciling {
                    self.runtime_pending_events
                        .push(RuntimeBufferedEvent::Ask { action, frame });
                } else {
                    self.runtime_on_ask(&action, &frame, cx);
                }
            }
            ClientEvent::GuiCall {
                correlation,
                command,
                params,
                ..
            } => self.runtime_gui_call(&correlation, &command, &params, cx),
            ClientEvent::Focus { .. } => {
                self.focus_requested = true;
                cx.notify();
            }
            ClientEvent::AttachFailed { error } => self.runtime_fail(error, cx),
            ClientEvent::Shutdown { reason } => {
                self.runtime_intentional_shutdown = true;
                self.prompt_in_flight.clear();
                self.pending_draft_runs.clear();
                self.last_runtime_error =
                    Some(reason.unwrap_or_else(|| "the Warp Agent host shut down".into()));
                if let Some(reason) = self.last_runtime_error.as_deref() {
                    tracing::info!("Warp Agent runtime shutdown: {reason}");
                }
                self.runtime_attached = false;
                self.announce(
                    "The Warp Agent runtime was stopped. This window reconnects when it starts again.",
                    true,
                    cx,
                );
                self.runtime_wait_for_next_host(cx);
            }
        }
    }

    /// The Settings server row's view of one harness, read from the runtime's
    /// own status snapshot and our in-flight start/stop requests.
    pub fn harness_server(&self, harness: &HarnessId) -> HarnessServerView {
        let state = self
            .runtime_harnesses
            .get(harness)
            .map(|entry| entry.state.clone())
            .unwrap_or_else(|| "stopped".to_string());
        let pending = self.harness_pending.contains(harness);
        HarnessServerView {
            live: state == "ready",
            connecting: pending || state == "starting",
            state,
            error: self.harness_errors.get(harness).cloned(),
        }
    }

    fn harness_params(&self, harness: &HarnessId) -> Value {
        let mut params = json!({"harness": harness.as_str()});
        if crate::harness::workspace_scoped(harness)
            && let Some(workspace) = self.selected_workspace.clone()
        {
            params["workspace"] = json!(workspace);
        }
        params
    }

    /// Start one harness through the runtime. The runtime owns the process;
    /// the GUI only asks and reads the resulting status snapshot.
    pub fn start_harness(&mut self, harness: &HarnessId, cx: &mut Context<Self>) {
        if self.harness_pending.contains(harness) || self.harness_server(harness).live {
            return;
        }
        let Some(sender) = self.client.clone() else {
            self.harness_errors
                .insert(harness.clone(), "the runtime is not attached".into());
            self.repaint(cx);
            return;
        };
        self.harness_pending.insert(harness.clone());
        self.harness_errors.remove(harness);
        let params = self.harness_params(harness);
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::HarnessStart {
                harness: harness.clone(),
            },
            move |sender| sender.harness_call("start", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    /// Stop one harness through the runtime.
    pub fn stop_harness(&mut self, harness: &HarnessId, cx: &mut Context<Self>) {
        if self.harness_pending.contains(harness) {
            return;
        }
        let Some(sender) = self.client.clone() else {
            self.harness_errors
                .insert(harness.clone(), "the runtime is not attached".into());
            self.repaint(cx);
            return;
        };
        self.harness_pending.insert(harness.clone());
        self.harness_errors.remove(harness);
        let params = self.harness_params(harness);
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::HarnessStop {
                harness: harness.clone(),
            },
            move |sender| sender.harness_call("stop", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    /// Apply one agent-preset catalogue. The `initial` flag is accepted for
    /// symmetry with [`Self::runtime_apply_models`]; unlike models there is no
    /// in-flight spinner to preserve.
    fn runtime_apply_agents(&mut self, value: &Value, _initial: bool, cx: &mut Context<Self>) {
        let agents: Vec<crate::oc::AgentInfo> = value
            .get("agents")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|agent| {
                Some(crate::oc::AgentInfo {
                    name: agent.get("name")?.as_str()?.to_string(),
                    mode: agent
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("primary")
                        .to_string(),
                    hidden: agent
                        .get("hidden")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
            })
            .collect();
        self.on_ui_event(UiEvent::AgentsLoaded { result: Ok(agents) }, cx);
    }

    fn runtime_apply_call(
        &mut self,
        call: RuntimeCall,
        result: Result<Value, ClientError>,
        cx: &mut Context<Self>,
    ) {
        match call {
            RuntimeCall::DraftSession {
                tile_key,
                harness,
                workspace,
            } => {
                self.runtime_draft_creating.remove(&tile_key);
                let ws_key = workspace.clone().unwrap_or_default();
                match result {
                    Ok(record) => {
                        if let Some(session) = self.runtime_adopt_created_session(
                            &tile_key,
                            &harness,
                            workspace.as_deref(),
                            &record,
                            cx,
                        ) {
                            let pending = self.runtime_pending_draft_command.remove(&tile_key);
                            if let Some((name, args)) = pending {
                                self.runtime_execute_command(&session, name, args, cx);
                            }
                            // The adopted session is now the chat's session; a
                            // refresh also clears any menu loading that began
                            // while the create was in flight.
                            self.runtime_refresh_commands(&tile_key, cx);
                        } else {
                            self.runtime_pending_draft_command.remove(&tile_key);
                            if !ws_key.is_empty() {
                                self.commands_loading.remove(&ws_key);
                            }
                            if self.tile_by_key(&tile_key).is_some() {
                                self.tile_note(
                                    &tile_key,
                                    "Could not start a chat: the runtime returned no session id.",
                                    true,
                                    cx,
                                );
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!("could not start a chat: {error}");
                        self.runtime_pending_draft_command.remove(&tile_key);
                        if !ws_key.is_empty() {
                            self.commands_loading.remove(&ws_key);
                        }
                        if self.tile_by_key(&tile_key).is_some() {
                            self.tile_note(
                                &tile_key,
                                &format!("Could not start a chat: {error}"),
                                true,
                                cx,
                            );
                        }
                    }
                }
                self.repaint(cx);
            }
            RuntimeCall::Rename { session_id, title } => match result {
                Ok(_) => {
                    self.adopt_session_title(&session_id, &title, cx);
                    self.sort_sessions();
                    self.sync_workspace_chats(cx);
                }
                Err(error) => {
                    tracing::warn!("rename failed: {error}");
                    self.announce(&format!("Rename failed: {error}"), true, cx);
                }
            },
            RuntimeCall::Commands { ws_key } => {
                self.commands_loading.remove(&ws_key);
                match result {
                    Ok(value) => {
                        let local: Vec<CommandInfo> = self
                            .commands
                            .get(&ws_key)
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|command| command.source == "local")
                            .collect();
                        let mut merged = local;
                        for (key, source) in [("commands", "command"), ("skills", "skill")] {
                            for entry in value
                                .get(key)
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                let Some(name) = entry.get("name").and_then(Value::as_str) else {
                                    continue;
                                };
                                let skill_id = if source == "skill" {
                                    Some(
                                        entry
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .filter(|id| !id.trim().is_empty())
                                            .unwrap_or(name)
                                            .to_string(),
                                    )
                                } else {
                                    None
                                };
                                // A command and a skill with the same display
                                // name are kept distinct only when needed; a
                                // command takes precedence in `/` menu lookup.
                                merged.push(CommandInfo {
                                    name_lower: name.to_lowercase(),
                                    name: name.to_string(),
                                    description: entry
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    source: source.to_string(),
                                    skill_id,
                                });
                            }
                        }
                        self.commands.insert(ws_key.clone(), merged);
                        self.ensure_local_opencode_commands(&ws_key);
                    }
                    Err(error) => {
                        tracing::debug!("command catalog refresh failed for {ws_key}: {error}");
                    }
                }
                self.repaint(cx);
            }
            RuntimeCall::FindFiles { ws_key, query } => {
                if let Ok(value) = result {
                    let paths = value
                        .get("files")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|path| path.as_str().map(str::to_string))
                        .collect();
                    self.file_results = Some(FileSuggest {
                        ws_key,
                        query,
                        paths,
                    });
                }
                self.repaint(cx);
            }
            RuntimeCall::Compact { session_id } => {
                match result {
                    Ok(_) => self.post_note_for_session(&session_id, "Context compacted.", false),
                    Err(error) => {
                        tracing::warn!("compact failed for {session_id}: {error}");
                        self.post_note_for_session(
                            &session_id,
                            &format!("Compact failed: {error}"),
                            true,
                        );
                    }
                }
                self.repaint(cx);
            }
            RuntimeCall::Command { session_id } => {
                if let Err(error) = result {
                    tracing::warn!("command failed for {session_id}: {error}");
                    self.post_note_for_session(&session_id, &error.to_string(), true);
                }
                self.repaint(cx);
            }
            RuntimeCall::McpNames { ws_key } => {
                match result {
                    Ok(value) => {
                        let names: Vec<String> = value
                            .get("servers")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|server| {
                                server
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                            .collect();
                        self.mcp_names.insert(ws_key.clone(), names.clone());
                        // a fresh server starts every configured MCP server; keep
                        // the user's toggle-off (or the settings master switch) in
                        // force
                        if (self.settings.mcp_disabled || self.mcp_disabled.contains(&ws_key))
                            && !names.is_empty()
                        {
                            let harness = self.default_workspace_harness(&ws_key);
                            self.runtime_mcp_toggle(&ws_key, &harness, true);
                        }
                        self.repaint(cx);
                    }
                    Err(error) => tracing::warn!("mcp list failed for {ws_key}: {error}"),
                }
            }
            RuntimeCall::McpToggle { ws_key, disabling } => {
                if let Err(error) = result {
                    tracing::warn!(
                        "mcp {} failed for {ws_key}: {error}",
                        if disabling { "disable" } else { "enable" }
                    );
                }
                self.repaint(cx);
            }
            RuntimeCall::HarnessStart { harness } => {
                self.harness_pending.remove(&harness);
                match result {
                    Ok(_) => {
                        self.harness_errors.remove(&harness);
                        self.runtime_harnesses.insert(
                            harness,
                            RuntimeHarness {
                                state: "ready".into(),
                            },
                        );
                    }
                    Err(error) => {
                        tracing::warn!("harness {harness} did not start: {error}");
                        self.harness_errors.insert(harness, error.to_string());
                    }
                }
                self.repaint(cx);
            }
            RuntimeCall::HarnessStop { harness } => {
                self.harness_pending.remove(&harness);
                match result {
                    Ok(_) => {
                        self.harness_errors.remove(&harness);
                        self.runtime_harnesses.insert(
                            harness,
                            RuntimeHarness {
                                state: "stopped".into(),
                            },
                        );
                    }
                    Err(error) => {
                        tracing::warn!("harness {harness} did not stop: {error}");
                        self.harness_errors.insert(harness, error.to_string());
                    }
                }
                self.repaint(cx);
            }
        }
    }

    fn on_runtime_call(
        &mut self,
        call: RuntimeCall,
        result: Result<Value, ClientError>,
        cx: &mut Context<Self>,
    ) {
        self.runtime_apply_call(call, result, cx);
    }

    /// The harness a workspace-scoped catalog/MCP call addresses: the harness
    /// of the focused tile in that workspace, else the default harness.
    pub(super) fn default_workspace_harness(&self, folder: &str) -> HarnessId {
        self.open_tiles
            .iter()
            .find(|tile| self.tile_ws_key(&tile.key).as_deref() == Some(folder))
            .map(|tile| tile.harness.clone())
            .unwrap_or_else(|| self.settings.default_harness_id())
    }

    /// Ask the runtime for one workspace's slash-command and skill catalogs.
    pub(super) fn runtime_refresh_commands(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(ws_key) = self.tile_net_key_or(tile_key) else {
            return;
        };
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let harness = tile.harness.clone();
        let session = tile.session_id.clone();
        let workspace = self.tile_ws_key(tile_key);
        self.commands_loading.insert(ws_key.clone());
        if crate::harness::workspace_scoped(&harness) {
            self.ensure_local_opencode_commands(&ws_key);
        }
        let Some(sender) = self.client.clone() else {
            self.commands_loading.remove(&ws_key);
            return;
        };
        let mut params = json!({"harness": harness.as_str()});
        if let Some(workspace) = workspace {
            params["workspace"] = json!(workspace);
        }
        if let Some(session) = session {
            params["session"] = json!(session);
        }
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::Commands {
                ws_key: ws_key.clone(),
            },
            move |sender| {
                let commands = sender
                    .harness_call("commands", params.clone())
                    .recv_blocking()?;
                let skills = sender.harness_call("skills", params).recv_blocking()?;
                Ok(json!({
                    "commands": commands.get("commands").cloned().unwrap_or_else(|| json!([])),
                    "skills": skills.get("skills").cloned().unwrap_or_else(|| json!([])),
                }))
            },
        );
        self.repaint(cx);
    }

    /// Run one listed slash command/skill in an existing runtime session.
    pub(super) fn runtime_execute_command(
        &mut self,
        session_id: &str,
        name: String,
        args: String,
        cx: &mut Context<Self>,
    ) {
        let harness = self.session_harness(session_id);
        let workspace = self
            .workspace_by_session
            .get(session_id)
            .cloned()
            .or_else(|| self.selected_workspace.clone());
        let Some(sender) = self.client.clone() else {
            return;
        };
        let mut params = json!({
            "harness": harness.as_str(),
            "session": session_id,
            "command": name,
            "text": args,
        });
        if let Some(workspace) = workspace {
            params["workspace"] = json!(workspace);
        }
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::Command {
                session_id: session_id.to_string(),
            },
            move |sender| sender.harness_call("run_command", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    /// Compact one runtime session through the harness route.
    pub(super) fn runtime_compact_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let harness = self.session_harness(session_id);
        let workspace = self
            .workspace_by_session
            .get(session_id)
            .cloned()
            .or_else(|| self.selected_workspace.clone());
        let Some(sender) = self.client.clone() else {
            return;
        };
        let mut params = json!({"harness": harness.as_str(), "session": session_id});
        if let Some(workspace) = workspace {
            params["workspace"] = json!(workspace);
        }
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::Compact {
                session_id: session_id.to_string(),
            },
            move |sender| sender.harness_call("compact", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    /// Ask the runtime for the requesting tile's workspace `@` filename
    /// matches. The harness is the tile's own (or its session's), never some
    /// other open tile's backend in the same folder.
    pub(super) fn runtime_find_files(&mut self, ws_key: String, harness: HarnessId, query: String) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        let params = json!({
            "harness": harness.as_str(),
            "workspace": ws_key,
            "query": query,
        });
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::FindFiles {
                ws_key: ws_key.clone(),
                query: query.clone(),
            },
            move |sender| sender.harness_call("find_files", params).recv_blocking(),
        );
    }

    /// Ask the runtime for one workspace's configured MCP server names.
    pub(super) fn runtime_refresh_mcp_names(&mut self, folder: &str, cx: &mut Context<Self>) {
        if folder.trim().is_empty() || self.client.is_none() {
            return;
        }
        let harness = self.default_workspace_harness(folder);
        if !crate::harness::workspace_scoped(&harness) {
            return;
        }
        let Some(sender) = self.client.clone() else {
            return;
        };
        let params = json!({"harness": harness.as_str(), "workspace": folder});
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::McpNames {
                ws_key: folder.to_string(),
            },
            move |sender| sender.harness_call("mcp_list", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    pub(super) fn runtime_mcp_toggle(
        &mut self,
        ws_key: &str,
        harness: &HarnessId,
        disabling: bool,
    ) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        // One batch, so the host knows which servers this switch took down and
        // brings back those alone.
        let params = json!({
            "harness": harness.as_str(),
            "workspace": ws_key,
            "enabled": !disabling,
        });
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::McpToggle {
                ws_key: ws_key.to_string(),
                disabling,
            },
            move |sender| sender.harness_call("mcp_set", params).recv_blocking(),
        );
    }

    /// Slash-command routing for the runtime send path: opencode's compact is
    /// app-owned, while listed commands and skills go through the harness
    /// command route. A draft gets its runtime-owned session first, is adopted
    /// into the tile, and then runs the command; the session is the same one
    /// later messages use.
    fn runtime_try_slash(&mut self, tile_key: &str, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return false;
        };
        if !text.starts_with('/') {
            return false;
        }
        let harness = tile.harness.clone();
        let session = tile.session_id.clone();
        let commands = self.tile_commands(tile_key).to_vec();
        let slash_name = text
            .strip_prefix('/')
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("")
            .to_string();
        let slash_args = text
            .strip_prefix('/')
            .and_then(|rest| rest.split_once(char::is_whitespace))
            .map(|(_, args)| args.trim().to_string())
            .unwrap_or_default();
        let server_compact = commands
            .iter()
            .any(|command| command.name == "compact" && command.source != "local");
        // opencode v2 owns `POST /api/session/{id}/compact` — never `run_command` —
        // unless the server defines its own custom `compact` command.
        if crate::harness::attached(&harness) && slash_name == "compact" && !server_compact {
            if let Some(tile) = self.tile_by_key_mut(tile_key) {
                tile.input.clear();
                tile.prompt_optimize_undo = None;
                tile.history_index = 0;
            }
            self.record_prompt(text);
            match session {
                Some(session) => {
                    if self.is_busy(&session) {
                        self.tile_note(tile_key, "Wait for the current turn to finish.", true, cx);
                    } else {
                        self.runtime_compact_session(&session, cx);
                    }
                }
                None => {
                    self.tile_note(
                        tile_key,
                        "Nothing to compact yet — send a message first.",
                        true,
                        cx,
                    );
                    self.repaint(cx);
                }
            }
            return true;
        }
        // opencode's compact is app-owned; an untouched draft has nothing to
        // summarize and must not create a session just to say so.
        if crate::harness::workspace_scoped(&harness) && slash_name == "compact" && !server_compact
        {
            if let Some(tile) = self.tile_by_key_mut(tile_key) {
                tile.input.clear();
                tile.prompt_optimize_undo = None;
                tile.history_index = 0;
            }
            self.record_prompt(text);
            match session {
                Some(session) => self.compact_opencode_session(&session, &slash_args, cx),
                None => {
                    self.tile_note(
                        tile_key,
                        "Nothing to compact yet — send a message first.",
                        true,
                        cx,
                    );
                    self.repaint(cx);
                }
            }
            return true;
        }
        // OpenCode (v1 and v2) commands and skills run through the durable,
        // runtime-owned `run-prompt` path carrying `command` / `skill` so the
        // run is tracked (spinner, Stop/cancel, recovery) and composer model,
        // agent, variant, attachments, draft creation and the busy queue all
        // behave identically to normal prompts.
        if let Some((name, args)) = parse_slash_command(text, &commands) {
            if crate::harness::workspace_scoped(&harness) || crate::harness::attached(&harness) {
                return false;
            }
            self.runtime_try_command(tile_key, text, name, args, session.as_deref(), cx);
            return true;
        }
        false
    }

    /// Consumes one slash command: an existing session runs it immediately; a
    /// draft creates and adopts a runtime-owned session first, then runs it.
    fn runtime_try_command(
        &mut self,
        tile_key: &str,
        text: &str,
        name: String,
        args: String,
        session: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.input.clear();
            tile.prompt_optimize_undo = None;
            tile.history_index = 0;
        }
        self.record_prompt(text);
        if let Some(session) = session {
            self.runtime_execute_command(session, name, args, cx);
            return;
        }
        self.runtime_pending_draft_command
            .insert(tile_key.to_string(), (name, args));
        self.runtime_create_draft_session(tile_key, cx);
        self.repaint(cx);
    }

    /// Creates a runtime-owned session for a draft through the harness
    /// `create` route. The answer is adopted into the tile before a pending
    /// slash command (or the catalog refresh) continues on that session.
    fn runtime_create_draft_session(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        if tile.session_id.is_some() || self.runtime_draft_creating.contains(tile_key) {
            return;
        }
        let harness = tile.harness.clone();
        let workspace = self
            .draft_workspace(tile_key)
            .or_else(|| self.tile_ws_key(tile_key))
            .or_else(|| self.selected_workspace.clone());
        let Some(sender) = self.client.clone() else {
            self.runtime_pending_draft_command.remove(tile_key);
            if let Some(ws_key) = self.tile_net_key_or(tile_key) {
                self.commands_loading.remove(&ws_key);
            }
            self.tile_note(tile_key, "Not connected to the runtime.", true, cx);
            self.repaint(cx);
            return;
        };
        self.runtime_draft_creating.insert(tile_key.to_string());
        let mut params = json!({
            "harness": harness.as_str(),
            "title": DRAFT_TITLE,
            "ownership": "runtime",
        });
        if let Some(workspace) = &workspace {
            params["workspace"] = json!(workspace);
        }
        let tx = self.runtime_tx.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::DraftSession {
                tile_key: tile_key.to_string(),
                harness,
                workspace,
            },
            move |sender| sender.harness_call("create", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    /// Adopts a runtime-owned session created for a draft: the tile binds to
    /// it and the sidebar/maps learn it like any other runtime chat.
    fn runtime_adopt_created_session(
        &mut self,
        tile_key: &str,
        harness: &HarnessId,
        workspace: Option<&str>,
        record: &Value,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let session = record
            .get("session")
            .or_else(|| record.get("session_id"))
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
            .map(str::to_string)?;
        let title = record
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(DRAFT_TITLE)
            .to_string();
        let tile = self.tile_by_key_mut(tile_key)?;
        tile.session_id = Some(session.clone());
        tile.harness = harness.clone();
        tile.title = title.clone();
        self.tile_by_session
            .insert(session.clone(), tile_key.to_string());
        self.title_by_session.insert(session.clone(), title);
        let path = workspace
            .map(str::to_string)
            .or_else(|| self.tile_ws_key(tile_key))
            .or_else(|| self.draft_workspace(tile_key));
        self.runtime_register_session(&session, harness, path.as_deref(), cx);
        self.remember_session_composer(&session);
        Some(session)
    }

    /// Apply one harness stream-status transition to the workspace's runtime
    /// row, with the reconnect notes the transcript and gauge show.
    pub(super) fn runtime_set_stream_status(
        &mut self,
        ws_key: &str,
        status: crate::oc::StreamStatus,
        cx: &mut Context<Self>,
    ) {
        let Some(runtime) = self.runtimes.get_mut(ws_key) else {
            return;
        };
        let update = match (&runtime.stream_status, &status) {
            (
                crate::oc::StreamStatus::Reconnecting { .. },
                crate::oc::StreamStatus::Reconnecting { .. },
            ) => true,
            (current, incoming) => current != incoming,
        };
        if !update {
            return;
        }
        runtime.stream_status = status;
        match status {
            crate::oc::StreamStatus::Connected => {
                self.settle_reconnect_note(ws_key, cx);
            }
            crate::oc::StreamStatus::Reconnecting { attempt } => {
                let attempt = attempt.min(crate::oc::RECONNECT_MAX_ATTEMPTS);
                self.reconnect_note(
                    ws_key,
                    &format!(
                        "Connection lost — reconnecting… ({attempt}/{}).",
                        crate::oc::RECONNECT_MAX_ATTEMPTS
                    ),
                    true,
                    cx,
                );
            }
            crate::oc::StreamStatus::Failed => {
                self.reconnect_note(ws_key, "Event stream is down.", true, cx);
            }
        }
        self.repaint(cx);
    }

    /// Opens a workspace from a forwarded GUI command or a launch arg: adds
    /// it when missing, selects it; the runtime owns its sessions and harness.
    pub fn open_workspace_at(
        &mut self,
        folder: &str,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let path = resolve_gui_workspace(folder)?;
        if !self
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == path)
        {
            self.add_workspace(&path, cx);
            if !self
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == path)
            {
                return Err(format!("could not add workspace: {path}"));
            }
        }
        self.select_workspace(&path, cx);
        Ok(json!({"workspace": path}))
    }

    /// Seed a new chat's composer and picker from a forwarded `new-chat`
    /// command. The runtime creates the session on the draft's first send.
    pub(super) fn seed_tile_from_call(
        &mut self,
        tile_key: &str,
        prefill: String,
        model: DoorModel,
    ) {
        let Some(selected_model) = model.model.filter(|model| !model.trim().is_empty()) else {
            if let Some(tile) = self.tile_by_key_mut(tile_key)
                && !prefill.is_empty()
            {
                tile.input = prefill;
            }
            return;
        };
        let variants = self.variants_by_model.clone();
        let prefer_highest = self.settings.default_variant_highest;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            if !prefill.is_empty() {
                tile.input = prefill;
            }
            tile.selected_model = Some(selected_model);
            tile.apply_variant_list(&variants, prefer_highest);
            // an explicit pick wins over the "highest by default" setting
            if let Some(variant) = model.variant.filter(|variant| !variant.trim().is_empty()) {
                tile.selected_variant = Some(variant);
            }
        }
    }

    fn runtime_gui_new_chat(
        &mut self,
        workspace: &str,
        prefill: String,
        auto_send: bool,
        model: DoorModel,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        if let Some(harness) = &model.harness
            && !self.harness_enabled(harness)
        {
            return Err(format!("harness {} is disabled", harness.label()));
        }
        self.open_workspace_at(workspace, cx)?;
        self.new_chat(cx);
        let Some(tile_key) = self.focused_tile_key() else {
            return Err("new-chat did not create a tile".into());
        };
        if let Some(harness) = model.harness.clone() {
            self.set_tile_harness(&tile_key, harness, cx);
        }
        self.seed_tile_from_call(&tile_key, prefill, model);
        if auto_send {
            self.send_from_tile(&tile_key, cx);
        }
        self.repaint(cx);
        Ok(json!({"tile": tile_key, "workspace": workspace}))
    }

    fn runtime_gui_call(
        &mut self,
        correlation: &str,
        command: &str,
        params: &Value,
        cx: &mut Context<Self>,
    ) {
        let result: Result<Value, String> = match command {
            "open-workspace" => {
                let path = params
                    .get("path")
                    .or_else(|| params.get("workspace"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.open_workspace_at(path, cx)
            }
            "new-chat" => {
                let workspace = params
                    .get("workspace")
                    .and_then(Value::as_str)
                    .unwrap_or("general");
                let prefill = params
                    .get("prefill")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let auto_send = params
                    .get("auto_send")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let model = DoorModel {
                    model: params
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    harness: params
                        .get("harness")
                        .and_then(Value::as_str)
                        .map(HarnessId::new),
                    variant: params
                        .get("variant")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                };
                self.runtime_gui_new_chat(workspace, prefill, auto_send, model, cx)
            }
            "open-session" => self.runtime_gui_open_session(params, cx),
            other => Err(format!("invalid: unsupported gui-call command {other}")),
        };
        if result.is_ok() {
            self.focus_requested = true;
        }
        if let Some(sender) = self.client.clone() {
            let correlation = correlation.to_string();
            let reply = match result {
                Ok(value) => sender.gui_reply(&correlation, Ok(value)),
                Err(error) => sender.gui_reply(&correlation, Err(error)),
            };
            let _ = std::thread::Builder::new()
                .name("runtime-gui-reply".into())
                .spawn(move || {
                    let _ = reply.recv_blocking();
                });
        }
        self.repaint(cx);
    }

    /// Open a session as a live tile for debugging (Flow's `open-session`
    /// bridge). The session keeps its runtime ownership (Flow's external
    /// sessions are never adopted or made promptable by `run-prompt`); only
    /// this GUI's event/sidebar filters admit it for the open tile.
    fn runtime_gui_open_session(
        &mut self,
        params: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        let session = params
            .get("session")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "invalid: session is required".to_string())?
            .to_string();
        // One of this window's own chats opens as the ordinary chat it is: its
        // queue, retries and alerts stay on, and the caller's hints add nothing.
        if !self.runtime_origin_sessions.contains(&session) {
            if let Some(workspace) = params
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                self.workspace_by_session
                    .insert(session.clone(), workspace.to_string());
                self.runtime_session_workspace
                    .insert(session.clone(), workspace.to_string());
            }
            if let Some(harness) = params
                .get("harness")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                self.ui
                    .harness_by_session
                    .insert(session.clone(), HarnessId::new(harness));
            }
            if let Some(title) = params
                .get("title")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                self.title_by_session
                    .insert(session.clone(), title.to_string());
            }
            self.runtime_external_sessions.insert(session.clone());
            self.revealed_external_sessions.insert(session.clone());
        }
        self.is_settings_open = false;
        self.is_about_open = false;
        self.runtime_open_session(&session, cx);
        let tile = self.tile_by_session.get(&session).cloned();
        self.repaint(cx);
        Ok(json!({"session": session, "tile": tile}))
    }

    /// Another app's session shown in a tile here: watched, and answered when
    /// it asks, but prompted only by its owner.
    pub fn is_watched_session(&self, session: Option<&str>) -> bool {
        session.is_some_and(|session| self.revealed_external_sessions.contains(session))
    }

    /// Another app's sessions that wait for an answer nobody else gives: an
    /// ask the runtime's auto-allow will not take, in a session no tile shows.
    /// Each with its title.
    pub fn waiting_external_sessions(&self) -> Vec<(String, String)> {
        let permissions = self
            .pending_by_session
            .iter()
            .filter(|(_, cards)| {
                cards
                    .iter()
                    .any(|card| card.is_pending() && !card.has_auto_countdown())
            })
            .map(|(session, _)| session);
        let questions = self
            .pending_questions_by_session
            .iter()
            .filter(|(_, cards)| cards.iter().any(|card| card.is_pending()))
            .map(|(session, _)| session);
        let mut waiting: Vec<(String, String)> = permissions
            .chain(questions)
            .filter(|session| {
                self.runtime_external_sessions.contains(*session)
                    && !self.tile_by_session.contains_key(*session)
            })
            .map(|session| (session.clone(), self.title_for(session)))
            .collect();
        waiting.sort();
        waiting.dedup();
        waiting
    }

    /// Opens another app's waiting session as a watched tile.
    pub fn open_external_session(&mut self, session: &str, cx: &mut Context<Self>) {
        self.revealed_external_sessions.insert(session.to_string());
        self.runtime_open_session(session, cx);
        self.repaint(cx);
    }

    /// Stops and deletes a folder's chats through the runtime, off this
    /// thread. False, with the reason on screen, when nobody could do it.
    pub(super) fn runtime_delete_workspace_chats(
        &mut self,
        path: &str,
        sessions: &[String],
        cx: &mut Context<Self>,
    ) -> bool {
        if sessions.is_empty() {
            return true;
        }
        let Some(sender) = self.client.clone() else {
            self.announce(
                "The Warp Agent host is not connected, so this folder's chats cannot be deleted.",
                true,
                cx,
            );
            return false;
        };
        struct Doomed {
            session: String,
            run: Option<String>,
            busy: bool,
            params: Value,
        }
        let doomed: Vec<Doomed> = sessions
            .iter()
            .map(|session| Doomed {
                session: session.clone(),
                run: self
                    .runtime_session_runs
                    .get(session)
                    .filter(|run| !self.run_is_terminal(run))
                    .cloned(),
                busy: self.is_busy(session),
                params: json!({
                    "harness": self.session_harness(session).as_str(),
                    "session": session,
                    "workspace": path,
                }),
            })
            .collect();
        for chat in &doomed {
            self.removing_sessions.insert(chat.session.clone());
            self.user_stopped_by_session.insert(chat.session.clone());
        }
        let tx = self.runtime_tx.clone();
        let path = path.to_string();
        let spawned = std::thread::Builder::new()
            .name("runtime-remove-workspace".into())
            .spawn(move || {
                let (mut deleted, mut failed) = (Vec::new(), Vec::new());
                for chat in doomed {
                    // The agent stops first: deleting the chat under a running
                    // one would leave it working with nothing to show it.
                    let stopped = if let Some(run) = &chat.run {
                        stop_run(&sender, run)
                    } else if chat.busy {
                        sender
                            .harness_call("interrupt", chat.params.clone())
                            .recv_blocking()
                            .map(|_| ())
                    } else {
                        Ok(())
                    };
                    match stopped.and_then(|()| {
                        sender
                            .harness_call("delete", chat.params)
                            .recv_blocking()
                            .map(|_| ())
                    }) {
                        Ok(()) => deleted.push(chat.session),
                        Err(error) => failed.push((chat.session, error.to_string())),
                    }
                }
                let _ = tx.send_blocking(RuntimeOutcome::WorkspaceChatsDeleted {
                    path,
                    deleted,
                    failed,
                });
            });
        spawned.is_ok()
    }

    /// Open a runtime-owned chat: fetch its transcript through the runtime
    /// harness namespace.
    pub(super) fn runtime_open_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(tile_key) = self.open_tile_key_for_session(session_id) {
            self.focus_tile(&tile_key, cx);
            return;
        }
        if !self.runtime_opening_sessions.insert(session_id.to_string()) {
            return;
        }
        let harness = self.session_harness(session_id);
        let Some(sender) = self.client.clone() else {
            self.runtime_opening_sessions.remove(session_id);
            return;
        };
        let tx = self.runtime_tx.clone();
        let params = json!({
            "harness": harness.as_str(),
            "session": session_id,
            "workspace": self.workspace_by_session.get(session_id),
        });
        let session = session_id.to_string();
        let _ = std::thread::Builder::new()
            .name("runtime-transcript".into())
            .spawn(move || {
                let result = sender.harness_call("transcript", params).recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Transcript {
                    session_id: session,
                    result,
                });
            });
        self.repaint(cx);
    }

    /// Prompt send in runtime mode: runtime-owned `run-prompt` (first send or
    /// follow-up), never `harness send_prompt`. Optimistic transcript/running
    /// state stays; the runtime's run-state/harness events map the session.
    pub(super) fn send_runtime_from_tile(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let text = tile.input.trim().to_string();
        let tile_harness = tile.harness.clone();
        if text.is_empty() && tile.attachments.is_empty() {
            return;
        }
        if self.is_watched_session(tile.session_id.as_deref()) {
            self.tile_note_once(
                tile_key,
                "Another app runs this chat, so it cannot be prompted from here.",
                cx,
            );
            self.repaint(cx);
            return;
        }
        if !self.harness_enabled(&tile.harness) {
            let label = tile.harness.option_label();
            self.tile_note(
                tile_key,
                &format!("{label} is disabled. Enable it in Settings to send."),
                true,
                cx,
            );
            self.repaint(cx);
            return;
        }
        // Sending the draft ends any optimizer run for it; its late result
        // must never overwrite what is being sent.
        self.cancel_prompt_optimize_for(tile_key);
        if self.worktree_guard(tile_key, cx) {
            return;
        }
        if self.worktree_prepare(tile_key, cx) {
            return;
        }
        let existing_session = self
            .tile_by_key(tile_key)
            .and_then(|tile| tile.session_id.clone());
        if existing_session.is_none() && self.prompt_in_flight.contains(tile_key) {
            // The draft's first prompt is still waiting for run-state to name
            // its session. Keep this second message in the composer rather
            // than firing a second session-less `run-prompt`.
            self.tile_note_once(
                tile_key,
                "Still starting this chat — press Enter again once it is running to queue this message.",
                cx,
            );
            self.repaint(cx);
            return;
        }
        let is_opencode = crate::harness::workspace_scoped(&tile_harness)
            || crate::harness::attached(&tile_harness);
        if !is_opencode && self.runtime_try_slash(tile_key, &text, cx) {
            return;
        }
        if is_opencode && self.runtime_try_slash(tile_key, &text, cx) {
            // Only app-owned `/compact` (handled inside `runtime_try_slash`)
            // consumed the input; listed commands/skills return `false` above
            // and continue down the ordinary `run-prompt` path below.
            return;
        }
        let attachments = self
            .tile_by_key_mut(tile_key)
            .map(|tile| std::mem::take(&mut tile.attachments))
            .unwrap_or_default();
        let choice = self
            .tile_by_key(tile_key)
            .map(super::chat_flow::attached_choice)
            .unwrap_or_default();
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.input.clear();
            tile.prompt_optimize_undo = None;
            tile.history_index = 0;
        }
        if !text.is_empty() {
            self.record_prompt(&text);
        }
        if let Some(session_id) = existing_session.clone() {
            // Keep the bound chat's own picks durable even if this tile was
            // seeded or restored before the per-session map existed.
            self.remember_session_composer(&session_id);
            let has_queued = self.queue.iter().any(|e| e.session_id == session_id);
            if has_queued {
                // Older queued prompts keep FIFO order: this new Enter joins
                // the back and, if the chat is idle (e.g. its queue was parked
                // by an explicit Stop), it is an explicit user action that
                // resumes draining from the oldest entry.
                self.enqueue_prompt(tile_key, &session_id, text, attachments, false);
                if !self.is_busy(&session_id) {
                    // Explicit user action: clears any Stop park and skips the
                    // has_runtime guard so the oldest prompt can wake a dead
                    // or disconnected harness instead of stranding the queue.
                    self.resume_user_queue(&session_id, cx);
                }
                self.repaint(cx);
                return;
            }
            // A follow-up into a session that is still running waits in the
            // production queue instead of racing the runtime's busy refusal.
            // The running set already includes an optimistic in-flight
            // dispatch, so two quick Enters cannot put two prompts on the
            // wire at once.
            if self.is_busy(&session_id) {
                self.enqueue_prompt(tile_key, &session_id, text, attachments, false);
                self.repaint(cx);
                return;
            }
        }
        self.runtime_dispatch_prompt(
            tile_key,
            existing_session,
            text,
            attachments,
            choice,
            false,
            0,
            cx,
        );
    }

    /// The workspace a prompt for an already-bound session must carry: the
    /// session's own workspace, never the global sidebar selection.
    fn prompt_workspace_for_session(&self, session_id: &str) -> Option<String> {
        self.workspace_by_session
            .get(session_id)
            .cloned()
            .or_else(|| self.runtime_session_workspace.get(session_id).cloned())
            .or_else(|| self.effective_workspace_path(session_id))
    }

    /// Put one runtime prompt on the wire for a tile: optimistic transcript and
    /// run state, a durable GUI idempotency key, and the run-prompt request.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn runtime_dispatch_prompt(
        &mut self,
        tile_key: &str,
        session: Option<String>,
        text: String,
        attachments: Vec<AttachmentItem>,
        choice: crate::harness::ModelChoice,
        from_queue: bool,
        attempts: u32,
        cx: &mut Context<Self>,
    ) {
        let Some((harness, tile_session, worktree_folder)) =
            self.tile_by_key(tile_key).map(|tile| {
                (
                    tile.harness.clone(),
                    tile.session_id.clone(),
                    tile.worktree
                        .as_ref()
                        .and_then(|worktree| worktree.folder.clone()),
                )
            })
        else {
            return;
        };
        // A bound chat sends to its explicit worktree folder, else to its own
        // session's workspace. Only a real draft (no session yet) follows the
        // selected workspace; selecting another workspace must never redirect
        // a follow-up into the wrong server.
        let bound = session.is_some() || tile_session.is_some();
        let workspace = if bound {
            worktree_folder
                .or_else(|| {
                    session
                        .as_deref()
                        .and_then(|sid| self.prompt_workspace_for_session(sid))
                })
                .or_else(|| {
                    tile_session
                        .as_deref()
                        .and_then(|sid| self.prompt_workspace_for_session(sid))
                })
                .or_else(|| self.tile_ws_key(tile_key))
                .or_else(|| self.selected_workspace.clone())
        } else {
            worktree_folder
                .or_else(|| self.draft_parent_workspace(tile_key))
                .or_else(|| self.tile_ws_key(tile_key))
                .or_else(|| self.selected_workspace.clone())
        };
        let payload = PromptPayload {
            text: text.clone(),
            attachments,
            model: choice.model.clone(),
            variant: choice.variant.clone(),
            agent: choice.agent.clone(),
            attempts,
        };
        // Resolve a `/name args` slash entry from this tile's command/skill
        // catalog into explicit `command` or `skill` run-prompt fields so the
        // adapter hits the harness's own command/skill entry point rather than
        // sending literal slash text as a chat message. Once a catalog has
        // loaded for this workspace, command names are authoritative.
        let (command, skill) = self.resolve_slash_for_tile(tile_key, &harness, &text);
        let key = self.next_key;
        self.next_key += 1;
        let request = RunPrompt {
            prompt: text.clone(),
            workspace,
            session: session.clone(),
            harness: Some(harness.as_str().to_string()),
            model: choice.model.clone(),
            variant: choice.variant.clone(),
            agent: choice.agent.clone(),
            background: false,
            idempotency: Some(idempotency_key("gui", key)),
            attachments: payload
                .attachments
                .iter()
                .map(|attachment| RunPromptAttachment {
                    filename: attachment.file_name.clone(),
                    mime: attachment.mime.clone(),
                    data: Arc::clone(&attachment.data),
                })
                .collect(),
            command,
            skill,
        };
        let Some(sender) = self.client.clone() else {
            // No attached runtime to answer: roll back before creating any
            // optimistic bubble or run state, handing the message back to the
            // composer with one named error.
            let pending = PendingPrompt {
                request,
                resends: 0,
                tile_key: tile_key.to_string(),
                session: None,
                user_key: None,
                payload,
                prior_payload: None,
                prior_turn_start: None,
                from_queue,
                previous_run: None,
                steer: false,
            };
            self.handle_rejected_prompt(pending, "not connected to the runtime".into(), cx);
            return;
        };
        let user_key = if !text.trim().is_empty() || !payload.attachments.is_empty() {
            if let Some(tile) = self.tile_by_key_mut(tile_key) {
                tile.items.push(Arc::new(ChatItem::UserMessage {
                    key,
                    text: text.clone(),
                    created_ms: now_ms(),
                    attachments: payload.attachments.clone(),
                }));
            }
            Some(key)
        } else {
            None
        };
        // A new prompt on this tile supersedes the run that was mapped there:
        // a late terminal frame for that older run must not clear this
        // prompt's optimistic state or drain another queue entry.
        let previous_run = self.runtime_latest_run_by_tile.get(tile_key).cloned();
        if let Some(previous) = previous_run.as_deref() {
            self.runtime_superseded_runs.insert(previous.to_string());
        }
        let steer = session
            .as_ref()
            .is_some_and(|session_id| self.steer_requested_by_session.remove(session_id));
        if let Some(session_id) = &session {
            // A direct user send resumes a queue that an explicit Stop parked.
            self.drain_parked_by_session.remove(session_id);
            self.user_stopped_by_session.remove(session_id);
            self.quiet_stop_by_session.remove(session_id);
            self.stopped_note_by_session.remove(session_id);
            // Whatever goes on the wire now replaces a resend that was still
            // waiting for its pause.
            self.cancel_auto_retry(session_id);
        }
        let prior_payload = session
            .as_ref()
            .and_then(|session_id| self.last_prompt_by_session.get(session_id).cloned());
        let prior_turn_start = session
            .as_ref()
            .and_then(|session_id| self.turn_start_by_session.get(session_id).copied());
        if let Some(session_id) = &session {
            self.last_prompt_by_session
                .insert(session_id.clone(), payload.clone());
            self.set_running(Some(session_id), true);
            self.turn_start_by_session
                .insert(session_id.clone(), Instant::now());
        } else {
            // The first send of a draft has no session id until run-state
            // arrives; remember that this tile already has a prompt on the
            // wire so a second Enter cannot start a second session.
            self.prompt_in_flight.insert(tile_key.to_string());
        }
        let pending = PendingPrompt {
            request: request.clone(),
            resends: 0,
            tile_key: tile_key.to_string(),
            session: session.clone(),
            user_key,
            payload,
            prior_payload,
            prior_turn_start,
            from_queue,
            previous_run,
            steer,
        };
        let tx = self.runtime_tx.clone();
        Self::spawn_reply(
            cx,
            sender,
            tx,
            RuntimeOutcomeTag::Prompt { prompt: pending },
            move |sender| sender.run_prompt(request),
        );
        self.repaint(cx);
    }

    /// Replay a stored prompt for a retryable turn error through the runtime.
    pub(super) fn runtime_retry_session(
        &mut self,
        session_id: &str,
        payload: &PromptPayload,
        cx: &mut Context<Self>,
    ) {
        let Some(tile_key) = self.tile_by_session.get(session_id).cloned() else {
            return;
        };
        let choice = crate::harness::ModelChoice {
            model: payload.model.clone(),
            variant: payload.variant.clone(),
            agent: payload.agent.clone(),
        };
        self.runtime_dispatch_prompt(
            &tile_key,
            Some(session_id.to_string()),
            payload.text.clone(),
            payload.attachments.clone(),
            choice,
            false,
            payload.attempts,
            cx,
        );
    }

    /// Resolve a slash prompt (`/name args`) against the tile's catalog.
    /// `SlashRouting` carries `(command, skill)` for a tracked run-prompt.
    ///
    /// Commands (and command-RPC commands) map to `command` (`(name, args)`).
    /// On OpenCode v2 skills map to `skill` (`(skill_id, args)`); on OpenCode v1
    /// skills also go through the harness's command map (`command` with the
    /// skill id, since v1's `GET /command` and `POST /command` share one map).
    /// Local pseudo-commands (`source == "local"`, e.g. `/compact`) are not
    /// sent as harness commands. Entries without a leading `/` or unknown
    /// names are ordinary prompts.
    fn resolve_slash_for_tile(
        &self,
        tile_key: &str,
        harness: &HarnessId,
        text: &str,
    ) -> SlashRouting {
        let Some(rest) = text.strip_prefix('/') else {
            return (None, None);
        };
        let slash_name = rest
            .split(char::is_whitespace)
            .next()
            .unwrap_or("")
            .to_string();
        if slash_name == "compact" {
            return (None, None);
        }
        let commands = self.tile_commands(tile_key);
        // Prefer an exact command match by name, then skill by name or skill id.
        if let Some(entry) = commands
            .iter()
            .find(|c| c.source != "local" && c.source != "skill" && c.name == slash_name)
            .or_else(|| {
                commands.iter().find(|c| {
                    c.source != "local"
                        && (c.name == slash_name
                            || (c.source == "skill"
                                && c.skill_id.as_deref() == Some(slash_name.as_str())))
                })
            })
        {
            let args = rest
                .split_once(char::is_whitespace)
                .map(|(_, args)| args.trim().to_string())
                .unwrap_or_default();
            if entry.source == "skill" {
                let skill_id = entry.skill_id.clone().unwrap_or_else(|| entry.name.clone());
                if crate::harness::attached(harness) {
                    return (None, Some((skill_id, args)));
                }
                // On v1 `GET /command` is both the skill catalog and the
                // command execution map, so the command name is the entry's
                // slash `name`.
                return (Some((entry.name.clone(), args)), None);
            }
            return (Some((entry.name.clone(), args)), None);
        }
        (None, None)
    }

    pub(super) fn runtime_cancel_session(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        // Plain Stop parks the queue: its completion must not auto-send the
        // next queued prompt. Steer calls this too and marks its intent right
        // after, so only an explicit Steer resumes draining.
        self.steer_requested_by_session.remove(session_id);
        if self
            .queue
            .iter()
            .any(|entry| entry.session_id == session_id)
        {
            self.drain_parked_by_session.insert(session_id.to_string());
        }
        let latest = self
            .tile_by_session
            .get(session_id)
            .and_then(|tile| self.runtime_latest_run_by_tile.get(tile).cloned());
        let cancelable = [latest, self.runtime_session_runs.get(session_id).cloned()]
            .into_iter()
            .flatten()
            .find(|run| !self.run_is_terminal(run) && !self.runtime_superseded_runs.contains(run));
        if let Some(run) = cancelable {
            self.user_stopped_by_session.insert(session_id.to_string());
            self.quiet_stop_by_session.insert(session_id.to_string());
            if let Some(sender) = self.client.clone() {
                let tx = self.runtime_tx.clone();
                let run_for_tag = run.clone();
                Self::spawn_reply(
                    cx,
                    sender,
                    tx,
                    RuntimeOutcomeTag::Cancelled {
                        run: run_for_tag,
                        session: Some(session_id.to_string()),
                    },
                    move |sender| sender.cancel(&run),
                );
            }
            self.repaint(cx);
            return true;
        }
        // A busy session with no mapped durable run (a running subagent, or a
        // turn the GUI attached to without a run record, or a terminal run
        // whose session is still busy) stops through the harness itself: the
        // runtime interrupt routes a child through subagents/interruptByUser
        // and a chat through session/cancel.
        if !self.is_busy(session_id) {
            return false;
        }
        self.runtime_interrupt_session(session_id, cx)
    }

    /// Cancel the run of a draft tile that has no session id yet. The durable
    /// run (once admitted) is mapped by tile key; cancelling it settles before
    /// its session is even created when the harness start is still in flight.
    pub(super) fn runtime_cancel_draft_run(
        &mut self,
        tile_key: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(run) = self
            .runtime_latest_run_by_tile
            .get(tile_key)
            .cloned()
            .filter(|run| {
                !self.run_is_terminal(run) && !self.runtime_superseded_runs.contains(run)
            })
        else {
            return false;
        };
        if let Some(sender) = self.client.clone() {
            let tx = self.runtime_tx.clone();
            let run_for_tag = run.clone();
            Self::spawn_reply(
                cx,
                sender,
                tx,
                RuntimeOutcomeTag::Cancelled {
                    run: run_for_tag,
                    session: None,
                },
                move |sender| sender.cancel(&run),
            );
        }
        self.repaint(cx);
        true
    }

    /// Stop one busy session through the harness interrupt when no cancelable
    /// durable run is mapped. Also the fallback after a cancel reply reported
    /// `cancelled: false` for an already-terminal run.
    fn runtime_interrupt_session(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        self.user_stopped_by_session.insert(session_id.to_string());
        self.quiet_stop_by_session.insert(session_id.to_string());
        if let Some(sender) = self.client.clone() {
            let tx = self.runtime_tx.clone();
            let harness = self.session_harness(session_id);
            let mut params = json!({
                "harness": harness.as_str(),
                "session": session_id,
            });
            if let Some(directory) = self
                .runtime_session_workspace
                .get(session_id)
                .or_else(|| self.workspace_by_session.get(session_id))
            {
                params["directory"] = json!(directory);
            }
            Self::spawn_reply(
                cx,
                sender,
                tx,
                RuntimeOutcomeTag::Interrupted {
                    session: session_id.to_string(),
                },
                move |sender| sender.harness_call("interrupt", params),
            );
            self.repaint(cx);
            return true;
        }
        false
    }

    /// Explicit manual ask replies used by the runtime-mode UI branches.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn runtime_reply_ask(
        &mut self,
        kind: &'static str,
        id: &str,
        harness: &str,
        session: &str,
        harness_method: &str,
        params: Value,
        is_auto: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(sender) = self.client.clone() else {
            return;
        };
        let tx = self.runtime_tx.clone();
        let method = harness_method.to_string();
        let _ = (harness, session);
        Self::spawn_reply(
            cx,
            sender,
            tx,
            RuntimeOutcomeTag::AskReply {
                kind,
                id: id.to_string(),
                is_auto,
            },
            move |sender| sender.harness_call(&method, params),
        );
    }
}

#[allow(clippy::large_enum_variant)]
enum RuntimeOutcomeTag {
    Prompt {
        prompt: PendingPrompt,
    },
    Settings,
    AskReply {
        kind: &'static str,
        id: String,
        is_auto: bool,
    },
    Cancelled {
        run: String,
        session: Option<String>,
    },
    Interrupted {
        session: String,
    },
}

/// Cancels a run and waits, bounded, until the host calls it over.
fn stop_run(sender: &ClientSender, run: &str) -> Result<(), ClientError> {
    sender.cancel(run).recv_blocking()?;
    for _ in 0..50 {
        let record = sender.run(run).recv_blocking()?;
        if matches!(
            record.get("state").and_then(Value::as_str),
            Some("completed" | "failed" | "interrupted" | "cancelled")
        ) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(ClientError::Refused(
        "its agent did not stop in time".to_string(),
    ))
}

fn runtime_recovered_note(run: &str, state: &str, detail: &Value) -> String {
    let result = detail
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let error = detail
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match state {
        "completed" if !result.is_empty() => {
            format!("Recovered result from run {run}: {result}")
        }
        "completed" => format!("Recovered run {run}: completed while the window was away."),
        "interrupted" => {
            if error.is_empty() {
                format!("Recovered run {run}: interrupted before it finished.")
            } else {
                format!("Recovered run {run}: interrupted ({error}).")
            }
        }
        "cancelled" => format!("Recovered run {run}: cancelled."),
        "failed" => {
            if error.is_empty() {
                format!("Recovered run {run}: failed.")
            } else {
                format!("Recovered run {run}: failed ({error}).")
            }
        }
        other => format!("Recovered run {run}: {other}."),
    }
}

fn runtime_history_message_info(message: &Value, session_id: &str) -> Value {
    let mut info = json!({
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "sessionID": message.get("session").and_then(Value::as_str).unwrap_or(session_id),
        "role": message.get("role").cloned().unwrap_or(json!("assistant")),
        "time": {"created": message.get("created_ms").cloned().unwrap_or(json!(0))},
    });
    if let Some(completed) = message.get("completed_ms").and_then(Value::as_i64) {
        info["time"]["completed"] = json!(completed);
    }
    if let Some(provider) = message.get("provider").and_then(Value::as_str) {
        info["providerID"] = json!(provider);
    }
    if let Some(model) = message.get("model").and_then(Value::as_str) {
        info["modelID"] = json!(model);
    }
    // The effort tier: history carries it so a chat reopened from its own
    // transcript restores the variant it last ran on, not the global seed.
    if let Some(variant) = message
        .get("variant")
        .and_then(Value::as_str)
        .filter(|variant| !variant.is_empty())
    {
        info["variant"] = json!(variant);
    }
    if let Some(error) = message.get("error").and_then(Value::as_str) {
        info["error"] = json!({"data": {"message": error}});
    }
    if let Some(tokens) = message.get("tokens") {
        info["tokens"] = json!({
            "input": tokens.get("input").cloned().unwrap_or(json!(0)),
            "output": tokens.get("output").cloned().unwrap_or(json!(0)),
            "reasoning": tokens.get("reasoning").cloned().unwrap_or(json!(0)),
            "cache": {
                "read": tokens.get("cache_read").cloned().unwrap_or(json!(0)),
                "write": tokens.get("cache_write").cloned().unwrap_or(json!(0)),
            },
        });
    }
    if let Some(cost) = message.get("cost_micros").and_then(Value::as_i64) {
        info["cost"] = json!(cost as f64 / 1_000_000.0);
    }
    info
}

fn runtime_history_messages(value: &Value, session_id: &str) -> Vec<crate::oc::StoredMessage> {
    let mut stored = Vec::new();
    for item in value
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(message) = item.get("message") else {
            continue;
        };
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            continue;
        };
        let mut parts = Vec::new();
        for part in item
            .get("parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let data = json!({
                "id": part.get("id").cloned().unwrap_or(Value::Null),
                "message_id": id,
                "payload": part.get("payload").cloned().unwrap_or_else(|| json!({})),
            });
            parts.push(runtime_part_json(&json!({"session": session_id}), &data));
        }
        stored.push(crate::oc::StoredMessage {
            id: id.to_string(),
            role: message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant")
                .to_string(),
            created_ms: message
                .get("created_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            info: runtime_history_message_info(message, session_id),
            parts,
        });
    }
    stored
}

fn runtime_part_json(frame: &Value, data: &Value) -> Value {
    let payload = data.get("payload").cloned().unwrap_or_else(|| json!({}));
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("text");
    let session = frame.get("session").and_then(Value::as_str).unwrap_or("");
    let mut part = json!({
        "id": data.get("id").cloned().unwrap_or(Value::Null),
        "sessionID": session,
        "messageID": data.get("message_id").cloned().unwrap_or(Value::Null),
        "type": match kind {
            "step-start" => "step-start",
            "step-finish" => "step-finish",
            "reasoning" => "reasoning",
            "tool" => "tool",
            "file" => "file",
            _ => "text",
        },
    });
    match kind {
        "tool" => {
            part["tool"] = payload.get("name").cloned().unwrap_or(Value::Null);
            let wire_state = payload.get("state").cloned().unwrap_or_else(|| json!({}));
            let kind = wire_state
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let mut state = json!({"status": match kind {
                "completed" => "completed",
                "failed" => "error",
                "running" => "running",
                _ => "pending",
            }});
            if let Some(input) = payload.get("input") {
                state["input"] = input.clone();
            }
            if let Some(title) = payload.get("title") {
                state["title"] = title.clone();
            }
            if let Some(metadata) = payload.get("metadata") {
                state["metadata"] = metadata.clone();
            }
            if let Some(output) = wire_state.get("output") {
                state["output"] = output.clone();
            }
            if let Some(message) = wire_state.get("message") {
                state["error"] = message.clone();
            }
            part["state"] = state;
        }
        "file" => {
            part["url"] = payload.get("url").cloned().unwrap_or(Value::Null);
            part["filename"] = payload.get("filename").cloned().unwrap_or(Value::Null);
        }
        "text" | "reasoning" => {
            part["text"] = payload.get("text").cloned().unwrap_or(Value::Null);
        }
        _ => {}
    }
    part
}

#[cfg(test)]
mod prompt_rollback_tests {
    use super::*;
    use crate::store::test_support::{HomeGuard, lock_home, test_store};

    fn payload(text: &str, attempts: u32) -> PromptPayload {
        PromptPayload {
            text: text.to_string(),
            attachments: Vec::new(),
            model: None,
            variant: None,
            agent: None,
            attempts,
        }
    }

    /// A follow-up refused as `already running` must not wipe the original
    /// turn's Running state, retry payload or turn start. Only this attempt's
    /// optimistic bubble is retracted and the message returns to the queue.
    #[gpui_kit::gpui::test]
    fn busy_rejection_preserves_the_original_running_turn_state(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = test_store(cx);
        store.update(cx, |store, cx| {
            let key = store.seed_probe_tile("/tmp/work", "s-1", "Chat", Vec::new(), true, cx);
            // The original running turn's saved facts.
            let prior_payload = payload("original prompt", 2);
            store
                .last_prompt_by_session
                .insert("s-1".into(), prior_payload.clone());
            let prior_start = Instant::now() - Duration::from_secs(4);
            store.turn_start_by_session.insert("s-1".into(), prior_start);
            // What this optimistic follow-up dispatch overwrote them with.
            let user_key = store.next_key;
            store.next_key += 1;
            store.tile_by_key_mut(&key).unwrap().items.push(Arc::new(
                ChatItem::UserMessage {
                    key: user_key,
                    text: "follow-up".into(),
                    created_ms: 0,
                    attachments: Vec::new(),
                },
            ));
            let follow_up = payload("follow-up", 0);
            store
                .last_prompt_by_session
                .insert("s-1".into(), follow_up.clone());
            store
                .turn_start_by_session
                .insert("s-1".into(), Instant::now());
            store.set_running(Some("s-1"), true);
            let pending = PendingPrompt {
                request: RunPrompt::default(),
                resends: 0,
                tile_key: key.clone(),
                session: Some("s-1".into()),
                user_key: Some(user_key),
                payload: follow_up,
                prior_payload: Some(prior_payload),
                prior_turn_start: Some(prior_start),
                from_queue: true,
                previous_run: None,
                steer: false,
            };
            store.handle_rejected_prompt(
                pending,
                "unavailable: session s-1 in harness opencode is already running".into(),
                cx,
            );

            let tile = store.tile_by_key(&key).expect("tile");
            assert!(
                !tile
                    .items
                    .iter()
                    .any(|item| matches!(item.as_ref(), ChatItem::UserMessage { text, .. } if text == "follow-up")),
                "the refused optimistic bubble is retracted"
            );
            assert!(
                store.is_busy("s-1"),
                "the original running turn keeps its Running/Stop state"
            );
            let restored = store
                .last_prompt_by_session
                .get("s-1")
                .expect("the original retry payload survives");
            assert_eq!(restored.text, "original prompt");
            assert_eq!(restored.attempts, 2);
            assert_eq!(
                store.turn_start_by_session.get("s-1").copied(),
                Some(prior_start),
                "the original turn's start time is restored"
            );
            assert_eq!(store.queue.len(), 1);
            assert_eq!(store.queue[0].text, "follow-up");
            assert_eq!(store.queue[0].session_id, "s-1");
            assert_eq!(
                tile.queue_rows,
                vec![store.queue[0].key],
                "the refused prompt is visibly queued on its tile"
            );
            assert!(
                store.last_runtime_error.is_none(),
                "a concurrent busy refusal is not a red runtime error"
            );
            assert!(
                !tile.items.iter().any(|item| matches!(
                    item.as_ref(),
                    ChatItem::SystemNote { is_error: true, .. }
                )),
                "no error note is added for the still-running original turn"
            );
        });
    }
}
