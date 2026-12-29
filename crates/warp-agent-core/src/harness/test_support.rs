//! Test doubles for the harness seam.
//!
//! Unit tests and integration probes use the fake to drive the store and the
//! views without a network or a child process.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender, unbounded};

use super::interface::Harness;
use super::types::*;

/// A log of the threads on which a fake's adapter calls ran: `(call, thread)`.
pub type FakeCallThreadLog = Arc<std::sync::Mutex<Vec<(&'static str, std::thread::ThreadId)>>>;

/// A gate a fake's `stop` waits on: it signals `entered` and returns only
/// after the test sends on `release`. It lets a probe hold a stop in flight
/// while it emits an event, proving the pump cannot publish after that point.
pub struct FakeStopGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `create_session` waits on: it signals `entered` and returns
/// only after the test sends on `release`, so a probe can hold session creation
/// in flight while it cancels the run.
pub struct FakeCreateGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `reply_permission`/`reply_form` waits on: it signals
/// `entered` and returns only after the test sends on `release`.
pub struct FakeReplyGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `interrupt` waits on: it signals `entered` and returns
/// only after the test sends on `release`.
pub struct FakeInterruptGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `observe_turn` waits on: it signals `entered` and returns
/// only after the test sends on `release`.
pub struct FakeObserveGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `send_prompt` waits on after recording the send call: a
/// probe can hold an in-flight prompt send while shutdown starts.
pub struct FakeSendGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A gate a fake's `start` waits on: it signals `entered` and returns only
/// after the test sends on `release`, so a probe can hold one cold start in
/// flight while other callers arrive.
pub struct FakeStartGate {
    pub entered: Sender<()>,
    pub release: Receiver<()>,
}

/// A harness that records lifecycle calls, can be scripted with events and
/// answers every unsupported operation with a typed `Unsupported`.
///
/// Catalogs, sessions and a transcript can be seeded so the net thread's
/// request dispatch is testable without a protocol.
#[derive(Default)]
pub struct FakeHarness {
    id: HarnessId,
    tx: Option<Sender<HarnessEvent>>,
    rx: Option<Receiver<HarnessEvent>>,
    started: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    scope: Option<PathBuf>,
    start_error: Option<HarnessError>,
    stop_errors: Vec<HarnessError>,
    stop_gate: Option<FakeStopGate>,
    start_gate: Option<FakeStartGate>,
    create_error: Option<HarnessError>,
    send_error: Option<HarnessError>,
    interrupt_error: Option<HarnessError>,
    interrupt_failures: Arc<Mutex<VecDeque<HarnessError>>>,
    interrupt_gate: Option<FakeInterruptGate>,
    delete_error: Option<HarnessError>,
    permission_reply_error: Option<HarnessError>,
    form_reply_error: Option<HarnessError>,
    create_gate: Option<FakeCreateGate>,
    reply_gate: Option<FakeReplyGate>,
    observe_gate: Option<FakeObserveGate>,
    send_gate: Option<FakeSendGate>,
    turn_observations: Arc<Mutex<VecDeque<Result<TurnObservation, HarnessError>>>>,
    probe_observations: Arc<Mutex<VecDeque<Result<TurnObservation, HarnessError>>>>,
    probe_fallback: Arc<Mutex<Option<Result<TurnObservation, HarnessError>>>>,
    probe_progress: Arc<Mutex<VecDeque<Option<String>>>>,
    managed_child: Option<HarnessReattach>,
    reattach_health: Option<bool>,
    call_threads: Option<FakeCallThreadLog>,
    script: Vec<HarnessEvent>,
    sessions: Vec<SessionSummary>,
    models: Vec<Model>,
    commands: Vec<Command>,
    skills: Vec<Skill>,
    transcript: Vec<HistoryMessage>,
    mcp: Vec<McpServer>,
    files: Vec<String>,
    /// Every prompt the fake accepted, in order.
    pub prompts: Arc<std::sync::Mutex<Vec<Prompt>>>,
    /// Every command the fake accepted, in order.
    pub commands_run: Arc<std::sync::Mutex<Vec<CommandRun>>>,
    /// Every create_session spec, in order.
    pub create_calls: Arc<std::sync::Mutex<Vec<NewSession>>>,
    /// Every send_prompt call as `(session, prompt)`, in order.
    pub prompt_calls: Arc<std::sync::Mutex<Vec<(SessionId, Prompt)>>>,
    /// Every interrupt call, in order.
    pub interrupts: Arc<std::sync::Mutex<Vec<SessionId>>>,
    /// Every delete_session call, in order.
    pub deleted_sessions: Arc<std::sync::Mutex<Vec<SessionId>>>,
    /// Every reply_permission call as `(session, request, decision)`.
    pub permission_replies: Arc<std::sync::Mutex<Vec<(SessionId, String, PermissionDecision)>>>,
    /// Every reply_form call as `(session, form, answer)`.
    pub form_replies: Arc<std::sync::Mutex<Vec<(SessionId, String, FormAnswer)>>>,
    /// Every observe_turn call with its prompt candidate texts.
    pub observe_requests: Arc<Mutex<Vec<(SessionId, TurnObservationRequest)>>>,
}

impl FakeHarness {
    pub fn new(id: &str) -> Self {
        let mut harness = Self {
            id: HarnessId::new(id),
            ..Self::default()
        };
        harness.install_channel();
        harness
    }

    pub fn with_flags(id: &str, started: Arc<AtomicBool>, stopped: Arc<AtomicBool>) -> Self {
        let mut harness = Self::new(id);
        harness.started = started;
        harness.stopped = stopped;
        harness
    }

    /// Give the fake the workspace directory a per-workspace harness reports.
    pub fn scoped(mut self, directory: impl Into<PathBuf>) -> Self {
        self.scope = Some(directory.into());
        self
    }

    /// Seed one session summary, chainable after any constructor.
    pub fn seed_session(mut self, session: SessionSummary) -> Self {
        self.sessions.push(session);
        self
    }

    /// Seed the model catalog, chainable after any constructor.
    pub fn seed_models(mut self, models: Vec<Model>) -> Self {
        self.models = models;
        self
    }

    /// Make every `start` return this error without marking the fake started.
    pub fn failing_start(mut self, error: HarnessError) -> Self {
        self.start_error = Some(error);
        self
    }

    /// Make the next `stop` calls fail with these errors, in order; once they
    /// are spent `stop` succeeds. A failed stop does not mark the fake stopped.
    pub fn failing_stop(mut self, errors: impl IntoIterator<Item = HarnessError>) -> Self {
        self.stop_errors = errors.into_iter().collect();
        self
    }

    /// Hold `stop` until the gate is released; a failed stop's error lands
    /// after the gate so a probe can control when the attempt finishes.
    pub fn with_stop_gate(mut self, gate: FakeStopGate) -> Self {
        self.stop_gate = Some(gate);
        self
    }

    /// Hold `start` until the probe releases it, signalling each entry.
    pub fn with_start_gate(mut self, gate: FakeStartGate) -> Self {
        self.start_gate = Some(gate);
        self
    }

    /// Make `create_session` return this error unless a create gate is used.
    pub fn failing_create(mut self, error: HarnessError) -> Self {
        self.create_error = Some(error);
        self
    }

    /// Make `send_prompt` return this error without emitting scripted events.
    pub fn failing_send(mut self, error: HarnessError) -> Self {
        self.send_error = Some(error);
        self
    }

    /// Make `interrupt` return this error after recording the call.
    pub fn failing_interrupt(mut self, error: HarnessError) -> Self {
        self.interrupt_error = Some(error);
        self
    }

    /// Fail the next `count` `interrupt` calls with `error`, then succeed.
    pub fn failing_next_interrupts(self, count: usize, error: HarnessError) -> Self {
        {
            let mut queue = self.interrupt_failures.lock().expect("interrupt failures");
            for _ in 0..count {
                queue.push_back(error.clone());
            }
        }
        self
    }

    /// Hold `interrupt` after recording the call until the gate is released.
    pub fn with_interrupt_gate(mut self, gate: FakeInterruptGate) -> Self {
        self.interrupt_gate = Some(gate);
        self
    }

    /// Make `delete_session` return this error after recording the call.
    pub fn failing_delete(mut self, error: HarnessError) -> Self {
        self.delete_error = Some(error);
        self
    }

    /// Make `reply_permission` return this error after recording the attempt.
    pub fn failing_permission_reply(mut self, error: HarnessError) -> Self {
        self.permission_reply_error = Some(error);
        self
    }

    /// Make `reply_form` return this error after recording the attempt.
    pub fn failing_form_reply(mut self, error: HarnessError) -> Self {
        self.form_reply_error = Some(error);
        self
    }

    /// Hold `create_session` until the gate is released.
    pub fn with_create_gate(mut self, gate: FakeCreateGate) -> Self {
        self.create_gate = Some(gate);
        self
    }

    /// Hold permission/form replies until the gate is released.
    pub fn with_reply_gate(mut self, gate: FakeReplyGate) -> Self {
        self.reply_gate = Some(gate);
        self
    }

    /// Hold `observe_turn` until the gate is released.
    pub fn with_observation_gate(mut self, gate: FakeObserveGate) -> Self {
        self.observe_gate = Some(gate);
        self
    }

    /// Hold `send_prompt` after recording the call until the gate is released.
    pub fn with_send_gate(mut self, gate: FakeSendGate) -> Self {
        self.send_gate = Some(gate);
        self
    }

    /// Report this managed-child attachment from `managed_child()` and from
    /// the reattach seam's own identity/endpoint check.
    pub fn with_managed_child(mut self, reattach: HarnessReattach) -> Self {
        self.managed_child = Some(reattach);
        self
    }

    /// Model adapter-owned adoption health/auth verification: a false value
    /// makes `start` reject the reattach without spawning.
    pub fn with_reattach_health(mut self, healthy: bool) -> Self {
        self.reattach_health = Some(healthy);
        self
    }

    /// Script the next `observe_turn` result.
    pub fn with_turn_observation(self, observation: TurnObservation) -> Self {
        self.turn_observations
            .lock()
            .expect("turn observations")
            .push_back(Ok(observation));
        self
    }

    /// Script several `observe_turn` results in order.
    pub fn with_turn_observations(
        self,
        observations: impl IntoIterator<Item = TurnObservation>,
    ) -> Self {
        {
            let mut queue = self.turn_observations.lock().expect("turn observations");
            for observation in observations {
                queue.push_back(Ok(observation));
            }
        }
        self
    }

    /// Script the next `observe_turn` error.
    pub fn with_turn_observation_error(self, error: HarnessError) -> Self {
        self.turn_observations
            .lock()
            .expect("turn observations")
            .push_back(Err(error));
        self
    }

    /// Script the next live `probe_active_turn` result.
    pub fn with_probe_observation(self, observation: TurnObservation) -> Self {
        self.probe_observations
            .lock()
            .expect("probe observations")
            .push_back(Ok(observation));
        self
    }

    /// Script several live `probe_active_turn` results in order.
    pub fn with_probe_observations(
        self,
        observations: impl IntoIterator<Item = TurnObservation>,
    ) -> Self {
        {
            let mut queue = self.probe_observations.lock().expect("probe observations");
            for observation in observations {
                queue.push_back(Ok(observation));
            }
        }
        self
    }

    /// Script the next live `probe_active_turn` error.
    pub fn with_probe_observation_error(self, error: HarnessError) -> Self {
        self.probe_observations
            .lock()
            .expect("probe observations")
            .push_back(Err(error));
        self
    }

    /// Result returned once the scripted `probe_observations` queue is empty
    /// (or immediately when it is empty); `None` keeps the default `Unsupported`.
    pub fn with_probe_fallback_observation(self, observation: TurnObservation) -> Self {
        *self.probe_fallback.lock().expect("probe fallback") = Some(Ok(observation));
        self
    }

    /// Script the fresh transcript progress token paired with each live probe.
    pub fn with_probe_progress(self, progress: impl IntoIterator<Item = Option<String>>) -> Self {
        {
            let mut queue = self.probe_progress.lock().expect("probe progress");
            for token in progress {
                queue.push_back(token);
            }
        }
        self
    }

    /// Record the thread every health/events/start/stop call ran on.
    pub fn record_call_threads(mut self, log: FakeCallThreadLog) -> Self {
        self.call_threads = Some(log);
        self
    }

    /// A clone of the fake's event channel sender, for a probe that emits
    /// events directly instead of through a scripted prompt.
    pub fn event_sender(&self) -> Sender<HarnessEvent> {
        self.tx.clone().expect("a fake always has an event channel")
    }

    fn record_thread(&self, call: &'static str) {
        if let Some(log) = &self.call_threads
            && let Ok(mut log) = log.lock()
        {
            log.push((call, std::thread::current().id()));
        }
    }

    fn wait_reply_gate(&self) {
        if let Some(gate) = &self.reply_gate {
            let _ = gate.entered.send_blocking(());
            let _ = gate.release.recv_blocking();
        }
    }

    /// A fake whose `send_prompt` emits these events in order.
    pub fn with_script(id: &str, script: Vec<HarnessEvent>) -> Self {
        Self::new(id).scripted(script)
    }

    /// Make the fake emit these events when it accepts a prompt.
    pub fn scripted(mut self, script: Vec<HarnessEvent>) -> Self {
        self.script = script;
        self
    }

    pub fn with_sessions(id: &str, sessions: Vec<SessionSummary>) -> Self {
        let mut fake = Self::new(id);
        fake.sessions = sessions;
        fake
    }

    pub fn with_models(id: &str, models: Vec<Model>) -> Self {
        let mut fake = Self::new(id);
        fake.models = models;
        fake
    }

    pub fn with_commands(id: &str, commands: Vec<Command>, skills: Vec<Skill>) -> Self {
        let mut fake = Self::new(id);
        fake.commands = commands;
        fake.skills = skills;
        fake
    }

    pub fn with_transcript(id: &str, transcript: Vec<HistoryMessage>) -> Self {
        let mut fake = Self::new(id);
        fake.transcript = transcript;
        fake
    }

    pub fn with_mcp(id: &str, mcp: Vec<McpServer>) -> Self {
        let mut fake = Self::new(id);
        fake.mcp = mcp;
        fake
    }

    pub fn with_files(id: &str, files: Vec<String>) -> Self {
        let mut fake = Self::new(id);
        fake.files = files;
        fake
    }

    pub fn with_created_session(id: &str, session: SessionSummary) -> Self {
        let mut fake = Self::new(id);
        fake.sessions = vec![session];
        fake
    }

    fn install_channel(&mut self) {
        if self.rx.is_none() {
            let (tx, rx) = unbounded();
            self.tx = Some(tx);
            self.rx = Some(rx);
        }
    }
}

macro_rules! impl_fake_harness {
    ($($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty;)*) => {
        impl Harness for FakeHarness {
            fn id(&self) -> HarnessId {
                self.id.clone()
            }

            fn scope(&self) -> Option<PathBuf> {
                self.scope.clone()
            }

            fn health(&self) -> HarnessHealth {
                self.record_thread("health");
                HarnessHealth::ready()
            }

            fn start(&mut self) -> Result<(), HarnessError> {
                self.record_thread("start");
                if let Some(gate) = &self.start_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                if self.reattach_health == Some(false) {
                    return Err(HarnessError::Unavailable(
                        "adopted managed child failed health verification".into(),
                    ));
                }
                if let Some(error) = &self.start_error {
                    return Err(error.clone());
                }
                self.started.store(true, Ordering::SeqCst);
                Ok(())
            }

            fn stop(&mut self) -> Result<(), HarnessError> {
                self.record_thread("stop");
                if let Some(gate) = &self.stop_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                if !self.stop_errors.is_empty() {
                    return Err(self.stop_errors.remove(0));
                }
                self.stopped.store(true, Ordering::SeqCst);
                Ok(())
            }

            fn events(&self) -> Receiver<HarnessEvent> {
                self.record_thread("events");
                self.rx
                    .clone()
                    .expect("a fake always has an event channel")
            }

            fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
                Ok(self.sessions.clone())
            }

            fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
                Ok(self.models.clone())
            }

            fn commands(
                &mut self,
                _session: Option<&SessionId>,
            ) -> Result<Vec<Command>, HarnessError> {
                Ok(self.commands.clone())
            }

            fn skills(
                &mut self,
                _session: Option<&SessionId>,
            ) -> Result<Vec<Skill>, HarnessError> {
                Ok(self.skills.clone())
            }

            fn transcript(
                &mut self,
                _session: &SessionId,
            ) -> Result<Vec<HistoryMessage>, HarnessError> {
                Ok(self.transcript.clone())
            }

            fn observe_turn(
                &mut self,
                session: &SessionId,
                request: &TurnObservationRequest,
            ) -> Result<TurnObservation, HarnessError> {
                self.record_thread("observe_turn");
                self.observe_requests
                    .lock()
                    .expect("observe requests")
                    .push((session.clone(), request.clone()));
                if let Some(gate) = &self.observe_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                let next = self
                    .turn_observations
                    .lock()
                    .expect("turn observations")
                    .pop_front();
                next.unwrap_or_else(|| Ok(TurnObservation::indeterminate("no scripted turn observation")))
            }

            fn probe_active_turn(
                &mut self,
                _session: &SessionId,
                _request: &TurnObservationRequest,
            ) -> Result<TurnObservation, HarnessError> {
                self.record_thread("probe_active_turn");
                let next = self
                    .probe_observations
                    .lock()
                    .expect("probe observations")
                    .pop_front();
                next.unwrap_or_else(|| {
                    self.probe_fallback
                        .lock()
                        .expect("probe fallback")
                        .clone()
                        .unwrap_or_else(|| Err(HarnessError::Unsupported("probe_active_turn")))
                })
            }

            fn probe_active_turn_with_progress(
                &mut self,
                session: &SessionId,
                request: &TurnObservationRequest,
            ) -> Result<ActiveTurnProbe, HarnessError> {
                let observation = self.probe_active_turn(session, request)?;
                let progress = self
                    .probe_progress
                    .lock()
                    .expect("probe progress")
                    .pop_front()
                    .flatten();
                Ok(ActiveTurnProbe {
                    observation,
                    progress,
                })
            }

            fn managed_child(&self) -> Option<HarnessReattach> {
                self.managed_child.clone()
            }

            fn create_session(
                &mut self,
                spec: NewSession,
            ) -> Result<SessionSummary, HarnessError> {
                self.record_thread("create_session");
                if let Some(gate) = &self.create_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                if let Some(error) = &self.create_error {
                    return Err(error.clone());
                }
                let mut summary = self
                    .sessions
                    .first()
                    .cloned()
                    .ok_or(HarnessError::Unsupported("create_session"))?;
                if let Some(title) = spec.title.clone() {
                    summary.title = title;
                }
                if spec.directory.is_some() {
                    summary.directory = spec.directory.clone();
                }
                self.create_calls
                    .lock()
                    .expect("recorded create calls")
                    .push(spec);
                Ok(summary)
            }

            fn fork_session(
                &mut self,
                session: &SessionId,
                before: Option<&str>,
            ) -> Result<SessionSummary, HarnessError> {
                self.record_thread("fork_session");
                let mut summary = self
                    .sessions
                    .iter()
                    .find(|summary| &summary.id == session)
                    .cloned()
                    .or_else(|| self.sessions.first().cloned())
                    .ok_or(HarnessError::Unsupported("fork_session"))?;
                let suffix = before.unwrap_or("latest").replace([':', '/'], "_");
                summary.id = SessionId::new(format!("{}-fork-{suffix}", session.as_str()));
                summary.parent = Some(session.clone());
                summary.running = false;
                Ok(summary)
            }

            fn rename_session(
                &mut self,
                session: &SessionId,
                title: &str,
            ) -> Result<(), HarnessError> {
                self.record_thread("rename_session");
                if let Some(summary) = self
                    .sessions
                    .iter_mut()
                    .find(|summary| &summary.id == session)
                {
                    summary.title = title.to_string();
                }
                Ok(())
            }

            fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
                self.record_thread("delete_session");
                self.deleted_sessions
                    .lock()
                    .expect("recorded deletions")
                    .push(session.clone());
                if let Some(error) = &self.delete_error {
                    return Err(error.clone());
                }
                self.sessions.retain(|summary| &summary.id != session);
                Ok(())
            }

            fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
                self.record_thread("interrupt");
                self.interrupts
                    .lock()
                    .expect("recorded interrupts")
                    .push(session.clone());
                if let Some(gate) = &self.interrupt_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                let transient = self
                    .interrupt_failures
                    .lock()
                    .expect("interrupt failures")
                    .pop_front();
                if let Some(error) = transient {
                    return Err(error);
                }
                if let Some(error) = &self.interrupt_error {
                    return Err(error.clone());
                }
                Ok(())
            }

            fn find_files(&mut self, _query: &str) -> Result<Vec<String>, HarnessError> {
                Ok(self.files.clone())
            }

            fn forget_session(&mut self, _session: &SessionId) -> Result<(), HarnessError> {
                Ok(())
            }

            fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError> {
                Ok(self.mcp.clone())
            }

            fn send_prompt(
                &mut self,
                session: &SessionId,
                prompt: Prompt,
            ) -> Result<(), HarnessError> {
                self.record_thread("send_prompt");
                self.prompt_calls
                    .lock()
                    .expect("recorded prompt calls")
                    .push((session.clone(), prompt.clone()));
                self.prompts
                    .lock()
                    .expect("recorded prompts")
                    .push(prompt.clone());
                if let Some(gate) = &self.send_gate {
                    let _ = gate.entered.send_blocking(());
                    let _ = gate.release.recv_blocking();
                }
                if let Some(error) = &self.send_error {
                    return Err(error.clone());
                }
                if let Some(tx) = &self.tx {
                    for event in self.script.drain(..) {
                        let _ = tx.try_send(event);
                    }
                }
                Ok(())
            }

            fn run_command(
                &mut self,
                _session: &SessionId,
                command: CommandRun,
            ) -> Result<(), HarnessError> {
                self.commands_run
                    .lock()
                    .expect("recorded commands")
                    .push(command);
                Ok(())
            }

            fn reply_permission(
                &mut self,
                session: &SessionId,
                request: &str,
                decision: PermissionDecision,
            ) -> Result<(), HarnessError> {
                self.record_thread("reply_permission");
                self.permission_replies
                    .lock()
                    .expect("recorded permission replies")
                    .push((session.clone(), request.to_string(), decision));
                self.wait_reply_gate();
                if let Some(error) = &self.permission_reply_error {
                    return Err(error.clone());
                }
                Ok(())
            }

            fn reply_form(
                &mut self,
                session: &SessionId,
                form: &str,
                answer: FormAnswer,
            ) -> Result<(), HarnessError> {
                self.record_thread("reply_form");
                self.form_replies
                    .lock()
                    .expect("recorded form replies")
                    .push((session.clone(), form.to_string(), answer));
                self.wait_reply_gate();
                if let Some(error) = &self.form_reply_error {
                    return Err(error.clone());
                }
                Ok(())
            }

            $(
                fn $name(&mut self, $($arg: $ty),*) -> Result<$ret, HarnessError> {
                    let _ = ($($arg),*);
                    Err(HarnessError::Unsupported(stringify!($name)))
                }
            )*
        }
    };
}

