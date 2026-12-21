//! T22 runtime-client mode for the Store.
//!
//! Production startup attaches the protocol-4 CLI runtime before the window
//! opens and constructs the Store with this mode. Commands go through the T21
//! adapter (`ClientSender`); runtime events arrive on the client lane and are
//! applied here (or pumped by the app). Legacy probe-only transport stays in
//! the old Store methods until T24 migrates those probes.

use super::*;
use crate::client::{
    ClientError, ClientEvent, ClientRuntime, ClientSender, ClientState, RunPrompt,
};
use crate::harness::HarnessId;
use serde_json::{Value, json};

impl Store {
    /// Construct the production store over an attached protocol-4 runtime.
    ///
    /// The legacy net lane is a closed dummy: no in-process runtime, harness,
    /// door or listener exists in this mode. The runtime's `settings`/`status`/
    /// `models`/`asks` snapshots initialize the store; UI presentation state
    /// (`ui.json`) is the only file the store may write.
    pub fn new_runtime(
        cx: &mut App,
        sender: ClientSender,
        runtime: ClientRuntime,
        flow_sender: crate::flow::FlowSender,
    ) -> Entity<Self> {
        // Reuse the legacy builder for the pure presentation fields, then
        // switch transport to the runtime client immediately. No legacy net
        // thread is started; the dummy lane has no receiver.
        let (net_tx, _net_rx) = async_channel::unbounded();
        let entity = Self::build(cx, crate::oc::NetSender(net_tx), flow_sender, true);
        let tx = entity.read(cx).runtime_tx.clone();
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
                            store.runtime_mode
                        })
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                }
            })
            .detach();
        });
        let _ = tx;
        entity
    }

    /// Whether this store is attached to the CLI-owned protocol-4 runtime.
    pub fn is_runtime_mode(&self) -> bool {
        self.runtime_mode
    }

    /// The client sender in runtime mode (for probes/UI actions).
    pub fn runtime_sender(&self) -> Option<ClientSender> {
        self.client.clone()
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
                    RuntimeOutcomeTag::Prompt { tile_key } => {
                        RuntimeOutcome::Prompt { tile_key, result }
                    }
                    RuntimeOutcomeTag::Settings => RuntimeOutcome::Settings { result },
                    RuntimeOutcomeTag::AskReply { kind, id, is_auto } => RuntimeOutcome::AskReply {
                        kind,
                        id,
                        is_auto,
                        result,
                    },
                    RuntimeOutcomeTag::Cancelled { run } => {
                        RuntimeOutcome::Cancelled { run, result }
                    }
                };
                let _ = tx.send_blocking(outcome);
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
                    Ok(value) => RuntimeOutcome::Models { result: Ok(value) },
                    Err(error) => RuntimeOutcome::Models { result: Err(error) },
                };
                let _ = tx.send_blocking(outcome);
                // The Chat defaults refresh control re-reads both catalogs:
                // model/variant rows and the selected harness's agent presets.
                // The protocol exposes the presets through the harness
                // namespace; keep them paired with the same refresh.
                let result = sender
                    .harness_call("agents", json!({"harness": harness_name}))
                    .recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Agents { result });
            });
    }

    fn bootstrap_runtime(&mut self, cx: &mut Context<Self>) {
        self.request_runtime_snapshots(cx);
    }

    /// Fetch status and snapshots on one worker in deterministic order:
    /// status first (external ownership known before filtering), subscribe
    /// before slow models/asks/runs fetches, runs last. Live Push/Ask events
    /// are buffered until the whole bundle is applied, then replayed in order.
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
                let result: Result<RuntimeSnapshots, String> = {
                    // Status first so external ownership is known before live
                    // pushes; subscribe before the slow models/asks/runs fetches
                    // so a run completing during reconciliation is not lost.
                    // Live pushes are buffered by the Store until this bundle
                    // (including runs) is applied and then replayed.
                    let settings = sender.settings().recv_blocking();
                    let status = sender.status().recv_blocking();
                    let subscribe = sender
                        .subscribe("gui", crate::client::SubscriptionFilter::default())
                        .recv_blocking();
                    let models = sender.models(None, false).recv_blocking();
                    let asks = sender.asks().recv_blocking();
                    let runs = sender.runs(Some(100)).recv_blocking();
                    Ok(RuntimeSnapshots {
                        subscribe,
                        settings,
                        status,
                        models,
                        asks,
                        runs,
                    })
                };
                let _ = tx.send_blocking(RuntimeOutcome::Snapshots { result });
            });
    }

    /// Save all settings through the runtime in runtime mode. Legacy probes
    /// keep the old direct writer until T24; production never calls it.
    pub fn save_settings(&mut self, cx: &mut Context<Self>) {
        if self.runtime_mode {
            self.request_settings(cx, true);
        } else {
            self.settings.save();
        }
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

    /// Test seam: let the runtime send path exercise the legacy worktree
    /// prepare step for a probe that pins the worktree UI state machine until
    /// T24b gives the GUI a runtime-safe worktree worker.
    #[doc(hidden)]
    pub fn probe_enable_worktree_prepare(&mut self) {
        self.probe_worktree_prepare = true;
    }

    pub(super) fn runtime_fail(&mut self, detail: impl Into<String>, cx: &mut Context<Self>) {
        let detail = detail.into();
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
            RuntimeOutcome::Prompt { tile_key, result } => match result {
                Ok(value) => {
                    let run = value
                        .get("run")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if run.is_empty() {
                        return;
                    }
                    let entry = self.runtime_runs.entry(run.clone()).or_default();
                    let known_session = entry.session.clone();
                    let known_workspace = entry.workspace.clone();
                    entry.tile_key = tile_key.clone();
                    self.runtime_latest_run_by_tile
                        .insert(tile_key.clone(), run.clone());
                    self.runtime_tile_runs.insert(run.clone(), tile_key.clone());
                    if let Some(session) = known_session {
                        self.runtime_session_runs.insert(session.clone(), run);
                        let has_session = self
                            .tile_by_key(&tile_key)
                            .is_some_and(|tile| tile.session_id.is_some());
                        if !has_session {
                            let harness = self
                                .tile_by_key(&tile_key)
                                .map(|tile| tile.harness.clone())
                                .unwrap_or_else(|| self.settings.default_harness_id());
                            if let Some(tile) = self.tile_by_key_mut(&tile_key) {
                                tile.session_id = Some(session.clone());
                            }
                            self.tile_by_session
                                .insert(session.clone(), tile_key.clone());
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
                        }
                    }
                }
                Err(error) => {
                    if let Some(tile) = self.tile_by_key(&tile_key) {
                        let key = tile.key.clone();
                        self.tile_note(
                            &key,
                            &format!("Prompt was not accepted: {error}"),
                            true,
                            cx,
                        );
                    }
                    self.runtime_fail(error.to_string(), cx);
                }
            },
            RuntimeOutcome::Settings { result } => self.runtime_apply_settings_result(result, cx),
            RuntimeOutcome::Models { result } => match result {
                Ok(value) => self.runtime_apply_models(&value, cx),
                Err(error) => self.runtime_fail(format!("models failed: {error}"), cx),
            },
            RuntimeOutcome::Agents { result } => match result {
                Ok(value) => {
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
                    self.on_net_event(UiEvent::AgentsLoaded { result: Ok(agents) }, cx);
                }
                Err(error) => self.runtime_fail(format!("agents failed: {error}"), cx),
            },
            RuntimeOutcome::AskReply {
                kind,
                id,
                is_auto,
                result,
            } => match result {
                Ok(_) => match kind {
                    "permission" => self.resolve_permission(&id, "answered".into(), is_auto),
                    _ => self.resolve_question(&id, "answered"),
                },
                Err(error) => self.runtime_ask_reply_failed(kind, &id, &error.to_string(), cx),
            },
            RuntimeOutcome::Cancelled { run, result } => {
                if let Err(error) = result {
                    self.runtime_fail(format!("cancel {run} failed: {error}"), cx);
                }
            }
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
                    self.on_net_event(
                        UiEvent::MessagesLoaded {
                            ws_key: path,
                            session_id: session_id.clone(),
                            result: Ok(messages),
                        },
                        cx,
                    );
                    for (text, failed) in notes {
                        if let Some(tile_key) = self.tile_by_session.get(&session_id).cloned() {
                            self.tile_note(&tile_key, &text, failed, cx);
                        }
                    }
                }
                Err(error) => {
                    self.runtime_opening_sessions.remove(&session_id);
                    self.runtime_fail(format!("chat open failed: {error}"), cx);
                }
            },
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
                let detail = result.unwrap_or_else(|_| {
                    if fallback_error.is_empty() {
                        json!({})
                    } else {
                        json!({"error": fallback_error})
                    }
                });
                let text = runtime_recovered_note(&run, &state, &detail);
                let failed = matches!(state.as_str(), "failed" | "interrupted" | "cancelled");
                self.runtime_recovered_note(&session, &text, failed, cx);
            }
            RuntimeOutcome::Snapshots { result } => match result {
                Ok(snapshots) => {
                    if let Err(error) = snapshots.subscribe {
                        self.runtime_fail(format!("subscribe failed: {error}"), cx);
                    }
                    self.runtime_apply_settings_result(snapshots.settings, cx);
                    match snapshots.status {
                        Ok(value) => self.runtime_apply_status(&value, cx),
                        Err(error) => self.runtime_fail(format!("status failed: {error}"), cx),
                    }
                    match snapshots.models {
                        Ok(value) => self.runtime_apply_models(&value, cx),
                        Err(error) => self.runtime_fail(format!("models failed: {error}"), cx),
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
                }
                Err(error) => {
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
                    self.runtime_fail(error, cx);
                }
            },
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
            if !session.is_empty() && seen_sessions.insert(session.clone()) {
                self.runtime_session_runs
                    .insert(session.clone(), id.to_string());
                if let Some(tile_key) = self.tile_by_session.get(&session).cloned() {
                    self.runtime_latest_run_by_tile
                        .insert(tile_key.clone(), id.to_string());
                    self.runtime_tile_runs.insert(id.to_string(), tile_key);
                }
            }
            if matches!(
                state.as_str(),
                "completed" | "failed" | "interrupted" | "cancelled"
            ) && !session.is_empty()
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

    fn runtime_recovered_note(
        &mut self,
        session: &str,
        text: &str,
        failed: bool,
        cx: &mut Context<Self>,
    ) {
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
            return;
        }
        if self.workspace_visible_session(session) {
            // Closed but visible chat: keep the recovered note until its tile is
            // opened; an already-saved open chat is fetched right away.
            self.runtime_recovered_notes
                .entry(session.to_string())
                .or_default()
                .push((text.to_string(), failed));
            if self.workspace_open_session(session) {
                self.runtime_open_session(session, cx);
            }
        } else {
            let _ = self.runtime_recovered_notes.remove(session);
        }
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
        }
    }

    fn runtime_on_reattached(&mut self, cx: &mut Context<Self>) {
        self.runtime_intentional_shutdown = false;
        self.runtime_ensure_attempts = 0;
        self.runtime_ensuring = false;
        self.request_runtime_snapshots(cx);
    }

    #[allow(clippy::type_complexity)]
    fn runtime_apply_status(&mut self, value: &Value, cx: &mut Context<Self>) {
        let Some(workspaces) = value.get("workspaces").and_then(Value::as_array) else {
            return;
        };
        let mut active_sessions: HashSet<String> = HashSet::new();
        let mut changes: Vec<(String, Vec<(String, String, HarnessId, bool)>)> = Vec::new();
        for workspace in workspaces {
            let Some(path) = workspace.get("path").and_then(Value::as_str) else {
                continue;
            };
            let mut rows: Vec<(String, String, HarnessId, bool)> = Vec::new();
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
                    }
                    continue;
                }
                let Some(id) = session.get("id").and_then(Value::as_str) else {
                    continue;
                };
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
                let running = session
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.runtime_origin_sessions.insert(id.to_string());
                rows.push((id.to_string(), title, harness, running));
                active_sessions.insert(id.to_string());
            }
            changes.push((path.to_string(), rows));
        }
        let mut changed = false;
        for (path, rows) in changes {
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
            let mut ids = Vec::new();
            let mut chats = Vec::new();
            for (id, title, harness, running) in &rows {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
                self.workspace_by_session.insert(id.clone(), path.clone());
                self.runtime_session_workspace
                    .insert(id.clone(), path.clone());
                self.title_by_session.insert(id.clone(), title.clone());
                self.ui
                    .harness_by_session
                    .insert(id.clone(), harness.clone());
                chats.push(SessionItem {
                    id: id.clone(),
                    title: title.clone(),
                    updated_ms: 0,
                    created_ms: 0,
                    is_pinned: self.ui.pins.contains_key(id),
                    is_selected: self
                        .focused_tile
                        .as_deref()
                        .and_then(|key| self.tile_by_key(key))
                        .and_then(|tile| tile.session_id.as_deref())
                        == Some(id.as_str()),
                    is_running: *running || self.running_by_session.contains(id),
                    is_editing: false,
                    draft_title: String::new(),
                });
                // Seed the running set from the authoritative list as well.
                if !self.turn_start_by_session.contains_key(id) {
                    self.set_running(Some(id), *running);
                }
            }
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
        self.sync_run_rows();
        if changed {
            self.save_state();
        }
        if self.runtime_mode {
            self.restore_previous_session(cx);
        }
        self.repaint(cx);
    }

    fn runtime_apply_models(&mut self, value: &Value, cx: &mut Context<Self>) {
        let mut models = Vec::new();
        let mut infos = Vec::new();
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
        if !models.is_empty() {
            self.models = models;
        }
        if !infos.is_empty() {
            self.model_infos = infos;
            self.variants_by_model = variants;
            self.context_limit_by_model = limits;
        }
        self.models_refreshing = None;
        self.repaint(cx);
    }

    fn spec_harness(&self, harness: &str) -> HarnessId {
        HarnessId::new(harness)
    }

    fn runtime_ws_key(&self, harness: &str, session: Option<&str>) -> String {
        let harness = self.spec_harness(harness);
        if crate::harness::shared_server(&harness) {
            return self.shared_key();
        }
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
            || session.is_some_and(|session| self.runtime_external_sessions.contains(session))
        {
            return;
        }
        let state = frame.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "completed" | "failed" | "interrupted" | "cancelled") {
            self.runtime_seen_runs.insert(run.to_string());
            // A terminal frame that raced snapshot reconciliation was buffered
            // and replayed: surface its result/reason as a recovered note when
            // no live transcript stream was observed for it.
            if self.runtime_replaying_pushes
                && !self.runtime_recovered_runs.contains(run)
                && let Some(session) = session
            {
                let result = frame.get("result").and_then(Value::as_str).unwrap_or("");
                let error = frame.get("error").and_then(Value::as_str).unwrap_or("");
                if !result.is_empty() || !error.is_empty() {
                    self.runtime_recovered_runs.insert(run.to_string());
                    let detail = json!({"result": result, "error": error});
                    let text = runtime_recovered_note(run, state, &detail);
                    let failed = matches!(state, "failed" | "interrupted" | "cancelled");
                    self.runtime_recovered_note(session, &text, failed, cx);
                }
            }
        }
        let tile_key = self
            .runtime_tile_runs
            .get(run)
            .cloned()
            .or_else(|| {
                self.runtime_runs
                    .get(run)
                    .map(|entry| entry.tile_key.clone())
            })
            .filter(|key| !key.is_empty())
            .or_else(|| session.and_then(|session| self.tile_by_session.get(session).cloned()));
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
                    self.tile_by_session
                        .insert(session.to_string(), tile_key.clone());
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
            }
            self.set_running(session, matches!(state, "queued" | "running" | "waiting"));
            self.sync_run_rows();
            self.repaint(cx);
        } else if let Some(session) = session {
            let entry = self.runtime_runs.entry(run.to_string()).or_default();
            entry.session = Some(session.to_string());
            if let Some(workspace) = workspace {
                entry.workspace = Some(workspace.to_string());
            }
        }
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
                    let label = if auto { "auto-allowed" } else { "answered" };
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
            if !self.workspaces.iter().any(|w| w.folder_path() == directory) {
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
                self.on_permission_asked(&data, true, cx);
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
        let countdown = ask.get("auto_countdown").and_then(Value::as_i64);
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
        let harness = frame
            .get("harness")
            .and_then(Value::as_str)
            .unwrap_or("opencode");
        let session = frame.get("session").and_then(Value::as_str);
        if session.is_some_and(|session| self.runtime_external_sessions.contains(session)) {
            return;
        }
        let data = frame.get("data").cloned().unwrap_or_else(|| json!({}));
        let ws_key = self.runtime_ws_key(harness, session);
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
                self.on_net_event(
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
            "permission-asked" => json!({"type": "permission.v2.asked", "properties": {
                "id": data.get("id").cloned().unwrap_or(Value::Null),
                "sessionID": session.unwrap_or_default(),
                "action": data.get("action").cloned().unwrap_or(Value::Null),
                "resources": data.get("resources").cloned().unwrap_or_else(|| json!([])),
                "metadata": {
                    "command": data.get("message").cloned().unwrap_or(Value::Null),
                    "diff": data.get("diff").cloned().unwrap_or(Value::Null),
                },
            }}),
            "question-asked" => {
                let questions: Vec<Value> = data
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
                json!({"type": "question.asked", "properties": {
                    "id": data.get("id").cloned().unwrap_or(Value::Null),
                    "sessionID": session.unwrap_or_default(),
                    "questions": questions,
                }})
            }
            "question-resolved" => {
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    self.resolve_question(
                        id,
                        data.get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("answered"),
                    );
                    self.repaint(cx);
                }
                return;
            }
            _ => return,
        };
        self.handle_stream_event(&ws_key, &event, cx);
    }

    /// Apply one unsolicited protocol-4 event (called by the app pump).
    pub fn on_runtime_event(&mut self, event: ClientEvent, cx: &mut Context<Self>) {
        match event {
            ClientEvent::State(ClientState::Disconnected { reason }) => {
                self.runtime_attached = false;
                self.last_runtime_error = Some(reason.clone());
                self.announce(
                    &format!("Warp Agent runtime disconnected: {reason}"),
                    true,
                    cx,
                );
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
                self.last_runtime_error = Some("the Warp Agent host shut down".into());
            }
            ClientEvent::State(ClientState::Timeout) => {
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
                self.last_runtime_error =
                    Some(reason.unwrap_or_else(|| "the Warp Agent host shut down".into()));
            }
        }
    }

    fn runtime_gui_new_chat(
        &mut self,
        workspace: &str,
        prefill: String,
        auto_send: bool,
        model: crate::ipc::DoorModel,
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
        self.ipc_seed_tile(&tile_key, prefill, model);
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
                let model = crate::ipc::DoorModel {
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

    /// Open a runtime-owned chat: fetch its transcript through the runtime
    /// harness namespace (never a dead legacy GetMessages/start-server path).
    pub(super) fn runtime_open_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(tile_key) = self.tile_by_session.get(session_id).cloned() {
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
        if text.is_empty() {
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
        if self.worktree_guard(tile_key, cx) {
            return;
        }
        if self.probe_worktree_prepare && self.worktree_prepare(tile_key, cx) {
            return;
        }
        let existing_session = self
            .tile_by_key(tile_key)
            .and_then(|tile| tile.session_id.clone());
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let workspace = self
            .draft_workspace(tile_key)
            .or_else(|| self.tile_ws_key(tile_key))
            .or_else(|| self.selected_workspace.clone());
        let harness = tile.harness.clone();
        let choice = super::chat_flow::attached_choice(tile);
        let _attachments = std::mem::take(&mut self.tile_by_key_mut(tile_key).unwrap().attachments);
        let key = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.items.push(Arc::new(ChatItem::UserMessage {
                key,
                text: text.clone(),
                created_ms: 0,
            }));
            tile.input.clear();
            tile.history_index = 0;
        }
        self.record_prompt(&text);
        let session = existing_session.clone();
        let tile_key_string = tile_key.to_string();
        let request = RunPrompt {
            prompt: text,
            workspace: workspace.clone(),
            session: session.clone(),
            harness: Some(harness.as_str().to_string()),
            model: choice.model,
            variant: choice.variant,
            agent: choice.agent,
            background: false,
            idempotency: Some(format!("gui-{}-{}", std::process::id(), key)),
        };
        if let Some(session) = &session {
            self.set_running(Some(session), true);
            self.turn_start_by_session
                .insert(session.clone(), Instant::now());
        }
        if let Some(sender) = self.client.clone() {
            let tx = self.runtime_tx.clone();
            Self::spawn_reply(
                cx,
                sender,
                tx,
                RuntimeOutcomeTag::Prompt {
                    tile_key: tile_key_string,
                },
                move |sender| sender.run_prompt(request),
            );
        }
        self.repaint(cx);
    }

    pub(super) fn runtime_cancel_session(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let latest = self
            .tile_by_session
            .get(session_id)
            .and_then(|tile| self.runtime_latest_run_by_tile.get(tile).cloned());
        let Some(run) = latest.or_else(|| self.runtime_session_runs.get(session_id).cloned())
        else {
            return true;
        };
        self.user_stopped_by_session.insert(session_id.to_string());
        if let Some(sender) = self.client.clone() {
            let tx = self.runtime_tx.clone();
            let run_for_tag = run.clone();
            Self::spawn_reply(
                cx,
                sender,
                tx,
                RuntimeOutcomeTag::Cancelled { run: run_for_tag },
                move |sender| sender.cancel(&run),
            );
        }
        self.repaint(cx);
        true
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

enum RuntimeOutcomeTag {
    Prompt {
        tile_key: String,
    },
    Settings,
    AskReply {
        kind: &'static str,
        id: String,
        is_auto: bool,
    },
    Cancelled {
        run: String,
    },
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
            let state = payload.get("state").cloned().unwrap_or_else(|| json!({}));
            let kind = state
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let mut legacy = json!({"status": match kind {
                "completed" => "completed",
                "failed" => "error",
                "running" => "running",
                _ => "pending",
            }});
            if let Some(input) = payload.get("input") {
                legacy["input"] = input.clone();
            }
            if let Some(title) = payload.get("title") {
                legacy["title"] = title.clone();
            }
            if let Some(metadata) = payload.get("metadata") {
                legacy["metadata"] = metadata.clone();
            }
            if let Some(output) = state.get("output") {
                legacy["output"] = output.clone();
            }
            if let Some(message) = state.get("message") {
                legacy["error"] = message.clone();
            }
            part["state"] = legacy;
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