impl_fake_harness! {
    providers() -> Vec<Provider>;
    agents() -> Vec<Agent>;
    session(session: &SessionId) -> SessionSummary;
    compact(session: &SessionId, model: Option<&str>) -> ();
    activate_skill(session: &SessionId, skill: &str) -> ();
    permissions(session: &SessionId) -> Vec<PermissionRequest>;
    forms(session: &SessionId) -> Vec<FormRequest>;
    diff(session: &SessionId) -> Vec<FileDiff>;
    inbox(session: &SessionId) -> Vec<InboxItem>;
    update_inbox(session: &SessionId, item: &str, delivery: InboxDelivery) -> ();
    cancel_inbox(session: &SessionId, item: &str) -> ();
    stage_revert(session: &SessionId, before: &str) -> ();
    commit_revert(session: &SessionId) -> ();
    clear_revert(session: &SessionId) -> ();
    run_shell(session: &SessionId, command: &str) -> ();
    background_session(session: &SessionId) -> ();
    add_mcp(config: McpConfig) -> ();
    connect_mcp(name: &str) -> ();
    disconnect_mcp(name: &str) -> ();
    remove_mcp(name: &str) -> ();
}

/// A harness whose whole trait surface answers with canned typed values and
/// records what it received. The door dispatch tests drive it to prove one
/// mapping per category without a network or a child process.
pub struct SurfaceHarness {
    id: HarnessId,
    rx: Receiver<HarnessEvent>,
    /// Every trait method this fake was asked for, in call order.
    pub calls: Arc<std::sync::Mutex<Vec<String>>>,
    /// Every prompt the fake accepted, in order.
    pub prompts: Arc<std::sync::Mutex<Vec<Prompt>>>,
    /// Every session spec the fake created, in order.
    pub new_sessions: Arc<std::sync::Mutex<Vec<NewSession>>>,
    /// Every slash command the fake ran, in order.
    pub commands_run: Arc<std::sync::Mutex<Vec<CommandRun>>>,
    mcp_servers_override: Option<Vec<McpServer>>,
    mcp_fail_name: Option<String>,
}

impl SurfaceHarness {
    pub fn new(id: &str) -> Self {
        // the fake never emits: its dispatch answers are the typed results
        let (_tx, rx) = unbounded();
        Self {
            id: HarnessId::new(id),
            rx,
            calls: Arc::default(),
            prompts: Arc::default(),
            new_sessions: Arc::default(),
            commands_run: Arc::default(),
            mcp_servers_override: None,
            mcp_fail_name: None,
        }
    }

    /// Give the surface harness a mutable MCP server list that
    /// `connect_mcp`/`disconnect_mcp` update like a real adapter does.
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        self.mcp_servers_override = Some(servers);
        self
    }

    /// Make `connect_mcp`/`disconnect_mcp` fail for one server name after
    /// recording the call, so batch rollback can be tested.
    pub fn failing_mcp_server(mut self, name: &str) -> Self {
        self.mcp_fail_name = Some(name.to_owned());
        self
    }

    /// The last prompt this fake accepted.
    pub fn last_prompt(&self) -> Option<Prompt> {
        self.prompts
            .lock()
            .expect("recorded prompts")
            .last()
            .cloned()
    }

    /// The last session spec this fake created.
    pub fn last_new_session(&self) -> Option<NewSession> {
        self.new_sessions
            .lock()
            .expect("recorded session specs")
            .last()
            .cloned()
    }

    fn record(&self, call: impl Into<String>) {
        self.calls.lock().expect("recorded calls").push(call.into());
    }

    fn summary(&self, id: &str) -> SessionSummary {
        SessionSummary {
            id: SessionId::new(id),
            title: "Session".into(),
            parent: None,
            directory: None,
            updated_ms: 10,
            created_ms: 5,
            running: false,
            origin: None,
        }
    }
}

impl Harness for SurfaceHarness {
    fn id(&self) -> HarnessId {
        self.id.clone()
    }

    fn health(&self) -> HarnessHealth {
        HarnessHealth::ready()
    }

    fn start(&mut self) -> Result<(), HarnessError> {
        self.record("start");
        Ok(())
    }

    fn stop(&mut self) -> Result<(), HarnessError> {
        self.record("stop");
        Ok(())
    }

    fn events(&self) -> Receiver<HarnessEvent> {
        self.rx.clone()
    }

    fn providers(&mut self) -> Result<Vec<Provider>, HarnessError> {
        self.record("providers");
        Ok(vec![Provider {
            id: "provider-1".into(),
            name: "Provider One".into(),
        }])
    }

    fn models(&mut self) -> Result<Vec<Model>, HarnessError> {
        self.record("models");
        Ok(vec![Model {
            key: "provider-1/model-1".into(),
            provider: "provider-1".into(),
            variants: vec!["low".into(), "high".into()],
            context_limit: 1000,
        }])
    }

    fn agents(&mut self) -> Result<Vec<Agent>, HarnessError> {
        self.record("agents");
        Ok(vec![Agent {
            name: "build".into(),
            mode: "primary".into(),
            hidden: false,
        }])
    }

    fn commands(&mut self, session: Option<&SessionId>) -> Result<Vec<Command>, HarnessError> {
        self.record(format!("commands:{}", session.is_some()));
        Ok(vec![Command {
            name: "plan".into(),
            description: "draft a plan".into(),
        }])
    }

    fn skills(&mut self, session: Option<&SessionId>) -> Result<Vec<Skill>, HarnessError> {
        self.record(format!("skills:{}", session.is_some()));
        Ok(vec![Skill {
            id: "review".into(),
            name: "Review".into(),
            description: "review a change".into(),
        }])
    }

    fn sessions(&mut self) -> Result<Vec<SessionSummary>, HarnessError> {
        self.record("sessions");
        Ok(vec![self.summary("session-1")])
    }

    fn session(&mut self, session: &SessionId) -> Result<SessionSummary, HarnessError> {
        self.record("session");
        Ok(self.summary(session.as_str()))
    }

    fn transcript(&mut self, session: &SessionId) -> Result<Vec<HistoryMessage>, HarnessError> {
        self.record("transcript");
        let message = MessageSnapshot {
            id: "message-1".into(),
            session: session.clone(),
            role: MessageRole::Assistant,
            created_ms: 5,
            completed_ms: Some(9),
            provider: Some("provider-1".into()),
            model: Some("model-1".into()),
            error: None,
            tokens: None,
            cost_micros: None,
        };
        Ok(vec![HistoryMessage {
            message,
            parts: vec![HistoryPart {
                id: "part-1".into(),
                payload: PartPayload::Text("hello".into()),
            }],
        }])
    }

    fn create_session(&mut self, spec: NewSession) -> Result<SessionSummary, HarnessError> {
        self.record("create_session");
        let mut summary = self.summary("session-1");
        if let Some(title) = spec.title.clone() {
            summary.title = title;
        }
        summary.directory = spec.directory.clone();
        self.new_sessions
            .lock()
            .expect("recorded session specs")
            .push(spec);
        Ok(summary)
    }

    fn fork_session(
        &mut self,
        session: &SessionId,
        before: Option<&str>,
    ) -> Result<SessionSummary, HarnessError> {
        self.record(format!("fork_session:{}", before.unwrap_or_default()));
        Ok(self.summary(session.as_str()))
    }

    fn rename_session(&mut self, session: &SessionId, title: &str) -> Result<(), HarnessError> {
        self.record(format!("rename_session:{}:{title}", session.as_str()));
        Ok(())
    }

    fn delete_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("delete_session:{}", session.as_str()));
        Ok(())
    }

    fn send_prompt(&mut self, session: &SessionId, prompt: Prompt) -> Result<(), HarnessError> {
        self.record(format!("send_prompt:{}", session.as_str()));
        self.prompts.lock().expect("recorded prompts").push(prompt);
        Ok(())
    }

    fn interrupt(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("interrupt:{}", session.as_str()));
        Ok(())
    }

    fn compact(&mut self, session: &SessionId, model: Option<&str>) -> Result<(), HarnessError> {
        self.record(format!(
            "compact:{}:{}",
            session.as_str(),
            model.unwrap_or("-")
        ));
        Ok(())
    }

    fn run_command(
        &mut self,
        session: &SessionId,
        command: CommandRun,
    ) -> Result<(), HarnessError> {
        self.record(format!("run_command:{}", session.as_str()));
        self.commands_run
            .lock()
            .expect("recorded commands")
            .push(command);
        Ok(())
    }

    fn activate_skill(&mut self, session: &SessionId, skill: &str) -> Result<(), HarnessError> {
        self.record(format!("activate_skill:{}:{skill}", session.as_str()));
        Ok(())
    }

    fn permissions(&mut self, session: &SessionId) -> Result<Vec<PermissionRequest>, HarnessError> {
        self.record("permissions");
        Ok(vec![PermissionRequest {
            id: "permission-1".into(),
            session: session.clone(),
            action: "bash".into(),
            resources: vec!["ls -la".into()],
            message: None,
            diff: None,
        }])
    }

    fn reply_permission(
        &mut self,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), HarnessError> {
        self.record(format!(
            "reply_permission:{}:{request}:{decision:?}",
            session.as_str()
        ));
        Ok(())
    }

    fn forms(&mut self, session: &SessionId) -> Result<Vec<FormRequest>, HarnessError> {
        self.record("forms");
        Ok(vec![FormRequest {
            id: "form-1".into(),
            session: session.clone(),
            title: "Proceed?".into(),
            fields: vec![FormField {
                id: "0".into(),
                title: "Continue?".into(),
                kind: FormFieldKind::Text,
                required: true,
                options: Vec::new(),
            }],
        }])
    }

    fn reply_form(
        &mut self,
        session: &SessionId,
        form: &str,
        answer: FormAnswer,
    ) -> Result<(), HarnessError> {
        self.record(format!(
            "reply_form:{}:{form}:{}",
            session.as_str(),
            answer.values.len()
        ));
        Ok(())
    }

    fn diff(&mut self, session: &SessionId) -> Result<Vec<FileDiff>, HarnessError> {
        self.record(format!("diff:{}", session.as_str()));
        Ok(vec![FileDiff {
            path: "src/main.rs".into(),
            patch: "@@ -1 +1 @@".into(),
        }])
    }

    fn find_files(&mut self, query: &str) -> Result<Vec<String>, HarnessError> {
        self.record(format!("find_files:{query}"));
        Ok(vec!["src/main.rs".into()])
    }

    fn forget_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("forget_session:{}", session.as_str()));
        Ok(())
    }

    fn inbox(&mut self, session: &SessionId) -> Result<Vec<InboxItem>, HarnessError> {
        self.record("inbox");
        Ok(vec![InboxItem {
            id: "item-1".into(),
            session: session.clone(),
            kind: InboxKind::User,
            delivery: InboxDelivery::Queue,
        }])
    }

    fn update_inbox(
        &mut self,
        session: &SessionId,
        item: &str,
        delivery: InboxDelivery,
    ) -> Result<(), HarnessError> {
        self.record(format!(
            "update_inbox:{}:{item}:{delivery:?}",
            session.as_str()
        ));
        Ok(())
    }

    fn cancel_inbox(&mut self, session: &SessionId, item: &str) -> Result<(), HarnessError> {
        self.record(format!("cancel_inbox:{}:{item}", session.as_str()));
        Ok(())
    }

    fn stage_revert(&mut self, session: &SessionId, before: &str) -> Result<(), HarnessError> {
        self.record(format!("stage_revert:{}:{before}", session.as_str()));
        Ok(())
    }

    fn commit_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("commit_revert:{}", session.as_str()));
        Ok(())
    }

    fn clear_revert(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("clear_revert:{}", session.as_str()));
        Ok(())
    }

    fn run_shell(&mut self, session: &SessionId, command: &str) -> Result<(), HarnessError> {
        self.record(format!("run_shell:{}:{command}", session.as_str()));
        Ok(())
    }

    fn background_session(&mut self, session: &SessionId) -> Result<(), HarnessError> {
        self.record(format!("background_session:{}", session.as_str()));
        Ok(())
    }

    fn mcp_servers(&mut self) -> Result<Vec<McpServer>, HarnessError> {
        self.record("mcp_servers");
        Ok(self.mcp_servers_override.clone().unwrap_or_else(|| {
            vec![McpServer {
                name: "docs".into(),
                status: McpStatus::Connected,
            }]
        }))
    }

    fn add_mcp(&mut self, config: McpConfig) -> Result<(), HarnessError> {
        self.record(format!("add_mcp:{}", config.name));
        Ok(())
    }

    fn connect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.record(format!("connect_mcp:{name}"));
        if self.mcp_fail_name.as_deref() == Some(name) {
            return Err(HarnessError::Failed(format!(
                "mcp connect failure on {name}"
            )));
        }
        if let Some(servers) = self.mcp_servers_override.as_mut()
            && let Some(server) = servers.iter_mut().find(|server| server.name == name)
        {
            server.status = McpStatus::Connected;
        }
        Ok(())
    }

    fn disconnect_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.record(format!("disconnect_mcp:{name}"));
        if self.mcp_fail_name.as_deref() == Some(name) {
            return Err(HarnessError::Failed(format!(
                "mcp disconnect failure on {name}"
            )));
        }
        if let Some(servers) = self.mcp_servers_override.as_mut()
            && let Some(server) = servers.iter_mut().find(|server| server.name == name)
        {
            server.status = McpStatus::Disabled;
        }
        Ok(())
    }

    fn remove_mcp(&mut self, name: &str) -> Result<(), HarnessError> {
        self.record(format!("remove_mcp:{name}"));
        Ok(())
    }
}
