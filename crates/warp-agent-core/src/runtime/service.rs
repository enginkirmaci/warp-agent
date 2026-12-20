//! The headless runtime service: one owner for a harness registry, the live
//! harness host, the session index and the typed event stream.
//!
//! The service is an asynchronous handle over shared state. Harness lifecycle
//! and adapter calls run through [`tokio::task::spawn_blocking`], including
//! health reads and event-stream acquisition, so blocking process/network work
//! and adapter locks never sit on an async worker or a caller's thread.
//! Lifecycle transitions (start, stop, shutdown) are serialized so shutdown
//! waits for an in-flight start and then stops every instance it installed.
//!
//! Instances are keyed by harness id and, for a per-workspace harness, its
//! folder. That covers per-workspace managed servers, the app-wide managed
//! server and an attached service whose adapter the service (not a UI store)
//! owns. A harness instance's event stream is pumped into subscribers and into
//! the session index; service lifecycle facts travel on the same stream. A
//! pump only publishes while its instance is tracked and the service is open,
//! and stop/shutdown abort and await the pump before stopping the adapter, so
//! no event can land after the instance or service was cleared.
//!
//! Session records follow [`SessionIndex`]'s identity rule: a session id is
//! unique within one harness id across all workspace folders it serves.
//!
//! The normal adapter path builds instances through the registry's factory.
//! [`RuntimeService::register_instance`] is the seam for an already-built
//! adapter (tests, or a host that built its own), still tracked and stopped by
//! this service.
//!
//! Prompt runs settle with the lifecycle of their instance: an explicit
//! `stop_harness` or `shutdown` interrupts active runs, while a harness
//! `Exited`/`Disconnected` or a server-level error fails them. A run's send
//! gate re-checks the service phase and instance ownership, so a run between
//! start and send cannot send after the service began closing or its instance
//! was removed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_channel::{Receiver, Sender, unbounded};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::permissions::{
    AskEvent, AskFailure, AskKind, AskOutcome, AskRecord, AskRequest, AskResolution, AskResolvedBy,
    AutoAllowClock, AutoAllowPolicy, AutoAllowTick, SystemAutoAllowClock, form_answer_summary,
    owner_session_id,
};
use super::runs::{
    RunEvent, RunId, RunOutcome, RunOwnership, RunRecord, RunState, next_run_id, now_ms,
};
use super::sessions::{SessionEvent, SessionIndex, SessionOwnership, SessionRecord};
use super::settings::{
    RuntimeDefaults, RuntimePaths, load_model_cache_file, load_settings_file, normalize_settings,
    save_model_cache_file, save_settings_file,
};
use super::turns::{RunPromptRequest, TurnTracker};
use crate::harness::call::Call;
use crate::harness::{
    ConnectionKind, FormAnswer, Harness, HarnessCapabilities, HarnessError, HarnessEvent,
    HarnessHandle, HarnessHealth, HarnessHost, HarnessId, HarnessRegistry, InstanceScope, Model,
    ModelChoice, NewSession, PermissionDecision, SessionId, SessionState,
};
use crate::settings::{AppSettings, ModelInfo};

type InstanceKey = (HarnessId, Option<PathBuf>);

/// A failure from the runtime service. Harness failures keep their typed form
/// and the existing prefixed rendering; a raw harness-namespace call keeps the
/// prefixed string `harness::call` already produced, and service-only misses
/// use the same `unknown:`/`unavailable:` vocabulary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceError {
    /// A typed harness or registry failure.
    Harness(HarnessError),
    /// An error from the raw harness namespace call, already prefixed.
    Call(String),
    /// No indexed session matches that harness and session id.
    UnknownSession {
        harness: HarnessId,
        session: SessionId,
    },
    /// That session already has a turn in flight; T06 refuses a concurrent
    /// follow-up instead of guessing which turn an event belongs to.
    SessionBusy {
        harness: HarnessId,
        session: SessionId,
    },
    /// A request value is not legal for the runtime's ownership rules.
    Invalid(String),
    /// No run matches that id.
    UnknownRun(RunId),
    /// No pending permission/question ask matches that id.
    UnknownAsk(String),
    /// A runtime-owned persistence operation could not complete; memory state
    /// was left unchanged.
    Unavailable(String),
    /// A convenience wait ended in a non-completed terminal state.
    RunTerminated {
        run: RunId,
        state: RunState,
        error: Option<String>,
    },
    /// The service has been shut down and accepts no further work.
    Shutdown,
}

impl From<HarnessError> for ServiceError {
    fn from(error: HarnessError) -> Self {
        Self::Harness(error)
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Harness(error) => {
                formatter.write_str(&crate::harness::call::error_string(error.clone()))
            }
            Self::Call(error) => formatter.write_str(error),
            Self::UnknownSession { harness, session } => {
                write!(formatter, "unknown: session {session} in harness {harness}")
            }
            Self::SessionBusy { harness, session } => {
                write!(
                    formatter,
                    "unavailable: session {session} in harness {harness} is already running"
                )
            }
            Self::Invalid(message) => write!(formatter, "invalid: {message}"),
            Self::UnknownRun(run) => write!(formatter, "unknown: run {run}"),
            Self::UnknownAsk(ask) => write!(formatter, "unknown: ask {ask}"),
            Self::Unavailable(message) => write!(formatter, "unavailable: {message}"),
            Self::RunTerminated { run, state, error } => match error {
                Some(error) => write!(formatter, "unavailable: run {run} {state}: {error}"),
                None => write!(formatter, "unavailable: run {run} {state}"),
            },
            Self::Shutdown => formatter.write_str("unavailable: runtime service is shut down"),
        }
    }
}

impl std::error::Error for ServiceError {}

/// Whether the service may start and use a registered harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarnessAvailability {
    /// The descriptor has an adapter factory, or an instance is registered /
    /// tracked by the service already (including a pre-registered adapter
    /// whose descriptor has no factory).
    Available,
    /// The service's configuration marks this harness disabled.
    Disabled,
    /// The descriptor has no adapter and no instance is registered.
    Unavailable(String),
}

/// Per-service policy. The settings owner supplies the disabled set later;
/// an empty set makes every registry descriptor with an adapter available.
#[derive(Clone, Debug)]
pub struct RuntimeServiceConfig {
    pub disabled_harnesses: BTreeSet<HarnessId>,
    /// Runtime-owned document locations. Production uses the app defaults;
    /// probes inject scratch paths so no real `~/.warp` file is touched.
    pub paths: RuntimePaths,
}

impl Default for RuntimeServiceConfig {
    fn default() -> Self {
        Self {
            disabled_harnesses: BTreeSet::new(),
            paths: RuntimePaths::app_defaults(),
        }
    }
}

impl RuntimeServiceConfig {
    fn is_disabled(&self, harness: &HarnessId) -> bool {
        self.disabled_harnesses.contains(harness)
    }
}

/// One harness's descriptor facts plus the current instance's health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessMetadata {
    pub id: HarnessId,
    pub label: &'static str,
    pub connection: ConnectionKind,
    pub scope: InstanceScope,
    pub availability: HarnessAvailability,
    pub health: HarnessHealth,
    pub capabilities: HarnessCapabilities,
    /// The workspace folder for a per-workspace instance, absent for an
    /// app-wide harness.
    pub directory: Option<PathBuf>,
}

/// A lifecycle fact from the service itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleEvent {
    HarnessStarting {
        harness: HarnessId,
        directory: Option<PathBuf>,
    },
    HarnessStarted {
        harness: HarnessId,
        directory: Option<PathBuf>,
    },
    HarnessStartFailed {
        harness: HarnessId,
        directory: Option<PathBuf>,
        /// The prefixed failure text, for a subscriber that only observes
        /// events.
        error: String,
    },
    HarnessStopped {
        harness: HarnessId,
        directory: Option<PathBuf>,
    },
    ServiceStopped,
}

/// One fact on the service's subscriber stream.
#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeEvent {
    /// A typed event from one harness instance, tagged with the instance scope.
    Harness {
        harness: HarnessId,
        directory: Option<PathBuf>,
        event: HarnessEvent,
    },
    /// A session index change, whether caused by an adapter event, a refresh or
    /// an explicit create through the service.
    Session(SessionEvent),
    /// A runtime-owned prompt run was submitted or changed state.
    Run(RunEvent),
    /// A pending permission/question ask changed or resolved.
    Ask(AskEvent),
    /// A service lifecycle fact.
    Lifecycle(LifecycleEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServicePhase {
    Open,
    Closing,
    Closed,
}

struct RunningInstance {
    handle: HarnessHandle,
    pump: Option<JoinHandle<()>>,
}

struct RunEntry {
    record: RunRecord,
    watch: watch::Sender<RunRecord>,
    /// The driving task, so stop/shutdown can abort and join it.
    task: Option<JoinHandle<()>>,
    turn: TurnTracker,
    /// Cross-thread gate checked by the blocking send just before it calls the
    /// adapter; stop/shutdown/cancel set it so a committed send that has not
    /// yet reached the adapter cannot fire.
    send_abort: Arc<AtomicBool>,
    prompt_sent: bool,
    prompt_sending: bool,
    session_created_by_run: bool,
    /// A follow-up waits for the next Busy/Retry before reading its turn, so
    /// late events from the previous turn cannot win the new run. A
    /// session-scoped Error still fails it (async prompts can fail without a
    /// turn start), and Idle is terminal while cancellation is pending.
    awaiting_turn_start: bool,
    cancel_requested: bool,
    interrupt_error: Option<String>,
    /// Idle arrived while asks held the run; resolving the last ask completes it.
    idle_seen: bool,
    settling: bool,
}

impl RunEntry {
    /// Background runs retire only sessions they created; a follow-up in an
    /// existing session never deletes it.
    fn needs_background_retirement(&self) -> bool {
        self.session_created_by_run && self.record.background && self.record.session.is_some()
    }

    fn prompt_active(&self) -> bool {
        self.prompt_sent || self.prompt_sending
    }
}

struct RunPlan {
    harness: HarnessId,
    key: InstanceKey,
    directory: Option<PathBuf>,
    session: Option<SessionId>,
    new_session: NewSession,
    prompt: crate::harness::Prompt,
    background: bool,
}

struct RunSettlement {
    run: RunId,
    outcome: RunOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AskKey {
    harness: HarnessId,
    session: SessionId,
    kind: AskKind,
    id: String,
}

#[derive(Clone)]
struct AskEntry {
    record: AskRecord,
    auto_eligible: bool,
    replying: bool,
    /// A harness resolve/reply arriving while a local reply is in flight. It is
    /// applied if that reply fails and discarded if it succeeds.
    deferred_resolution: Option<AskOutcome>,
}

enum AskReplyFailureOutcome {
    Parked(AskFailure),
    Deferred(AskResolution),
}

enum RunAction {
    Settlement(RunSettlement),
    Interrupt {
        run: RunId,
        handle: HarnessHandle,
        session: SessionId,
    },
}

enum SendCommit {
    Skip,
    Cancel,
    Stop,
    Send(Arc<AtomicBool>),
}

enum SendOutcome {
    Sent(Result<(), HarnessError>),
    Skipped,
}

enum SendFollowUp {
    Skip,
    SkippedCancelled,
    SkippedStopped,
    Sent {
        result: Result<(), ServiceError>,
        cancel_after: bool,
    },
}

#[derive(Default)]
struct StateUpdates {
    events: Vec<RuntimeEvent>,
    watches: Vec<(RunId, RunRecord)>,
}

impl StateUpdates {
    fn event(&mut self, event: RuntimeEvent) {
        self.events.push(event);
    }

    fn updated(&mut self, record: RunRecord) -> RunRecord {
        self.events
            .push(RuntimeEvent::Run(RunEvent::Updated(record.clone())));
        self.watches.push((record.id.clone(), record.clone()));
        record
    }

    fn settled(&mut self, record: RunRecord) -> RunRecord {
        self.updated(record)
    }
}

struct ServiceState {
    sessions: SessionIndex,
    subscribers: Vec<Sender<RuntimeEvent>>,
    /// Running instances by harness scope.
    instances: BTreeMap<InstanceKey, RunningInstance>,
    /// Adapters registered through [`RuntimeService::register_instance`] that
    /// have not started (or whose shutdown stop failed) and still belong to
    /// the host. Tracked so shutdown can stop and retry them without needing a
    /// host-wide iterator.
    pending: BTreeSet<InstanceKey>,
    /// Prompt runs by stable id. T06 keeps them in memory; T09 adds the
    /// durable journal behind the same record shape.
    runs: BTreeMap<RunId, RunEntry>,
    /// Sessions retired from the index (normally hidden background sessions).
    /// Late harness events and refreshes cannot recreate a tombstoned id.
    retired_sessions: BTreeSet<(HarnessId, SessionId)>,
    /// Pending permission/question asks, keyed by harness/session/kind/id.
    asks: BTreeMap<AskKey, AskEntry>,
    auto_allow_policy: AutoAllowPolicy,
    auto_allow_clock: Arc<dyn AutoAllowClock>,
    /// The last current-schema settings snapshot loaded or saved.
    settings: AppSettings,
    /// The loaded/regenerated model cache (single-writer runtime state).
    model_cache: Vec<ModelInfo>,
    phase: ServicePhase,
}

struct ServiceShared {
    registry: HarnessRegistry,
    config: RuntimeServiceConfig,
    host: Mutex<HarnessHost>,
    lifecycle: tokio::sync::Mutex<()>,
    /// Serializes settings/model-cache writes so the runtime stays the single
    /// writer under concurrent mutations.
    storage: tokio::sync::Mutex<()>,
    state: Mutex<ServiceState>,
}

/// The headless runtime service handle. Cloning shares the same service; one
/// `shutdown` stops the instances for every handle.
#[derive(Clone)]
pub struct RuntimeService {
    shared: Arc<ServiceShared>,
}

fn lock_host(shared: &ServiceShared) -> MutexGuard<'_, HarnessHost> {
    shared
        .host
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_state(shared: &ServiceShared) -> MutexGuard<'_, ServiceState> {
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_harness(handle: &HarnessHandle) -> MutexGuard<'_, Box<dyn Harness>> {
    handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn publish_events(state: &mut ServiceState, events: &[RuntimeEvent]) {
    for event in events {
        let mut index = 0;
        while index < state.subscribers.len() {
            if state.subscribers[index].try_send(event.clone()).is_err() {
                state.subscribers.swap_remove(index);
            } else {
                index += 1;
            }
        }
    }
}

fn spawn_pump(
    shared: &Arc<ServiceShared>,
    key: InstanceKey,
    events: Receiver<HarnessEvent>,
) -> JoinHandle<()> {
    let weak = Arc::downgrade(shared);
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            let Some(shared) = weak.upgrade() else {
                break;
            };
            let service = RuntimeService {
                shared: Arc::clone(&shared),
            };
            let actions = shared.publish_harness_event(&key, event);
            if !actions.is_empty() {
                service.handle_run_actions(actions).await;
            }
        }
    })
}

async fn abort_pump(pump: Option<JoinHandle<()>>) {
    if let Some(pump) = pump {
        pump.abort();
        let _ = pump.await;
    }
}

fn task_failure(operation: &str, error: &tokio::task::JoinError) -> ServiceError {
    ServiceError::from(HarnessError::Unavailable(format!(
        "harness {operation} task failed: {error}"
    )))
}

fn instance_key_for(
    registry: &HarnessRegistry,
    harness: &HarnessId,
    directory: Option<&Path>,
) -> InstanceKey {
    match registry.get(harness).map(|descriptor| descriptor.scope) {
        Some(InstanceScope::Workspace) => (harness.clone(), directory.map(Path::to_path_buf)),
        _ => (harness.clone(), None),
    }
}

fn run_on_instance(record: &RunRecord, key: &InstanceKey) -> bool {
    record.harness == key.0
        && match &key.1 {
            Some(directory) => record.directory.as_ref() == Some(directory),
            None => true,
        }
}

fn event_session_id(event: &HarnessEvent) -> Option<&SessionId> {
    match event {
        HarnessEvent::SessionCreated { session, .. }
        | HarnessEvent::SessionChanged { session, .. }
        | HarnessEvent::SessionStatus { session, .. }
        | HarnessEvent::SessionDeleted { session, .. } => Some(session),
        _ => None,
    }
}

/// Hide a session from the index permanently for this service lifetime and
/// return the removal fact for subscribers. The tombstone is recorded even
/// when the adapter delete later fails.
fn tombstone_session(
    state: &mut ServiceState,
    harness: &HarnessId,
    session: &SessionId,
) -> Option<SessionEvent> {
    state
        .retired_sessions
        .insert((harness.clone(), session.clone()));
    state.sessions.record_event(
        harness,
        None,
        &HarnessEvent::SessionDeleted {
            session: session.clone(),
        },
    )
}

/// Apply a terminal outcome to an entry without touching its watch channel;
/// the caller publishes the run event first and wakes waiters afterwards so a
/// `wait_run` return always has the terminal event queued for subscribers.
fn settle_entry_now(entry: &mut RunEntry, outcome: RunOutcome) -> RunRecord {
    entry.record.state = outcome.state();
    entry.record.result = outcome.result();
    entry.record.error = outcome.error();
    entry.record.updated_ms = now_ms();
    entry.settling = false;
    entry.record.clone()
}

fn settle_entry_with_retirement_error(
    entry: &mut RunEntry,
    outcome: RunOutcome,
    retirement_error: Option<String>,
) -> RunRecord {
    let mut record = settle_entry_now(entry, outcome);
    if let Some(error) = retirement_error
        && record.error.is_none()
    {
        record.error = Some(error.clone());
        entry.record.error = Some(error);
    }
    record
}

fn publish_state_updates(state: &mut ServiceState, updates: StateUpdates) {
    publish_events(state, &updates.events);
    for (run, record) in updates.watches {
        if let Some(entry) = state.runs.get(&run) {
            let _ = entry.watch.send_replace(record);
        }
    }
}

/// Settle every active run the predicate matches. Background sessions created
/// by those runs are tombstoned and removed from the index; their driving
/// tasks are taken out so the caller can abort and join them.
fn settle_active_runs(
    state: &mut ServiceState,
    outcome: &RunOutcome,
    matches: impl Fn(&RunRecord) -> bool,
    updates: &mut StateUpdates,
) -> Vec<JoinHandle<()>> {
    let mut tasks = Vec::new();
    let mut hidden = Vec::new();
    for entry in state.runs.values_mut() {
        if entry.record.is_terminal() || !matches(&entry.record) {
            continue;
        }
        entry.send_abort.store(true, Ordering::SeqCst);
        if entry.record.background
            && entry.session_created_by_run
            && let Some(session) = &entry.record.session
        {
            hidden.push((entry.record.harness.clone(), session.clone()));
        }
        let record = settle_entry_now(entry, outcome.clone());
        updates.settled(record);
        if let Some(task) = entry.task.take() {
            tasks.push(task);
        }
    }
    for (harness, session) in hidden {
        if let Some(event) = tombstone_session(state, &harness, &session) {
            updates.event(RuntimeEvent::Session(event));
        }
    }
    tasks
}

async fn abort_run_tasks(tasks: Vec<JoinHandle<()>>) {
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
}

fn ask_roots(ask: &AskRecord) -> Vec<(HarnessId, SessionId)> {
    let mut roots = vec![(ask.harness.clone(), ask.session.clone())];
    if let Some(owner) = &ask.owner_session
        && owner != &ask.session
    {
        roots.push((ask.harness.clone(), owner.clone()));
    }
    roots
}

fn pending_ask_roots(asks: &BTreeMap<AskKey, AskEntry>) -> BTreeSet<(HarnessId, SessionId)> {
    asks.values()
        .flat_map(|entry| ask_roots(&entry.record))
        .collect()
}

fn ask_on_instance(record: &AskRecord, key: &InstanceKey) -> bool {
    record.harness == key.0
        && match &key.1 {
            Some(directory) => record.directory.as_ref() == Some(directory),
            None => true,
        }
}

fn withdraw_asks_for_instance(
    state: &mut ServiceState,
    key: &InstanceKey,
    updates: &mut StateUpdates,
) {
    let keys: Vec<AskKey> = state
        .asks
        .iter()
        .filter(|(_, entry)| ask_on_instance(&entry.record, key))
        .map(|(ask_key, _)| ask_key.clone())
        .collect();
    for ask_key in keys {
        if let Some(entry) = state.asks.remove(&ask_key) {
            let resolution = make_ask_resolution(
                &entry.record,
                AskOutcome::Withdrawn,
                AskResolvedBy::Runtime,
                false,
            );
            updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution)));
        }
    }
}

fn withdraw_all_asks(state: &mut ServiceState, updates: &mut StateUpdates) {
    let entries: Vec<AskEntry> = std::mem::take(&mut state.asks).into_values().collect();
    for entry in entries {
        let resolution = make_ask_resolution(
            &entry.record,
            AskOutcome::Withdrawn,
            AskResolvedBy::Runtime,
            false,
        );
        updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution)));
    }
}

fn find_ask_key_for_event(
    asks: &BTreeMap<AskKey, AskEntry>,
    harness: &HarnessId,
    session: Option<&SessionId>,
    id: &str,
    kind: AskKind,
) -> Option<AskKey> {
    asks.keys()
        .find(|key| {
            &key.harness == harness
                && key.kind == kind
                && key.id == id
                && session.is_none_or(|session| &key.session == session)
        })
        .cloned()
}

fn find_ask_key_by_id(
    asks: &BTreeMap<AskKey, AskEntry>,
    id: &str,
    kind: AskKind,
) -> Result<AskKey, ServiceError> {
    let mut matches = asks.keys().filter(|key| key.id == id && key.kind == kind);
    let Some(first) = matches.next() else {
        if asks.keys().any(|key| key.id == id) {
            return Err(ServiceError::Invalid(format!(
                "ask {id} is not a {}",
                kind.as_wire()
            )));
        }
        return Err(ServiceError::UnknownAsk(id.to_string()));
    };
    if matches.next().is_some() {
        return Err(ServiceError::Invalid(format!(
            "ask id {id} is ambiguous across sessions"
        )));
    }
    Ok(first.clone())
}

fn make_ask_resolution(
    record: &AskRecord,
    outcome: AskOutcome,
    resolved_by: AskResolvedBy,
    auto_answered: bool,
) -> AskResolution {
    AskResolution {
        id: record.id.clone(),
        kind: record.kind,
        harness: record.harness.clone(),
        directory: record.directory.clone(),
        session: record.session.clone(),
        owner_session: record.owner_session.clone(),
        outcome,
        resolved_by,
        auto_answered,
    }
}

fn arm_auto_allow_countdown(
    policy: &AutoAllowPolicy,
    clock: &dyn AutoAllowClock,
    eligible: bool,
) -> Option<i64> {
    if !eligible || !policy.enabled {
        return None;
    }
    if policy.instant {
        return Some(0);
    }
    let hour = clock.hour();
    let (min, max) = policy.range_at(hour);
    let roll = clock.roll(max - min);
    Some(min + roll.clamp(0, max - min))
}

fn apply_auto_allow_policy(
    state: &mut ServiceState,
    policy: AutoAllowPolicy,
    updates: &mut StateUpdates,
) {
    let disabled = !policy.enabled;
    state.auto_allow_policy = policy;
    if !disabled {
        return;
    }
    for entry in state.asks.values_mut() {
        if entry.record.kind == AskKind::Permission && entry.record.auto_countdown.is_some() {
            entry.record.auto_countdown = None;
            updates.event(RuntimeEvent::Ask(AskEvent::Updated(entry.record.clone())));
        }
    }
}

fn cached_model(harness: &HarnessId, model: Model) -> ModelInfo {
    ModelInfo {
        key: model.key,
        harness: harness.clone(),
        variants: model.variants,
        context_limit: model.context_limit,
    }
}

fn settle_run_entry_from_reconcile(
    entry: &mut RunEntry,
    outcome: RunOutcome,
    actions: &mut Vec<RunAction>,
    updates: &mut StateUpdates,
) {
    if entry.needs_background_retirement() {
        entry.settling = true;
        actions.push(RunAction::Settlement(RunSettlement {
            run: entry.record.id.clone(),
            outcome,
        }));
    } else {
        let record = settle_entry_now(entry, outcome);
        updates.settled(record);
    }
}

/// Keep run Waiting state in step with the pending ask set. An ask holds every
/// active run rooted at its session (directly or through subagent lineage) in
/// Waiting; resolving the last ask either resumes observation or completes a
/// turn whose Idle already arrived while it was blocked.
fn reconcile_run_asks(state: &mut ServiceState, updates: &mut StateUpdates) -> Vec<RunAction> {
    let pending = pending_ask_roots(&state.asks);
    let mut actions = Vec::new();
    for entry in state.runs.values_mut() {
        if entry.record.is_terminal() || entry.settling || !entry.prompt_active() {
            continue;
        }
        let Some(run_session) = entry.record.session.clone() else {
            continue;
        };
        if entry.cancel_requested && entry.idle_seen {
            // Cancel wins even while asks are still pending once the turn has
            // already idled. Background runs keep their retirement settlement
            // path on the way to Cancelled.
            let outcome = RunOutcome::Cancelled {
                error: entry.interrupt_error.clone(),
            };
            settle_run_entry_from_reconcile(entry, outcome, &mut actions, updates);
            continue;
        }
        let blocked = pending.contains(&(entry.record.harness.clone(), run_session));
        if blocked {
            if !entry.cancel_requested && entry.record.state != RunState::Waiting {
                entry.record.state = RunState::Waiting;
                entry.record.updated_ms = now_ms();
                let record = entry.record.clone();
                updates.updated(record);
            }
            continue;
        }
        if entry.record.state != RunState::Waiting {
            continue;
        }
        if entry.cancel_requested {
            entry.record.state = RunState::Running;
            entry.record.updated_ms = now_ms();
            let record = entry.record.clone();
            updates.updated(record);
        } else if entry.idle_seen {
            let outcome = RunOutcome::Completed(entry.turn.final_text());
            settle_run_entry_from_reconcile(entry, outcome, &mut actions, updates);
        } else {
            entry.record.state = RunState::Running;
            entry.record.updated_ms = now_ms();
            let record = entry.record.clone();
            updates.updated(record);
        }
    }
    actions
}

fn push_asked_ask(
    state: &mut ServiceState,
    key: &InstanceKey,
    kind: AskKind,
    id: &str,
    session: &SessionId,
    request: AskRequest,
    ask_events: &mut Vec<RuntimeEvent>,
) {
    if state
        .retired_sessions
        .contains(&(key.0.clone(), session.clone()))
    {
        return;
    }
    let ask_key = AskKey {
        harness: key.0.clone(),
        session: session.clone(),
        kind,
        id: id.to_string(),
    };
    if let Some(existing) = state.asks.get(&ask_key) {
        ask_events.push(RuntimeEvent::Ask(AskEvent::Asked(existing.record.clone())));
        return;
    }
    let directory = state
        .sessions
        .get(&key.0, session)
        .and_then(|record| record.directory.clone())
        .or_else(|| key.1.clone());
    let (owner, hosted) = owner_session_id(&state.sessions, &key.0, session);
    let owner_session = if state.sessions.get(&key.0, session).is_some() {
        Some(owner)
    } else {
        None
    };
    let auto_eligible = kind == AskKind::Permission && hosted;
    let auto_countdown = if auto_eligible {
        arm_auto_allow_countdown(
            &state.auto_allow_policy,
            state.auto_allow_clock.as_ref(),
            true,
        )
    } else {
        None
    };
    let record = AskRecord {
        id: id.to_string(),
        kind,
        harness: key.0.clone(),
        directory,
        session: session.clone(),
        owner_session,
        request,
        auto_countdown,
        created_ms: now_ms(),
    };
    state.asks.insert(
        ask_key,
        AskEntry {
            record: record.clone(),
            auto_eligible,
            replying: false,
            deferred_resolution: None,
        },
    );
    ask_events.push(RuntimeEvent::Ask(AskEvent::Asked(record)));
}

/// Fold a harness ask/resolution event into the pending-ask state and collect
/// the typed ask event(s). Normal harness/session/run publication still happens
/// in the caller, so the event order is Harness, Session, Ask, Run.
fn observe_ask_event(
    state: &mut ServiceState,
    key: &InstanceKey,
    event: &HarnessEvent,
    ask_events: &mut Vec<RuntimeEvent>,
) {
    match event {
        HarnessEvent::PermissionAsked { request } => {
            push_asked_ask(
                state,
                key,
                AskKind::Permission,
                &request.id,
                &request.session,
                AskRequest::Permission(request.clone()),
                ask_events,
            );
        }
        HarnessEvent::QuestionAsked { request } => {
            push_asked_ask(
                state,
                key,
                AskKind::Question,
                &request.id,
                &request.session,
                AskRequest::Question(request.clone()),
                ask_events,
            );
        }
        HarnessEvent::PermissionReplied {
            session,
            request,
            decision,
        } => {
            if let Some(ask_key) = find_ask_key_for_event(
                &state.asks,
                &key.0,
                session.as_ref(),
                request,
                AskKind::Permission,
            ) {
                let replying = state.asks.get(&ask_key).is_some_and(|entry| entry.replying);
                if replying {
                    if let Some(entry) = state.asks.get_mut(&ask_key) {
                        entry.deferred_resolution = Some(AskOutcome::Permission(*decision));
                    }
                } else if let Some(entry) = state.asks.remove(&ask_key) {
                    let resolution = make_ask_resolution(
                        &entry.record,
                        AskOutcome::Permission(*decision),
                        AskResolvedBy::Harness,
                        false,
                    );
                    ask_events.push(RuntimeEvent::Ask(AskEvent::Resolved(resolution)));
                }
            }
        }
        HarnessEvent::QuestionResolved {
            session,
            request,
            summary,
        } => {
            if let Some(ask_key) = find_ask_key_for_event(
                &state.asks,
                &key.0,
                session.as_ref(),
                request,
                AskKind::Question,
            ) {
                let replying = state.asks.get(&ask_key).is_some_and(|entry| entry.replying);
                if replying {
                    if let Some(entry) = state.asks.get_mut(&ask_key) {
                        entry.deferred_resolution = Some(AskOutcome::Question {
                            answer: None,
                            summary: summary.clone(),
                        });
                    }
                } else if let Some(entry) = state.asks.remove(&ask_key) {
                    let resolution = make_ask_resolution(
                        &entry.record,
                        AskOutcome::Question {
                            answer: None,
                            summary: summary.clone(),
                        },
                        AskResolvedBy::Harness,
                        false,
                    );
                    ask_events.push(RuntimeEvent::Ask(AskEvent::Resolved(resolution)));
                }
            }
        }
        _ => {}
    }
}

impl ServiceShared {
    fn emit(&self, event: RuntimeEvent) {
        let mut state = lock_state(self);
        publish_events(&mut state, std::slice::from_ref(&event));
    }

    fn emit_lifecycle(&self, event: LifecycleEvent) {
        self.emit(RuntimeEvent::Lifecycle(event));
    }

    /// Apply one adapter event to the session index and the active runs, and
    /// forward it with any session/run changes in one ordered publish. A pump
    /// that woke after its instance was removed or its service started closing
    /// drops the event here instead of resurrecting a cleared record.
    ///
    /// Tombstoned (retired/hidden background) sessions are permanently absent
    /// from the session index, including on late session events and refreshes.
    /// Their raw harness event is still forwarded on this transparent stream;
    /// the T12 visibility/door layer must filter raw events by the durable
    /// hidden-session marker until T09/T12 own that projection.
    ///
    /// Returns the run actions (background retirement or a re-triggered
    /// interrupt) the pump must finish after this publish.
    fn publish_harness_event(&self, key: &InstanceKey, event: HarnessEvent) -> Vec<RunAction> {
        let mut state = lock_state(self);
        if state.phase != ServicePhase::Open || !state.instances.contains_key(key) {
            return Vec::new();
        }
        let instance_handle = state
            .instances
            .get(key)
            .map(|entry| Arc::clone(&entry.handle));
        let retired_event = event_session_id(&event).is_some_and(|session| {
            state
                .retired_sessions
                .contains(&(key.0.clone(), session.clone()))
        });
        let session_event = if retired_event {
            None
        } else {
            state
                .sessions
                .record_event(&key.0, key.1.as_deref(), &event)
        };
        let instance_outcome = match &event {
            HarnessEvent::Exited => Some(RunOutcome::Failed(format!(
                "unavailable: harness {} exited",
                key.0
            ))),
            HarnessEvent::Disconnected { reason } => Some(RunOutcome::Failed(match reason {
                Some(reason) => format!("unavailable: harness {} disconnected: {reason}", key.0),
                None => format!("unavailable: harness {} disconnected", key.0),
            })),
            HarnessEvent::Error {
                session: None,
                message,
                ..
            } => Some(RunOutcome::Failed(message.clone())),
            _ => None,
        };
        let mut actions = Vec::new();
        let mut updates = StateUpdates::default();
        let mut ask_events = Vec::new();
        observe_ask_event(&mut state, key, &event, &mut ask_events);
        if instance_outcome.is_some() {
            withdraw_asks_for_instance(&mut state, key, &mut updates);
        }
        let pending_roots = pending_ask_roots(&state.asks);
        for entry in state.runs.values_mut() {
            if entry.record.is_terminal() || entry.settling {
                continue;
            }
            if !run_on_instance(&entry.record, key) {
                continue;
            }
            if let Some(outcome) = &instance_outcome {
                entry.send_abort.store(true, Ordering::SeqCst);
                let outcome = outcome.clone();
                if entry.needs_background_retirement() {
                    entry.settling = true;
                    actions.push(RunAction::Settlement(RunSettlement {
                        run: entry.record.id.clone(),
                        outcome,
                    }));
                } else {
                    let record = settle_entry_now(entry, outcome);
                    updates.settled(record);
                }
                continue;
            }
            if !entry.prompt_active() {
                continue;
            }
            let Some(run_session) = entry.record.session.clone() else {
                continue;
            };
            let mut outcome = None;
            match &event {
                HarnessEvent::SessionStatus { session, state } if session == &run_session => {
                    let is_start = matches!(state, SessionState::Busy | SessionState::Retry);
                    if entry.awaiting_turn_start {
                        if is_start {
                            entry.awaiting_turn_start = false;
                            entry.idle_seen = false;
                            entry.turn.observe_status(*state);
                            if entry.cancel_requested
                                && let Some(handle) = &instance_handle
                            {
                                actions.push(RunAction::Interrupt {
                                    run: entry.record.id.clone(),
                                    handle: Arc::clone(handle),
                                    session: run_session.clone(),
                                });
                            }
                        } else if *state == SessionState::Idle && entry.cancel_requested {
                            // A cancelled follow-up may stop before Busy; Idle
                            // is then its terminal evidence. A non-cancelled
                            // follow-up still ignores Idle here so a late idle
                            // from the previous turn cannot win the new run.
                            outcome = Some(RunOutcome::Cancelled {
                                error: entry.interrupt_error.clone(),
                            });
                        }
                    } else {
                        entry.turn.observe_status(*state);
                        if is_start {
                            entry.idle_seen = false;
                            if entry.cancel_requested
                                && let Some(handle) = &instance_handle
                            {
                                actions.push(RunAction::Interrupt {
                                    run: entry.record.id.clone(),
                                    handle: Arc::clone(handle),
                                    session: run_session.clone(),
                                });
                            }
                        } else if *state == SessionState::Idle {
                            if entry.cancel_requested {
                                outcome = Some(RunOutcome::Cancelled {
                                    error: entry.interrupt_error.clone(),
                                });
                            } else if pending_roots
                                .contains(&(entry.record.harness.clone(), run_session.clone()))
                            {
                                // The turn stopped while a permission/question
                                // is still pending. Remember the idle; resolving
                                // the last ask completes the run.
                                entry.idle_seen = true;
                            } else if entry.turn.can_settle_on_idle() {
                                outcome = Some(RunOutcome::Completed(entry.turn.final_text()));
                            }
                        }
                    }
                }
                HarnessEvent::MessageSnapshot { message } if message.session == run_session => {
                    if !entry.awaiting_turn_start {
                        entry.turn.observe_message(message);
                    }
                }
                HarnessEvent::PartSnapshot { part } if part.session == run_session => {
                    if !entry.awaiting_turn_start {
                        entry.turn.observe_part(part);
                    }
                }
                HarnessEvent::PartRemoved { session, part_id } if session == &run_session => {
                    if !entry.awaiting_turn_start {
                        entry.turn.observe_part_removed(part_id);
                    }
                }
                HarnessEvent::Error {
                    session: Some(session),
                    message,
                    ..
                } if session == &run_session => {
                    // A session-scoped error is terminal evidence even before
                    // Busy: adapters can fail an async prompt without ever
                    // announcing a turn start.
                    if entry.cancel_requested {
                        outcome = Some(RunOutcome::Cancelled {
                            error: entry
                                .interrupt_error
                                .clone()
                                .or_else(|| Some(message.clone())),
                        });
                    } else {
                        outcome = Some(RunOutcome::Failed(message.clone()));
                    }
                }
                _ => {}
            }
            let Some(outcome) = outcome else {
                continue;
            };
            if entry.needs_background_retirement() {
                entry.settling = true;
                actions.push(RunAction::Settlement(RunSettlement {
                    run: entry.record.id.clone(),
                    outcome,
                }));
            } else {
                let record = settle_entry_now(entry, outcome);
                updates.settled(record);
            }
        }
        actions.extend(reconcile_run_asks(&mut state, &mut updates));
        let mut events = Vec::with_capacity(3 + ask_events.len() + updates.events.len());
        events.push(RuntimeEvent::Harness {
            harness: key.0.clone(),
            directory: key.1.clone(),
            event,
        });
        if let Some(session_event) = session_event {
            events.push(RuntimeEvent::Session(session_event));
        }
        events.extend(ask_events);
        events.extend(updates.events);
        publish_events(&mut state, &events);
        for (run, record) in updates.watches {
            if let Some(entry) = state.runs.get(&run) {
                let _ = entry.watch.send_replace(record);
            }
        }
        actions
    }
}

impl RuntimeService {
    /// Start a headless service over a registry. Instances are created and
    /// stopped only through this service.
    pub fn new(registry: HarnessRegistry) -> Self {
        Self::with_config(registry, RuntimeServiceConfig::default())
    }

    /// Start a service with an explicit availability policy.
    pub fn with_config(registry: HarnessRegistry, config: RuntimeServiceConfig) -> Self {
        Self::with_config_inner(registry, config, None, Arc::new(SystemAutoAllowClock))
    }

    /// Start a service rooted at explicit runtime-owned document paths. This
    /// is the scratch-path seam for probes and embedded hosts.
    pub fn with_paths(registry: HarnessRegistry, paths: RuntimePaths) -> Self {
        let mut config = RuntimeServiceConfig::default();
        config.paths = paths;
        Self::with_config(registry, config)
    }

    /// Start a service with an explicit auto-allow policy and clock/random
    /// source. Production hosts use `new`/`with_config` and update the policy
    /// live; tests inject a deterministic clock here.
    pub fn with_auto_allow(
        registry: HarnessRegistry,
        policy: AutoAllowPolicy,
        clock: Arc<dyn AutoAllowClock>,
    ) -> Self {
        Self::with_config_inner(
            registry,
            RuntimeServiceConfig::default(),
            Some(policy),
            clock,
        )
    }

    fn with_config_inner(
        registry: HarnessRegistry,
        config: RuntimeServiceConfig,
        auto_allow_override: Option<AutoAllowPolicy>,
        auto_allow_clock: Arc<dyn AutoAllowClock>,
    ) -> Self {
        let paths = config.paths.clone();
        let (mut settings, model_cache) = if auto_allow_override.is_some() {
            (AppSettings::default(), Vec::new())
        } else {
            (
                load_settings_file(&paths.settings_file),
                load_model_cache_file(&paths.models_cache_file),
            )
        };
        let auto_allow_policy = match auto_allow_override {
            Some(policy) => {
                settings.auto_allow_always = Some(policy.enabled);
                settings.auto_allow_instant = policy.instant;
                settings.auto_allow_default_min_seconds = policy.default_min_seconds;
                settings.auto_allow_default_max_seconds = policy.default_max_seconds;
                settings.auto_allow_away_min_seconds = policy.away_min_seconds;
                settings.auto_allow_away_max_seconds = policy.away_max_seconds;
                settings.workday_start_hour = policy.workday_start_hour;
                settings.lunch_start_hour = policy.lunch_start_hour;
                settings.lunch_end_hour = policy.lunch_end_hour;
                settings.off_hours_start_hour = policy.off_hours_start_hour;
                policy
            }
            None => AutoAllowPolicy::from_settings(&settings),
        };
        let host = HarnessHost::new(registry.clone());
        Self {
            shared: Arc::new(ServiceShared {
                registry,
                config,
                host: Mutex::new(host),
                lifecycle: tokio::sync::Mutex::new(()),
                storage: tokio::sync::Mutex::new(()),
                state: Mutex::new(ServiceState {
                    sessions: SessionIndex::new(),
                    subscribers: Vec::new(),
                    instances: BTreeMap::new(),
                    pending: BTreeSet::new(),
                    runs: BTreeMap::new(),
                    retired_sessions: BTreeSet::new(),
                    asks: BTreeMap::new(),
                    auto_allow_policy,
                    auto_allow_clock,
                    settings,
                    model_cache,
                    phase: ServicePhase::Open,
                }),
            }),
        }
    }

    /// Subscribe to the typed event stream. Each subscriber gets every event
    /// published after it subscribed, in order; a subscriber that closes is
    /// dropped on the next publish. While the service is closing or closed the
    /// returned receiver is already closed.
    pub fn subscribe(&self) -> Receiver<RuntimeEvent> {
        let (sender, receiver) = unbounded();
        let mut state = lock_state(&self.shared);
        if state.phase == ServicePhase::Open {
            state.subscribers.push(sender);
        }
        receiver
    }

    /// Whether shutdown has been requested (the service is closing or closed).
    pub fn is_shutdown(&self) -> bool {
        lock_state(&self.shared).phase != ServicePhase::Open
    }

    /// The live auto-allow policy. T08 will call [`Self::set_auto_allow_policy`]
    /// after validating a settings mutation.
    pub fn auto_allow_policy(&self) -> AutoAllowPolicy {
        lock_state(&self.shared).auto_allow_policy.clone()
    }

    /// Replace the live auto-allow policy. Turning it off is visible at once:
    /// pending permission countdowns are cleared and an `AskEvent::Updated`
    /// parks each affected ask for a person. Turning it on does not retroactively
    /// arm asks that were already parked. Existing asks and countdowns are
    /// otherwise preserved.
    pub fn set_auto_allow_policy(&self, policy: AutoAllowPolicy) {
        let mut state = lock_state(&self.shared);
        let mut updates = StateUpdates::default();
        apply_auto_allow_policy(&mut state, policy, &mut updates);
        publish_state_updates(&mut state, updates);
    }

    /// Replace the clock/random source used when arming a new countdown.
    pub fn set_auto_allow_clock(&self, clock: Arc<dyn AutoAllowClock>) {
        lock_state(&self.shared).auto_allow_clock = clock;
    }

    /// The current in-memory settings snapshot. Construction loads (or falls
    /// back to defaults for) the runtime-owned settings document; this read
    /// never touches the file.
    pub async fn settings(&self) -> Result<AppSettings, ServiceError> {
        Ok(lock_state(&self.shared).settings.clone())
    }

    /// Validate and normalize a full candidate settings document, write it
    /// atomically to the runtime-owned path, and only then swap in the new
    /// snapshot and live effects (auto-allow policy, defaults). Invalid input
    /// or a save failure leaves both memory and disk untouched and returns a
    /// typed `invalid:` / `unavailable:` error. The lifecycle lock serializes
    /// this mutation against shutdown: a save that begins first completes and
    /// is visible before shutdown, while one arriving after shutdown is
    /// refused with [`ServiceError::Shutdown`] before any write or swap.
    pub async fn set_settings(&self, candidate: AppSettings) -> Result<AppSettings, ServiceError> {
        let _lifecycle = self.shared.lifecycle.lock().await;
        let _storage = self.shared.storage.lock().await;
        if self.is_shutdown() {
            return Err(ServiceError::Shutdown);
        }
        let normalized = normalize_settings(candidate)
            .map_err(|message| ServiceError::Invalid(format!("settings: {message}")))?;
        let path = self.shared.config.paths.settings_file.clone();
        let to_save = normalized.clone();
        tokio::task::spawn_blocking(move || save_settings_file(&path, &to_save))
            .await
            .map_err(|error| {
                ServiceError::Unavailable(format!("settings save task failed: {error}"))
            })?
            .map_err(ServiceError::Unavailable)?;
        self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let policy = AutoAllowPolicy::from_settings(&normalized);
            state.settings = normalized.clone();
            apply_auto_allow_policy(state, policy, &mut updates);
            (updates, ())
        });
        Ok(normalized)
    }

    /// The live default harness/model/variant/agent a prompt or door resolver
    /// should use. Updated immediately by a successful [`Self::set_settings`].
    pub fn runtime_defaults(&self) -> RuntimeDefaults {
        let state = lock_state(&self.shared);
        RuntimeDefaults::from_settings(&state.settings)
    }

    /// The runtime-owned model cache read API. Missing/unsupported/corrupt
    /// documents read empty at construction and stay untouched until an
    /// explicit save or regeneration.
    pub async fn model_cache(&self) -> Result<Vec<ModelInfo>, ServiceError> {
        Ok(lock_state(&self.shared).model_cache.clone())
    }

    /// Atomically replace the runtime-owned model cache and in-memory snapshot.
    /// Entries are normalized (trimmed keys, placeholders and duplicates
    /// dropped). A save failure leaves memory and disk unchanged. An explicit
    /// empty save deliberately writes a valid empty current-schema cache and
    /// the in-memory snapshot follows it (the legacy app helper keeps its
    /// skip-empty behavior). Serialized against shutdown like `set_settings`.
    pub async fn save_model_cache(
        &self,
        models: &[ModelInfo],
    ) -> Result<Vec<ModelInfo>, ServiceError> {
        let _lifecycle = self.shared.lifecycle.lock().await;
        let _storage = self.shared.storage.lock().await;
        if self.is_shutdown() {
            return Err(ServiceError::Shutdown);
        }
        self.persist_model_cache_entries(models.to_vec()).await
    }

    /// Fetch the harness model catalog, merge it into the cache (replacing
    /// that harness's rows), atomically write the current-schema cache and
    /// return the live models. T12/T14 use this single-writer refresh path.
    /// An empty catalog removes that harness's rows and writes the merged
    /// result even when that is an empty current-schema document; the
    /// in-memory snapshot follows. The write is serialized against shutdown.
    pub async fn refresh_models(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<Vec<Model>, ServiceError> {
        let models = self.models(harness, directory).await?;
        let infos: Vec<ModelInfo> = models
            .iter()
            .cloned()
            .map(|model| cached_model(harness, model))
            .collect();
        let _lifecycle = self.shared.lifecycle.lock().await;
        let _storage = self.shared.storage.lock().await;
        if self.is_shutdown() {
            return Err(ServiceError::Shutdown);
        }
        let mut entries = {
            let state = lock_state(&self.shared);
            let mut entries = state.model_cache.clone();
            entries.retain(|model| &model.harness != harness);
            entries
        };
        entries.extend(infos);
        self.persist_model_cache_entries(entries).await?;
        Ok(models)
    }

    /// Refresh from the adapter and return the updated cache snapshot.
    pub async fn refresh_model_cache(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<Vec<ModelInfo>, ServiceError> {
        let _ = self.refresh_models(harness, directory).await?;
        self.model_cache().await
    }

    async fn persist_model_cache_entries(
        &self,
        entries: Vec<ModelInfo>,
    ) -> Result<Vec<ModelInfo>, ServiceError> {
        if self.is_shutdown() {
            return Err(ServiceError::Shutdown);
        }
        let path = self.shared.config.paths.models_cache_file.clone();
        let to_save = entries;
        let saved = tokio::task::spawn_blocking(move || save_model_cache_file(&path, &to_save))
            .await
            .map_err(|error| {
                ServiceError::Unavailable(format!("model cache save task failed: {error}"))
            })?
            .map_err(ServiceError::Unavailable)?;
        let mut state = lock_state(&self.shared);
        state.model_cache = saved.clone();
        Ok(saved)
    }

    /// Take ownership of an adapter the caller already built. The descriptor
    /// must exist and match the adapter's scope; it becomes a normal service
    /// instance on the next start and is stopped with the rest. Prefer
    /// [`Self::start_harness`], which builds the adapter from its descriptor.
    pub fn register_instance(&self, harness: Box<dyn Harness>) -> Result<(), ServiceError> {
        let id = harness.id();
        let scope = harness.scope();
        let key = self.resolve_key(&id, scope.as_deref(), false)?;
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        let mut host = lock_host(&self.shared);
        host.register_instance(harness)
            .map_err(ServiceError::from)?;
        drop(host);
        state.pending.insert(key);
        Ok(())
    }

    /// Every registered descriptor's metadata, in registry order. A workspace
    /// harness with a live instance reports that instance's workspace and
    /// health; one with none reports `not running` and no directory. Use
    /// [`Self::harness_metadata`] to address one workspace instance directly.
    pub async fn harnesses(&self) -> Result<Vec<HarnessMetadata>, ServiceError> {
        let ids: Vec<HarnessId> = self
            .shared
            .registry
            .iter()
            .map(|descriptor| descriptor.id.clone())
            .collect();
        let mut metadata = Vec::with_capacity(ids.len());
        for id in ids {
            let running_key = {
                let state = lock_state(&self.shared);
                state
                    .instances
                    .keys()
                    .find(|(harness, _)| harness == &id)
                    .cloned()
            };
            let key = running_key.unwrap_or_else(|| (id, None));
            metadata.push(self.metadata_for_key(&key).await?);
        }
        Ok(metadata)
    }

    /// One harness scope's metadata and current health. A workspace harness
    /// needs its folder; an app-wide harness ignores the folder argument. A
    /// disabled harness reports `Disabled` rather than failing this read.
    pub async fn harness_metadata(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<HarnessMetadata, ServiceError> {
        let key = self.resolve_key(harness, directory, false)?;
        self.metadata_for_key(&key).await
    }

    /// Metadata for every instance currently running in the service, ordered
    /// by harness and workspace.
    pub async fn running_harnesses(&self) -> Result<Vec<HarnessMetadata>, ServiceError> {
        let keys: Vec<InstanceKey> = {
            let state = lock_state(&self.shared);
            state.instances.keys().cloned().collect()
        };
        let mut metadata = Vec::with_capacity(keys.len());
        for key in keys {
            let still_running = {
                let state = lock_state(&self.shared);
                state.instances.contains_key(&key)
            };
            if still_running {
                metadata.push(self.metadata_for_key(&key).await?);
            }
        }
        Ok(metadata)
    }

    /// Start the harness instance for an id and scope. Starting an already
    /// running instance is a no-op that returns the current metadata. A
    /// workspace harness requires its folder; an app-wide one ignores it.
    pub async fn start_harness(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<HarnessMetadata, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        self.start_key(key).await
    }

    /// Stop one harness instance and remove it from the service. Stopping an
    /// instance that is not running is a no-op. A stop failure leaves the
    /// instance tracked (and its adapter registered with the host) so a later
    /// stop or shutdown retries it; only a successful stop removes the instance
    /// and announces `HarnessStopped`. The adapter's own stop path owns its
    /// managed child or attached connection; this service never spawns or
    /// reaps children itself.
    pub async fn stop_harness(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<(), ServiceError> {
        let key = self.resolve_key(harness, directory, false)?;
        let _lifecycle = self.shared.lifecycle.lock().await;
        let (entry, run_tasks) = {
            let mut state = lock_state(&self.shared);
            let mut updates = StateUpdates::default();
            let outcome = RunOutcome::Interrupted {
                error: Some(format!("unavailable: harness {} stopped", key.0)),
            };
            let tasks = settle_active_runs(
                &mut state,
                &outcome,
                |record| run_on_instance(record, &key),
                &mut updates,
            );
            withdraw_asks_for_instance(&mut state, &key, &mut updates);
            let entry = state.instances.remove(&key);
            publish_state_updates(&mut state, updates);
            (entry, tasks)
        };
        abort_run_tasks(run_tasks).await;
        let Some(mut entry) = entry else {
            // A pre-registered adapter that never started (or a stop retried
            // after shutdown) is still the host's; keep it there until stop
            // succeeds so a failure stays retryable.
            let shared = Arc::clone(&self.shared);
            let stop_key = key.clone();
            let result = tokio::task::spawn_blocking(move || -> Result<(), HarnessError> {
                let handle = {
                    let host = lock_host(&shared);
                    host.handle_at(&stop_key.0, stop_key.1.as_deref())
                };
                let Some(handle) = handle else {
                    return Ok(());
                };
                let result = lock_harness(&handle).stop();
                if result.is_ok() {
                    lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
                }
                result
            })
            .await;
            let stopped = match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(ServiceError::from(error)),
                Err(error) => Err(task_failure("stop", &error)),
            };
            stopped?;
            let mut state = lock_state(&self.shared);
            state.pending.remove(&key);
            return Ok(());
        };
        abort_pump(entry.pump.take()).await;
        let shared = Arc::clone(&self.shared);
        let stop_key = key.clone();
        let stop_handle = Arc::clone(&entry.handle);
        let result = tokio::task::spawn_blocking(move || -> Result<(), HarnessError> {
            let result = lock_harness(&stop_handle).stop();
            if result.is_ok() {
                lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
            }
            result
        })
        .await;
        let stopped = match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(ServiceError::from(error)),
            Err(error) => Err(task_failure("stop", &error)),
        };
        match stopped {
            Ok(()) => {
                let mut state = lock_state(&self.shared);
                state.pending.remove(&key);
                drop(state);
                self.shared.emit_lifecycle(LifecycleEvent::HarnessStopped {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                });
                Ok(())
            }
            Err(error) => {
                // Preserve the failed instance. While the service is open,
                // restore its pump so later events keep flowing; a closing
                // service waits for the next shutdown retry instead.
                let phase = lock_state(&self.shared).phase;
                let events = if phase == ServicePhase::Open {
                    self.events_for(&entry.handle).await.ok()
                } else {
                    None
                };
                let mut state = lock_state(&self.shared);
                if state.phase == ServicePhase::Open
                    && let Some(events) = events
                {
                    entry.pump = Some(spawn_pump(&self.shared, key.clone(), events));
                }
                state.instances.insert(key, entry);
                Err(error)
            }
        }
    }

    /// The current health of one harness instance. A harness with no running
    /// instance reports `Unavailable` with a named detail rather than failing.
    pub async fn health(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<HarnessHealth, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let (handle, phase) = {
            let state = lock_state(&self.shared);
            (
                state
                    .instances
                    .get(&key)
                    .map(|entry| Arc::clone(&entry.handle)),
                state.phase,
            )
        };
        if let Some(handle) = handle {
            let handle_for_health = Arc::clone(&handle);
            return tokio::task::spawn_blocking(move || lock_harness(&handle_for_health).health())
                .await
                .map_err(|error| task_failure("health", &error));
        }
        if phase != ServicePhase::Open {
            return Ok(HarnessHealth::unavailable("runtime service is shut down"));
        }
        Ok(HarnessHealth::unavailable(format!(
            "harness {harness} is not running"
        )))
    }

    /// The model catalog from the harness adapter, starting the instance on
    /// demand when it is not running yet.
    pub async fn models(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<Vec<Model>, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let handle = self.ensure_started_key(key).await?;
        let models = tokio::task::spawn_blocking(move || lock_harness(&handle).models())
            .await
            .map_err(|error| task_failure("models", &error))?
            .map_err(ServiceError::from)?;
        Ok(models)
    }

    /// Run one harness-namespace call against the instance for an id and
    /// scope. The call is parsed before the instance is touched (a typo cannot
    /// start a harness), the instance starts on demand and the adapter runs on
    /// a blocking worker. The result is the same typed JSON the harness call
    /// vocabulary returns; errors keep its prefixes. Session creation and
    /// listing with runtime ownership go through [`Self::create_session`] and
    /// [`Self::refresh_sessions`]; a raw call only updates the index when its
    /// adapter emits the matching session event.
    pub async fn call(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        method: &str,
        params: &Value,
    ) -> Result<Value, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let call = Call::parse(method, params, key.1.as_deref()).map_err(ServiceError::Call)?;
        let handle = self.ensure_started_key(key).await?;
        let result = tokio::task::spawn_blocking(move || {
            let mut instance = lock_harness(&handle);
            call.execute(instance.as_mut())
        })
        .await
        .map_err(|error| task_failure("call", &error))?;
        result.map_err(ServiceError::Call)
    }

    /// Create a session through the harness namespace and record it in the
    /// session index. The harness starts on demand; the session is
    /// `external` because it was created through the harness-namespace create
    /// path (a runtime-owned prompt turn records `runtime` instead).
    pub async fn create_session(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        spec: NewSession,
    ) -> Result<SessionRecord, ServiceError> {
        self.create_session_with_ownership(harness, directory, spec, SessionOwnership::External)
            .await
    }

    /// Create a session and record the supplied ownership. The index promotes
    /// an unmanaged record to the requested owner, while an existing `external`
    /// or `runtime` owner is preserved (an external session is never adopted by
    /// this call).
    pub async fn create_session_with_ownership(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        mut spec: NewSession,
        ownership: SessionOwnership,
    ) -> Result<SessionRecord, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        if spec.directory.is_none() {
            spec.directory = key.1.clone();
        }
        let requested_directory = spec.directory.clone();
        let handle = self.ensure_started_key(key.clone()).await?;
        let summary =
            tokio::task::spawn_blocking(move || lock_harness(&handle).create_session(spec))
                .await
                .map_err(|error| task_failure("create session", &error))?
                .map_err(ServiceError::from)?;
        let session = summary.id.clone();
        let record_directory = summary
            .directory
            .clone()
            .or(requested_directory)
            .or_else(|| key.1.clone());
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        if state
            .retired_sessions
            .contains(&(key.0.clone(), session.clone()))
        {
            return Err(ServiceError::Invalid(format!(
                "session {session} was retired and cannot be recreated"
            )));
        }
        if ownership == SessionOwnership::Runtime
            && let Some(existing) = state.sessions.get(&key.0, &session)
            && existing.ownership == SessionOwnership::External
        {
            // Preserve the T05 ownership rule: an explicit runtime create
            // never claims or alters an external record. The prompt path then
            // verifies the returned ownership before it binds/prompts.
            return Ok(existing.clone());
        }
        let event = state
            .sessions
            .record_created(&key.0, summary, record_directory, ownership);
        let record = state
            .sessions
            .get(&key.0, &session)
            .cloned()
            .ok_or_else(|| {
                ServiceError::from(HarnessError::Failed(format!(
                    "session {session} was not recorded"
                )))
            })?;
        if let Some(event) = event {
            publish_events(
                &mut state,
                std::slice::from_ref(&RuntimeEvent::Session(event)),
            );
        }
        Ok(record)
    }

    /// Claim an unmanaged session for an owner through the service. An
    /// existing `external` or `runtime` owner is preserved, so this cannot
    /// adopt an external session or downgrade a runtime-owned one; the current
    /// record is returned either way. It never creates a record.
    pub async fn set_session_ownership(
        &self,
        harness: &HarnessId,
        session: &SessionId,
        ownership: SessionOwnership,
    ) -> Result<SessionRecord, ServiceError> {
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        let event = state.sessions.set_ownership(harness, session, ownership);
        let record = state
            .sessions
            .get(harness, session)
            .cloned()
            .ok_or_else(|| ServiceError::UnknownSession {
                harness: harness.clone(),
                session: session.clone(),
            })?;
        if let Some(event) = event {
            publish_events(
                &mut state,
                std::slice::from_ref(&RuntimeEvent::Session(event)),
            );
        }
        Ok(record)
    }

    /// The indexed sessions, ordered by harness and session id. This reads the
    /// index; use [`Self::refresh_sessions`] to pull the adapter's list.
    pub async fn list_sessions(&self) -> Result<Vec<SessionRecord>, ServiceError> {
        let state = lock_state(&self.shared);
        Ok(state.sessions.list())
    }

    /// One indexed session by harness and id.
    pub async fn get_session(
        &self,
        harness: &HarnessId,
        session: &SessionId,
    ) -> Result<SessionRecord, ServiceError> {
        let state = lock_state(&self.shared);
        state
            .sessions
            .get(harness, session)
            .cloned()
            .ok_or_else(|| ServiceError::UnknownSession {
                harness: harness.clone(),
                session: session.clone(),
            })
    }

    /// Submit a runtime-owned prompt turn and return its queued snapshot
    /// immediately. A new-session run creates a `runtime` session; a follow-up
    /// targets an existing `runtime` session or adopts an `unmanaged` one.
    /// An `external` session is refused with an `invalid:` error. The prompt
    /// and session work continue without any subscriber.
    pub async fn submit_prompt(
        &self,
        request: RunPromptRequest,
    ) -> Result<RunRecord, ServiceError> {
        let key = self.resolve_key(&request.harness, request.directory.as_deref(), true)?;
        let background = request.background || request.prompt.background;
        let mut prompt = request.prompt.clone();
        prompt.background = background;
        let run_id = next_run_id();
        let record = {
            let mut state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let mut events = Vec::new();
            let mut workspace_directory = request.directory.clone().or_else(|| key.1.clone());
            let awaiting_turn_start = request.session.is_some();
            if let Some(session) = &request.session {
                let Some(existing) = state.sessions.get(&request.harness, session).cloned() else {
                    return Err(ServiceError::UnknownSession {
                        harness: request.harness.clone(),
                        session: session.clone(),
                    });
                };
                if existing.ownership == SessionOwnership::External {
                    return Err(ServiceError::Invalid(format!(
                        "session {session} is external and cannot be prompted by the runtime"
                    )));
                }
                let active_run = state.runs.values().any(|entry| {
                    !entry.record.is_terminal()
                        && entry.record.harness == request.harness
                        && entry.record.session.as_ref() == Some(session)
                });
                if existing.running || active_run {
                    return Err(ServiceError::SessionBusy {
                        harness: request.harness.clone(),
                        session: session.clone(),
                    });
                }
                match existing.ownership {
                    SessionOwnership::Unmanaged => {
                        if let Some(event) = state.sessions.set_ownership(
                            &request.harness,
                            session,
                            SessionOwnership::Runtime,
                        ) {
                            events.push(RuntimeEvent::Session(event));
                        }
                    }
                    SessionOwnership::External | SessionOwnership::Runtime => {}
                }
                if workspace_directory.is_none() {
                    workspace_directory = existing.directory.clone();
                }
            }
            let mut new_session = request.new_session.clone();
            if new_session.directory.is_none() {
                new_session.directory = workspace_directory.clone();
            }
            if new_session.choice == ModelChoice::default() {
                new_session.choice = prompt.choice.clone();
            }
            let now = now_ms();
            let record = RunRecord {
                id: run_id.clone(),
                state: RunState::Queued,
                owner: RunOwnership::Runtime,
                harness: request.harness.clone(),
                directory: workspace_directory.clone(),
                session: request.session.clone(),
                session_ownership: Some(SessionOwnership::Runtime),
                prompt: prompt.clone(),
                result: None,
                error: None,
                background,
                created_ms: now,
                updated_ms: now,
            };
            let (watch, _receiver) = watch::channel(record.clone());
            state.runs.insert(
                run_id.clone(),
                RunEntry {
                    record: record.clone(),
                    watch,
                    task: None,
                    turn: TurnTracker::default(),
                    send_abort: Arc::new(AtomicBool::new(false)),
                    prompt_sent: false,
                    prompt_sending: false,
                    session_created_by_run: false,
                    awaiting_turn_start,
                    cancel_requested: false,
                    interrupt_error: None,
                    idle_seen: false,
                    settling: false,
                },
            );
            events.push(RuntimeEvent::Run(RunEvent::Submitted(record.clone())));
            publish_events(&mut state, &events);
            let plan = RunPlan {
                harness: request.harness.clone(),
                key,
                directory: workspace_directory,
                session: request.session.clone(),
                new_session,
                prompt,
                background,
            };
            let service = self.clone();
            let task_run = run_id.clone();
            let task = tokio::spawn(async move {
                service.drive_run(task_run, plan).await;
            });
            if let Some(entry) = state.runs.get_mut(&run_id) {
                entry.task = Some(task);
            }
            record
        };
        Ok(record)
    }

    /// One run by its stable id.
    pub async fn get_run(&self, run: &RunId) -> Result<RunRecord, ServiceError> {
        let state = lock_state(&self.shared);
        state
            .runs
            .get(run)
            .map(|entry| entry.record.clone())
            .ok_or_else(|| ServiceError::UnknownRun(run.clone()))
    }

    /// Every run, newest first by creation time then id.
    pub async fn list_runs(&self) -> Result<Vec<RunRecord>, ServiceError> {
        let state = lock_state(&self.shared);
        let mut runs: Vec<RunRecord> = state
            .runs
            .values()
            .map(|entry| entry.record.clone())
            .collect();
        runs.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(runs)
    }

    /// Wait until a run reaches a terminal state and return its record.
    pub async fn wait_run(&self, run: &RunId) -> Result<RunRecord, ServiceError> {
        let mut watch = {
            let state = lock_state(&self.shared);
            state
                .runs
                .get(run)
                .map(|entry| entry.watch.subscribe())
                .ok_or_else(|| ServiceError::UnknownRun(run.clone()))?
        };
        loop {
            let record = watch.borrow_and_update().clone();
            if record.is_terminal() {
                return Ok(record);
            }
            if watch.changed().await.is_err() {
                return Ok(watch.borrow().clone());
            }
        }
    }

    /// Cancel a run. A terminal run is returned unchanged, and a repeated
    /// cancel while the request is already pending returns the current record
    /// without interrupting again. Before the prompt is sent the cancel is
    /// latched (no prompt is sent afterwards) and the run settles `cancelled`
    /// once any in-flight session creation finishes. A prompt that is already
    /// in flight finishes its send before cancellation acts. Once the prompt
    /// is sent the session is interrupted, but the run keeps observing until
    /// the turn actually stops (`Idle`, a session error, or stop/shutdown);
    /// only then does it settle `cancelled` (with an interrupt failure
    /// recorded if one occurred). When a `Waiting` run already saw `Idle` while
    /// its asks were pending, cancelling settles it `Cancelled` immediately
    /// (still through the background-retirement path when applicable) and
    /// reconciles the run so `wait_run` returns. Waiters can always use
    /// [`Self::wait_run`] for the terminal record.
    pub async fn cancel_run(&self, run: &RunId) -> Result<RunRecord, ServiceError> {
        enum Decision {
            Wait,
            Return(RunRecord),
            Interrupt {
                handle: Option<HarnessHandle>,
                session: SessionId,
            },
        }
        let decision = {
            let mut state = lock_state(&self.shared);
            let (
                settling,
                cancel_requested,
                harness,
                directory,
                session,
                prompt_sent,
                prompt_sending,
                record,
            ) = {
                let Some(entry) = state.runs.get(run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(entry.record.clone());
                }
                (
                    entry.settling,
                    entry.cancel_requested,
                    entry.record.harness.clone(),
                    entry.record.directory.clone(),
                    entry.record.session.clone(),
                    entry.prompt_sent,
                    entry.prompt_sending,
                    entry.record.clone(),
                )
            };
            if settling {
                Decision::Wait
            } else if cancel_requested {
                Decision::Return(record)
            } else {
                let interrupt_now = prompt_sent && !prompt_sending && session.is_some();
                let handle = if interrupt_now {
                    let key =
                        instance_key_for(&self.shared.registry, &harness, directory.as_deref());
                    state
                        .instances
                        .get(&key)
                        .map(|entry| Arc::clone(&entry.handle))
                } else {
                    None
                };
                let entry = state.runs.get_mut(run).expect("run was looked up");
                entry.cancel_requested = true;
                entry.send_abort.store(true, Ordering::SeqCst);
                let record = entry.record.clone();
                if interrupt_now {
                    Decision::Interrupt {
                        handle,
                        session: session.expect("the session was checked"),
                    }
                } else {
                    Decision::Return(record)
                }
            }
        };
        match decision {
            Decision::Wait => self.wait_run(run).await,
            Decision::Return(_record) => {
                self.reconcile_asks_now().await;
                self.get_run(run).await
            }
            Decision::Interrupt { handle, session } => {
                if let Some(handle) = handle {
                    let interrupt_error = self
                        .interrupt_session(&handle, &session)
                        .await
                        .err()
                        .map(|error| ServiceError::from(error).to_string());
                    if let Some(error) = interrupt_error {
                        self.record_interrupt_error(run, error);
                    }
                }
                self.reconcile_asks_now().await;
                self.get_run(run).await
            }
        }
    }

    /// Submit a runtime-owned prompt, wait for its terminal record and return
    /// the final assistant text. A run that did not complete returns the
    /// terminal state/error as a typed [`ServiceError::RunTerminated`].
    pub async fn run_prompt(&self, request: RunPromptRequest) -> Result<String, ServiceError> {
        let submitted = self.submit_prompt(request).await?;
        let terminal = self.wait_run(&submitted.id).await?;
        match terminal.state {
            RunState::Completed => Ok(terminal.result.clone().unwrap_or_default()),
            state => Err(ServiceError::RunTerminated {
                run: terminal.id,
                state,
                error: terminal.error,
            }),
        }
    }

    /// Pending permission/question asks, in deterministic harness/session/id
    /// order. Pending state lives in the service, not in a subscriber.
    pub async fn pending_asks(&self) -> Result<Vec<AskRecord>, ServiceError> {
        let state = lock_state(&self.shared);
        Ok(state
            .asks
            .values()
            .map(|entry| entry.record.clone())
            .collect())
    }

    /// One pending ask by its request id. Duplicate ids across sessions are
    /// reported as ambiguous instead of guessing.
    pub async fn get_ask(&self, id: &str) -> Result<AskRecord, ServiceError> {
        let state = lock_state(&self.shared);
        let mut matches = state.asks.values().filter(|entry| entry.record.id == id);
        let Some(first) = matches.next() else {
            return Err(ServiceError::UnknownAsk(id.to_string()));
        };
        if matches.next().is_some() {
            return Err(ServiceError::Invalid(format!(
                "ask id {id} is ambiguous across sessions"
            )));
        }
        Ok(first.record.clone())
    }

    /// Manually answer a pending permission ask. The reply goes through the
    /// adapter on a blocking worker; on success the pending ask and countdown
    /// are removed and a resolved event lands before any resumed run event. On
    /// adapter failure the ask stays pending, parked with no countdown, a
    /// `ReplyFailed` ask event is emitted and the typed error is returned so a
    /// person can retry instead of facing a silent stuck card. Exception: if a
    /// harness `PermissionReplied` arrived while this reply was in flight, that
    /// deferred harness resolution wins instead (the ask is removed and a
    /// single `resolved_by: Harness` event lands; this call still returns the
    /// adapter error).
    pub async fn reply_permission(
        &self,
        id: &str,
        decision: PermissionDecision,
    ) -> Result<AskResolution, ServiceError> {
        let (key, saved, handle) = self.begin_ask_reply(id, AskKind::Permission)?;
        let error = match handle {
            Some(handle) => self
                .call_reply_permission(&handle, &saved.session, &saved.id, decision)
                .await
                .err(),
            None => Some(ServiceError::from(HarnessError::Unavailable(format!(
                "harness {} is not running",
                saved.harness
            )))),
        };
        if let Some(error) = error {
            let error_text = error.to_string();
            let _ = self
                .record_ask_failure(&key, &saved, false, error_text)
                .await;
            return Err(error);
        }
        let resolution = make_ask_resolution(
            &saved,
            AskOutcome::Permission(decision),
            AskResolvedBy::Runtime,
            false,
        );
        self.finish_ask_success(&key, &resolution).await;
        Ok(resolution)
    }

    /// Manually answer a pending question/form with a field-id-keyed
    /// [`FormAnswer`]. Questions never auto-answer; adapter failure keeps the
    /// ask pending, parked, with a `ReplyFailed` event and a typed error,
    /// unless a harness `QuestionResolved` arrived while the reply was in
    /// flight; that deferred resolution then wins (the call still returns the
    /// adapter error).
    pub async fn reply_question(
        &self,
        id: &str,
        answer: FormAnswer,
    ) -> Result<AskResolution, ServiceError> {
        let (key, saved, handle) = self.begin_ask_reply(id, AskKind::Question)?;
        let error = match handle {
            Some(handle) => self
                .call_reply_form(&handle, &saved.session, &saved.id, answer.clone())
                .await
                .err(),
            None => Some(ServiceError::from(HarnessError::Unavailable(format!(
                "harness {} is not running",
                saved.harness
            )))),
        };
        if let Some(error) = error {
            let error_text = error.to_string();
            let _ = self
                .record_ask_failure(&key, &saved, false, error_text)
                .await;
            return Err(error);
        }
        let resolution = make_ask_resolution(
            &saved,
            AskOutcome::Question {
                summary: Some(form_answer_summary(&answer)),
                answer: Some(answer),
            },
            AskResolvedBy::Runtime,
            false,
        );
        self.finish_ask_success(&key, &resolution).await;
        Ok(resolution)
    }

    /// One explicit headless auto-allow tick (normally 1 Hz, driven by the
    /// host/T14 rather than a GUI timer). Decrements armed permission
    /// countdowns, publishes updated countdown facts, and answers due asks with
    /// `Always` only while auto-allow remains enabled. Questions are never
    /// armed or answered. Due adapter failures keep the ask pending with no
    /// countdown, emit `ReplyFailed` and appear in [`AutoAllowTick::failed`];
    /// a harness resolution deferred while that reply was in flight instead
    /// wins and appears in [`AutoAllowTick::resolved`].
    pub async fn tick_auto_allow(&self) -> Result<AutoAllowTick, ServiceError> {
        struct DueAsk {
            key: AskKey,
            record: AskRecord,
        }
        let mut due = Vec::new();
        {
            let mut state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let policy = state.auto_allow_policy.clone();
            let mut updates = StateUpdates::default();
            for (key, entry) in state.asks.iter_mut() {
                let Some(left) = entry.record.auto_countdown else {
                    continue;
                };
                let next = left - 1;
                if entry.replying {
                    continue;
                }
                if next > 0 {
                    entry.record.auto_countdown = Some(next);
                    updates.event(RuntimeEvent::Ask(AskEvent::Updated(entry.record.clone())));
                    continue;
                }
                if !policy.enabled || !entry.auto_eligible {
                    entry.record.auto_countdown = None;
                    updates.event(RuntimeEvent::Ask(AskEvent::Updated(entry.record.clone())));
                    continue;
                }
                entry.record.auto_countdown = None;
                entry.replying = true;
                due.push(DueAsk {
                    key: key.clone(),
                    record: entry.record.clone(),
                });
            }
            publish_state_updates(&mut state, updates);
        }
        let mut result = AutoAllowTick::default();
        for due in due {
            let still_enabled = { lock_state(&self.shared).auto_allow_policy.enabled };
            if !still_enabled {
                self.park_ask(&due.key).await;
                continue;
            }
            let handle = {
                let state = lock_state(&self.shared);
                let instance_key = instance_key_for(
                    &self.shared.registry,
                    &due.record.harness,
                    due.record.directory.as_deref(),
                );
                state
                    .instances
                    .get(&instance_key)
                    .map(|entry| Arc::clone(&entry.handle))
            };
            let error = match handle {
                Some(handle) => self
                    .call_reply_permission(
                        &handle,
                        &due.record.session,
                        &due.record.id,
                        PermissionDecision::Always,
                    )
                    .await
                    .err(),
                None => Some(ServiceError::from(HarnessError::Unavailable(format!(
                    "harness {} is not running",
                    due.record.harness
                )))),
            };
            if let Some(error) = error {
                match self
                    .record_ask_failure(&due.key, &due.record, true, error.to_string())
                    .await
                {
                    AskReplyFailureOutcome::Deferred(resolution) => {
                        result.resolved.push(resolution)
                    }
                    AskReplyFailureOutcome::Parked(failure) => result.failed.push(failure),
                }
                continue;
            }
            let resolution = make_ask_resolution(
                &due.record,
                AskOutcome::Permission(PermissionDecision::Always),
                AskResolvedBy::AutoAllow,
                true,
            );
            self.finish_ask_success(&due.key, &resolution).await;
            result.resolved.push(resolution);
        }
        Ok(result)
    }

    /// Pull the adapter's session list into the index, starting the harness on
    /// demand. Newly discovered sessions are `unmanaged`; a recorded ownership
    /// is preserved. A list row's missing parent/origin or empty title leaves
    /// the fact already known from events or an earlier refresh in place.
    /// Changes are published as session events; a refresh does not infer
    /// deletions (a session leaves when its harness reports the deletion).
    pub async fn refresh_sessions(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<Vec<SessionRecord>, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let handle = self.ensure_started_key(key.clone()).await?;
        let summaries = tokio::task::spawn_blocking(move || lock_harness(&handle).sessions())
            .await
            .map_err(|error| task_failure("sessions", &error))?
            .map_err(ServiceError::from)?;
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        let mut session_ids = Vec::new();
        let mut events = Vec::new();
        for summary in summaries {
            if state
                .retired_sessions
                .contains(&(key.0.clone(), summary.id.clone()))
            {
                continue;
            }
            session_ids.push(summary.id.clone());
            if let Some(event) = state
                .sessions
                .record_summary(&key.0, summary, key.1.clone())
            {
                events.push(RuntimeEvent::Session(event));
            }
        }
        if !events.is_empty() {
            publish_events(&mut state, &events);
        }
        Ok(session_ids
            .iter()
            .filter_map(|session| state.sessions.get(&key.0, session).cloned())
            .collect())
    }

    /// Gracefully stop every managed and attached instance, clear the session
    /// index and close the event stream. Lifecycle operations are serialized,
    /// so this waits for an in-flight start and stops the instance it
    /// installed. A failed adapter stop preserves that instance and its host
    /// registration, returns the prefixed error and leaves the service closing
    /// so a later `shutdown` retries it; no `HarnessStopped` or `ServiceStopped`
    /// is announced for a failed stop, and subscribers stay attached for the
    /// retry. Once every stop succeeds, `ServiceStopped` is published and the
    /// receivers are closed. The call is idempotent after it has completed.
    pub async fn shutdown(&self) -> Result<(), ServiceError> {
        let _lifecycle = self.shared.lifecycle.lock().await;
        let (entries, pending, run_tasks) = {
            let mut state = lock_state(&self.shared);
            if state.phase == ServicePhase::Closed {
                return Ok(());
            }
            state.phase = ServicePhase::Closing;
            let mut updates = StateUpdates::default();
            let outcome = RunOutcome::Interrupted {
                error: Some("unavailable: runtime service is shut down".into()),
            };
            let tasks = settle_active_runs(&mut state, &outcome, |_| true, &mut updates);
            withdraw_all_asks(&mut state, &mut updates);
            let entries: Vec<(InstanceKey, RunningInstance)> =
                std::mem::take(&mut state.instances).into_iter().collect();
            let pending: Vec<InstanceKey> = state.pending.iter().cloned().collect();
            publish_state_updates(&mut state, updates);
            (entries, pending, tasks)
        };
        abort_run_tasks(run_tasks).await;
        let mut first_error: Option<ServiceError> = None;
        for (key, mut entry) in entries {
            abort_pump(entry.pump.take()).await;
            let shared = Arc::clone(&self.shared);
            let stop_key = key.clone();
            let stop_handle = Arc::clone(&entry.handle);
            let result = tokio::task::spawn_blocking(move || -> Result<(), HarnessError> {
                let result = lock_harness(&stop_handle).stop();
                if result.is_ok() {
                    lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
                }
                result
            })
            .await;
            let stopped = match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(ServiceError::from(error)),
                Err(error) => Err(task_failure("stop", &error)),
            };
            match stopped {
                Ok(()) => {
                    self.shared.emit_lifecycle(LifecycleEvent::HarnessStopped {
                        harness: key.0.clone(),
                        directory: key.1.clone(),
                    });
                }
                Err(error) => {
                    entry.pump = None;
                    let mut state = lock_state(&self.shared);
                    state.instances.insert(key, entry);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        for key in pending {
            let already_tracked = {
                let state = lock_state(&self.shared);
                state.instances.contains_key(&key)
            };
            if already_tracked {
                continue;
            }
            let shared = Arc::clone(&self.shared);
            let stop_key = key.clone();
            let result = tokio::task::spawn_blocking(move || -> Result<(), HarnessError> {
                let handle = {
                    let host = lock_host(&shared);
                    host.handle_at(&stop_key.0, stop_key.1.as_deref())
                };
                let Some(handle) = handle else {
                    return Ok(());
                };
                let result = lock_harness(&handle).stop();
                if result.is_ok() {
                    lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
                }
                result
            })
            .await;
            let stopped = match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(ServiceError::from(error)),
                Err(error) => Err(task_failure("stop", &error)),
            };
            match stopped {
                Ok(()) => {
                    let mut state = lock_state(&self.shared);
                    state.pending.remove(&key);
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        {
            let mut state = lock_state(&self.shared);
            state.sessions = SessionIndex::new();
            state.pending.clear();
            publish_events(
                &mut state,
                std::slice::from_ref(&RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped)),
            );
            state.subscribers.clear();
            state.phase = ServicePhase::Closed;
        }
        Ok(())
    }

    fn resolve_key(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        check_disabled: bool,
    ) -> Result<InstanceKey, ServiceError> {
        let descriptor =
            self.shared.registry.get(harness).ok_or_else(|| {
                ServiceError::from(HarnessError::UnknownHarness(harness.to_string()))
            })?;
        if check_disabled && self.harness_disabled(harness) {
            return Err(ServiceError::from(HarnessError::Disabled(harness.clone())));
        }
        let directory = match descriptor.scope {
            InstanceScope::App => None,
            InstanceScope::Workspace => {
                Some(directory.map(Path::to_path_buf).ok_or_else(|| {
                    ServiceError::from(HarnessError::Unavailable(format!(
                        "harness {harness} needs a workspace directory"
                    )))
                })?)
            }
        };
        Ok((harness.clone(), directory))
    }

    fn availability(&self, harness: &HarnessId, registered: bool) -> HarnessAvailability {
        let Some(descriptor) = self.shared.registry.get(harness) else {
            return HarnessAvailability::Unavailable(format!("unknown harness {harness}"));
        };
        if self.harness_disabled(harness) {
            return HarnessAvailability::Disabled;
        }
        if descriptor.factory.is_some() || registered {
            HarnessAvailability::Available
        } else {
            HarnessAvailability::Unavailable(format!("harness {harness} has no adapter"))
        }
    }

    /// Effective availability policy: the explicit config disabled set is
    /// unioned with the live normalized settings harness rows. A descriptor
    /// absent from the settings map (a test/custom harness) stays enabled.
    fn harness_disabled(&self, harness: &HarnessId) -> bool {
        if self.shared.config.is_disabled(harness) {
            return true;
        }
        let state = lock_state(&self.shared);
        state
            .settings
            .harnesses
            .get(harness.as_str())
            .is_some_and(|entry| !entry.enabled)
    }

    async fn metadata_for_key(&self, key: &InstanceKey) -> Result<HarnessMetadata, ServiceError> {
        let descriptor =
            self.shared.registry.get(&key.0).ok_or_else(|| {
                ServiceError::from(HarnessError::UnknownHarness(key.0.to_string()))
            })?;
        let handle = {
            let state = lock_state(&self.shared);
            state
                .instances
                .get(key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        let registered = if handle.is_some() {
            true
        } else {
            let host = lock_host(&self.shared);
            host.handle_at(&key.0, key.1.as_deref()).is_some()
        };
        let health = match handle {
            Some(handle) => {
                let handle_for_health = Arc::clone(&handle);
                tokio::task::spawn_blocking(move || lock_harness(&handle_for_health).health())
                    .await
                    .map_err(|error| task_failure("health", &error))?
            }
            None => HarnessHealth::unavailable("not running"),
        };
        Ok(HarnessMetadata {
            id: descriptor.id.clone(),
            label: descriptor.label,
            connection: descriptor.connection,
            scope: descriptor.scope,
            availability: self.availability(&descriptor.id, registered),
            health,
            capabilities: descriptor.capabilities,
            directory: key.1.clone(),
        })
    }

    async fn events_for(
        &self,
        handle: &HarnessHandle,
    ) -> Result<Receiver<HarnessEvent>, ServiceError> {
        let handle = Arc::clone(handle);
        tokio::task::spawn_blocking(move || lock_harness(&handle).events())
            .await
            .map_err(|error| task_failure("events", &error))
    }

    async fn start_key(&self, key: InstanceKey) -> Result<HarnessMetadata, ServiceError> {
        let _lifecycle = self.shared.lifecycle.lock().await;
        if self.harness_disabled(&key.0) {
            return Err(ServiceError::from(HarnessError::Disabled(key.0.clone())));
        }
        let already_running = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            state.instances.contains_key(&key)
        };
        if already_running {
            return self.metadata_for_key(&key).await;
        }
        if self.shared.registry.get(&key.0).is_none() {
            return Err(ServiceError::from(HarnessError::UnknownHarness(
                key.0.to_string(),
            )));
        }
        // Every launch reads the live normalized settings executable. A custom
        // descriptor absent from the settings map still stays enabled and gets
        // the settings fallback executable.
        let executable = {
            lock_state(&self.shared)
                .settings
                .harness_executable(key.0.as_str())
        };
        self.shared.emit_lifecycle(LifecycleEvent::HarnessStarting {
            harness: key.0.clone(),
            directory: key.1.clone(),
        });
        let shared = Arc::clone(&self.shared);
        let start_key = key.clone();
        let started = tokio::task::spawn_blocking(
            move || -> Result<(HarnessHandle, Receiver<HarnessEvent>), ServiceError> {
                let handle = {
                    let mut host = lock_host(&shared);
                    host.ensure_instance(&start_key.0, &executable, start_key.1.as_deref())
                        .map_err(ServiceError::from)?
                };
                let events = {
                    let mut instance = lock_harness(&handle);
                    instance.start().map_err(ServiceError::from)?;
                    instance.events()
                };
                Ok((handle, events))
            },
        )
        .await
        .map_err(|error| task_failure("start", &error))?;
        let (handle, events) = match started {
            Ok(started) => started,
            Err(error) => {
                self.cleanup_failed_start(&key).await;
                self.shared
                    .emit_lifecycle(LifecycleEvent::HarnessStartFailed {
                        harness: key.0.clone(),
                        directory: key.1.clone(),
                        error: error.to_string(),
                    });
                return Err(error);
            }
        };
        let closing = { lock_state(&self.shared).phase != ServicePhase::Open };
        if closing {
            let shared = Arc::clone(&self.shared);
            let stop_key = key;
            let _ = tokio::task::spawn_blocking(move || {
                let removed =
                    lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
                let handle = removed.unwrap_or(handle);
                let _ = lock_harness(&handle).stop();
            })
            .await;
            return Err(ServiceError::Shutdown);
        }
        // Spawn the pump while this state lock is held: its first event can
        // only publish after the started fact and the instance entry land.
        {
            let mut state = lock_state(&self.shared);
            let pump = spawn_pump(&self.shared, key.clone(), events);
            state.instances.insert(
                key.clone(),
                RunningInstance {
                    handle: handle.clone(),
                    pump: Some(pump),
                },
            );
            state.pending.remove(&key);
            publish_events(
                &mut state,
                std::slice::from_ref(&RuntimeEvent::Lifecycle(LifecycleEvent::HarnessStarted {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                })),
            );
        }
        self.metadata_for_key(&key).await
    }

    async fn ensure_started_key(&self, key: InstanceKey) -> Result<HarnessHandle, ServiceError> {
        {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if let Some(entry) = state.instances.get(&key) {
                return Ok(Arc::clone(&entry.handle));
            }
        }
        self.start_key(key.clone()).await?;
        let state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        state
            .instances
            .get(&key)
            .map(|entry| Arc::clone(&entry.handle))
            .ok_or_else(|| {
                ServiceError::from(HarnessError::Unavailable(format!(
                    "harness {} is not running",
                    key.0
                )))
            })
    }

    async fn cleanup_failed_start(&self, key: &InstanceKey) {
        let shared = Arc::clone(&self.shared);
        let cleanup_key = key.clone();
        let cleanup = tokio::task::spawn_blocking(move || {
            let removed =
                lock_host(&shared).remove_instance_at(&cleanup_key.0, cleanup_key.1.as_deref());
            if let Some(handle) = removed {
                let _ = lock_harness(&handle).stop();
            }
        })
        .await;
        if let Err(error) = cleanup {
            tracing::warn!("harness start cleanup failed: {error}");
        }
        let mut state = lock_state(&self.shared);
        state.pending.remove(key);
    }

    fn begin_ask_reply(
        &self,
        id: &str,
        kind: AskKind,
    ) -> Result<(AskKey, AskRecord, Option<HarnessHandle>), ServiceError> {
        let mut state = lock_state(&self.shared);
        let key = find_ask_key_by_id(&state.asks, id, kind)?;
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        let saved = {
            let entry = state.asks.get_mut(&key).expect("ask was looked up");
            if entry.replying {
                return Err(ServiceError::Invalid(format!(
                    "ask {id} is already being answered"
                )));
            }
            entry.replying = true;
            entry.record.auto_countdown = None;
            entry.record.clone()
        };
        let instance_key = instance_key_for(
            &self.shared.registry,
            &saved.harness,
            saved.directory.as_deref(),
        );
        let handle = state
            .instances
            .get(&instance_key)
            .map(|entry| Arc::clone(&entry.handle));
        Ok((key, saved, handle))
    }

    async fn call_reply_permission(
        &self,
        handle: &HarnessHandle,
        session: &SessionId,
        request: &str,
        decision: PermissionDecision,
    ) -> Result<(), ServiceError> {
        let handle = Arc::clone(handle);
        let session = session.clone();
        let request = request.to_string();
        tokio::task::spawn_blocking(move || {
            lock_harness(&handle).reply_permission(&session, &request, decision)
        })
        .await
        .map_err(|error| task_failure("reply permission", &error))?
        .map_err(ServiceError::from)
    }

    async fn call_reply_form(
        &self,
        handle: &HarnessHandle,
        session: &SessionId,
        request: &str,
        answer: FormAnswer,
    ) -> Result<(), ServiceError> {
        let handle = Arc::clone(handle);
        let session = session.clone();
        let request = request.to_string();
        tokio::task::spawn_blocking(move || {
            lock_harness(&handle).reply_form(&session, &request, answer)
        })
        .await
        .map_err(|error| task_failure("reply form", &error))?
        .map_err(ServiceError::from)
    }

    async fn finish_ask_success(&self, key: &AskKey, resolution: &AskResolution) {
        let key = key.clone();
        let resolution = resolution.clone();
        let actions = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            if state.asks.remove(&key).is_some() {
                updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution.clone())));
            }
            let actions = reconcile_run_asks(state, &mut updates);
            (updates, actions)
        });
        self.handle_run_actions(actions).await;
    }

    async fn record_ask_failure(
        &self,
        key: &AskKey,
        saved: &AskRecord,
        auto_attempt: bool,
        error: String,
    ) -> AskReplyFailureOutcome {
        let key = key.clone();
        let saved = saved.clone();
        let mut outcome_out = None;
        let actions = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let deferred = state
                .asks
                .get(&key)
                .and_then(|entry| entry.deferred_resolution.clone());
            if let Some(outcome) = deferred {
                let entry = state.asks.remove(&key).expect("ask was looked up");
                let resolution =
                    make_ask_resolution(&entry.record, outcome, AskResolvedBy::Harness, false);
                updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution.clone())));
                outcome_out = Some(AskReplyFailureOutcome::Deferred(resolution));
            } else {
                let existed = if let Some(entry) = state.asks.get_mut(&key) {
                    entry.replying = false;
                    entry.record.auto_countdown = None;
                    true
                } else {
                    false
                };
                let mut ask_record = state
                    .asks
                    .get(&key)
                    .map(|entry| entry.record.clone())
                    .unwrap_or(saved);
                ask_record.auto_countdown = None;
                let failure = AskFailure {
                    ask: ask_record,
                    auto_attempt,
                    error,
                };
                if existed {
                    updates.event(RuntimeEvent::Ask(AskEvent::ReplyFailed(failure.clone())));
                }
                outcome_out = Some(AskReplyFailureOutcome::Parked(failure));
            }
            let actions = reconcile_run_asks(state, &mut updates);
            (updates, actions)
        });
        self.handle_run_actions(actions).await;
        outcome_out.expect("failure outcome was recorded")
    }

    async fn park_ask(&self, key: &AskKey) {
        let key = key.clone();
        let actions = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            if let Some(entry) = state.asks.get_mut(&key) {
                entry.replying = false;
                entry.record.auto_countdown = None;
                updates.event(RuntimeEvent::Ask(AskEvent::Updated(entry.record.clone())));
            }
            let actions = reconcile_run_asks(state, &mut updates);
            (updates, actions)
        });
        self.handle_run_actions(actions).await;
    }

    fn update_state<R>(&self, update: impl FnOnce(&mut ServiceState) -> (StateUpdates, R)) -> R {
        let mut state = lock_state(&self.shared);
        let (updates, result) = update(&mut state);
        publish_state_updates(&mut state, updates);
        result
    }

    async fn handle_run_actions(&self, actions: Vec<RunAction>) {
        for action in actions {
            match action {
                RunAction::Settlement(settlement) => {
                    self.finish_retiring_settlement(settlement).await;
                }
                RunAction::Interrupt {
                    run,
                    handle,
                    session,
                } => {
                    if let Err(error) = self.interrupt_session(&handle, &session).await {
                        self.record_interrupt_error(&run, ServiceError::from(error).to_string());
                    }
                }
            }
        }
    }

    async fn finish_retiring_settlement(&self, settlement: RunSettlement) {
        let RunSettlement { run, outcome } = settlement;
        let retire = {
            let state = lock_state(&self.shared);
            let Some(entry) = state.runs.get(&run) else {
                return;
            };
            if entry.record.is_terminal() {
                return;
            }
            entry.record.session.clone().map(|session| {
                (
                    entry.record.harness.clone(),
                    entry.record.directory.clone(),
                    session,
                )
            })
        };
        let retirement_error = if let Some((harness, directory, session)) = retire {
            self.retire_session(&harness, directory.as_deref(), &session)
                .await
        } else {
            None
        };
        self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(&run) else {
                return (updates, ());
            };
            if entry.record.is_terminal() {
                return (updates, ());
            }
            let record = settle_entry_with_retirement_error(entry, outcome, retirement_error);
            updates.settled(record);
            (updates, ())
        });
    }

    async fn settle_run(
        &self,
        run: &RunId,
        outcome: RunOutcome,
        retire_created: bool,
    ) -> Result<RunRecord, ServiceError> {
        let mut retire = None;
        let mut wait = false;
        let initial = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(run) else {
                return (updates, Err(ServiceError::UnknownRun(run.clone())));
            };
            if entry.record.is_terminal() {
                return (updates, Ok(Some(entry.record.clone())));
            }
            if entry.settling {
                wait = true;
                return (updates, Ok(None));
            }
            entry.settling = true;
            let should_retire = entry.session_created_by_run
                && entry.record.session.is_some()
                && (entry.record.background || retire_created);
            if should_retire {
                let session = entry.record.session.clone().expect("session was checked");
                retire = Some((
                    entry.record.harness.clone(),
                    entry.record.directory.clone(),
                    session,
                ));
                return (updates, Ok(None));
            }
            let record = settle_entry_now(entry, outcome.clone());
            updates.settled(record.clone());
            (updates, Ok(Some(record)))
        });
        if let Some(record) = initial? {
            return Ok(record);
        }
        if wait {
            return self.wait_run(run).await;
        }
        let retirement_error = if let Some((harness, directory, session)) = retire {
            self.retire_session(&harness, directory.as_deref(), &session)
                .await
        } else {
            None
        };
        self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(run) else {
                return (updates, Err(ServiceError::UnknownRun(run.clone())));
            };
            if entry.record.is_terminal() {
                return (updates, Ok(entry.record.clone()));
            }
            let record = settle_entry_with_retirement_error(entry, outcome, retirement_error);
            updates.settled(record.clone());
            (updates, Ok(record))
        })
    }

    async fn retire_session(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
    ) -> Option<String> {
        {
            let mut state = lock_state(&self.shared);
            let mut updates = StateUpdates::default();
            if let Some(event) = tombstone_session(&mut state, harness, session) {
                updates.event(RuntimeEvent::Session(event));
            }
            let ask_keys: Vec<AskKey> = state
                .asks
                .iter()
                .filter(|(_, entry)| {
                    &entry.record.harness == harness && &entry.record.session == session
                })
                .map(|(ask_key, _)| ask_key.clone())
                .collect();
            for ask_key in ask_keys {
                if let Some(entry) = state.asks.remove(&ask_key) {
                    let resolution = make_ask_resolution(
                        &entry.record,
                        AskOutcome::Withdrawn,
                        AskResolvedBy::Runtime,
                        false,
                    );
                    updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution)));
                }
            }
            publish_state_updates(&mut state, updates);
        }
        let key = instance_key_for(&self.shared.registry, harness, directory);
        let handle = {
            let state = lock_state(&self.shared);
            state
                .instances
                .get(&key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        let handle = handle?;
        let session_for_delete = session.clone();
        let result = tokio::task::spawn_blocking(move || {
            lock_harness(&handle).delete_session(&session_for_delete)
        })
        .await;
        match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => {
                let message = ServiceError::from(error).to_string();
                tracing::warn!("background session retirement failed: {message}");
                Some(message)
            }
            Err(error) => {
                let message = task_failure("delete session", &error).to_string();
                tracing::warn!("background session retirement task failed: {message}");
                Some(message)
            }
        }
    }

    async fn interrupt_session(
        &self,
        handle: &HarnessHandle,
        session: &SessionId,
    ) -> Result<(), HarnessError> {
        let handle = Arc::clone(handle);
        let session = session.clone();
        tokio::task::spawn_blocking(move || lock_harness(&handle).interrupt(&session))
            .await
            .map_err(|error| {
                HarnessError::Unavailable(format!("harness interrupt task failed: {error}"))
            })?
    }

    fn run_cancel_requested(&self, run: &RunId) -> bool {
        let state = lock_state(&self.shared);
        state
            .runs
            .get(run)
            .is_some_and(|entry| entry.cancel_requested)
    }

    fn record_interrupt_error(&self, run: &RunId, error: String) {
        let mut state = lock_state(&self.shared);
        if let Some(entry) = state.runs.get_mut(run)
            && !entry.record.is_terminal()
        {
            entry.interrupt_error = Some(error);
        }
    }

    async fn reconcile_asks_now(&self) {
        let actions = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let actions = reconcile_run_asks(state, &mut updates);
            (updates, actions)
        });
        self.handle_run_actions(actions).await;
    }

    async fn drive_run(&self, run_id: RunId, plan: RunPlan) {
        let early_cancel = self.update_state(|state| {
            let mut updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(&run_id) else {
                return (updates, true);
            };
            if entry.cancel_requested {
                let record = settle_entry_now(entry, RunOutcome::Cancelled { error: None });
                updates.settled(record);
                return (updates, true);
            }
            if entry.record.state == RunState::Queued {
                entry.record.state = RunState::Running;
                entry.record.updated_ms = now_ms();
                let record = entry.record.clone();
                updates.event(RuntimeEvent::Run(RunEvent::Updated(record.clone())));
                updates.watches.push((run_id.clone(), record));
            }
            (updates, false)
        });
        if early_cancel {
            return;
        }

        let session = match plan.session.clone() {
            Some(session) => session,
            None => {
                let mut spec = plan.new_session.clone();
                if spec.directory.is_none() {
                    spec.directory = plan.directory.clone();
                }
                if spec.choice == ModelChoice::default() {
                    spec.choice = plan.prompt.choice.clone();
                }
                let created = match self
                    .create_session_with_ownership(
                        &plan.harness,
                        plan.directory.as_deref(),
                        spec,
                        SessionOwnership::Runtime,
                    )
                    .await
                {
                    Ok(created) => created,
                    Err(error) => {
                        let cancelled = self.run_cancel_requested(&run_id);
                        let outcome = if cancelled {
                            RunOutcome::Cancelled { error: None }
                        } else {
                            RunOutcome::Failed(error.to_string())
                        };
                        let _ = self.settle_run(&run_id, outcome, false).await;
                        return;
                    }
                };
                if created.ownership != SessionOwnership::Runtime {
                    let error = ServiceError::Invalid(format!(
                        "session {} is external and cannot be prompted by the runtime",
                        created.id
                    ));
                    let cancelled = self.run_cancel_requested(&run_id);
                    let outcome = if cancelled {
                        RunOutcome::Cancelled { error: None }
                    } else {
                        RunOutcome::Failed(error.to_string())
                    };
                    let _ = self.settle_run(&run_id, outcome, false).await;
                    return;
                }
                let session = created.id.clone();
                let bound = self.update_state(|state| {
                    let mut updates = StateUpdates::default();
                    let Some(entry) = state.runs.get_mut(&run_id) else {
                        return (updates, false);
                    };
                    if entry.record.is_terminal() || entry.settling {
                        return (updates, false);
                    }
                    entry.record.session = Some(session.clone());
                    entry.record.session_ownership = Some(created.ownership);
                    entry.session_created_by_run = true;
                    entry.record.updated_ms = now_ms();
                    let record = entry.record.clone();
                    updates.event(RuntimeEvent::Run(RunEvent::Updated(record.clone())));
                    updates.watches.push((run_id.clone(), record));
                    (updates, true)
                });
                if !bound {
                    {
                        let mut state = lock_state(&self.shared);
                        if let Some(event) =
                            tombstone_session(&mut state, &plan.harness, &created.id)
                        {
                            publish_events(
                                &mut state,
                                std::slice::from_ref(&RuntimeEvent::Session(event)),
                            );
                        }
                    }
                    let _ = self
                        .settle_run(
                            &run_id,
                            RunOutcome::Interrupted {
                                error: Some(format!(
                                    "unavailable: harness {} stopped",
                                    plan.harness
                                )),
                            },
                            false,
                        )
                        .await;
                    return;
                }
                let cancelled = self.run_cancel_requested(&run_id);
                if cancelled {
                    let _ = self
                        .settle_run(&run_id, RunOutcome::Cancelled { error: None }, true)
                        .await;
                    return;
                }
                session
            }
        };

        let handle = match self.ensure_started_key(plan.key.clone()).await {
            Ok(handle) => handle,
            Err(error) => {
                let cancelled = self.run_cancel_requested(&run_id);
                let outcome = if cancelled {
                    RunOutcome::Cancelled { error: None }
                } else {
                    RunOutcome::Failed(error.to_string())
                };
                let _ = self.settle_run(&run_id, outcome, false).await;
                return;
            }
        };
        let supports_background = self
            .shared
            .registry
            .get(&plan.harness)
            .is_some_and(|descriptor| descriptor.capabilities.background_sessions);
        let mut adapter_prompt = plan.prompt.clone();
        // The runtime owns the hidden-run lifecycle; an adapter receives the
        // prompt background flag only when its capability advertises support
        // (some adapters reject a plain background prompt outright).
        adapter_prompt.background = plan.background && supports_background;

        let commit = self.update_state(|state| {
            let updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(&run_id) else {
                return (updates, SendCommit::Skip);
            };
            if entry.record.is_terminal() || entry.settling {
                return (updates, SendCommit::Skip);
            }
            if state.phase != ServicePhase::Open || !state.instances.contains_key(&plan.key) {
                return (updates, SendCommit::Stop);
            }
            if entry.cancel_requested {
                return (updates, SendCommit::Cancel);
            }
            entry.prompt_sending = true;
            (updates, SendCommit::Send(Arc::clone(&entry.send_abort)))
        });
        let send_abort = match commit {
            SendCommit::Skip => return,
            SendCommit::Cancel => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Cancelled { error: None }, true)
                    .await;
                return;
            }
            SendCommit::Stop => {
                let _ = self
                    .settle_run(
                        &run_id,
                        RunOutcome::Interrupted {
                            error: Some(format!(
                                "unavailable: harness {} is not running",
                                plan.harness
                            )),
                        },
                        true,
                    )
                    .await;
                return;
            }
            SendCommit::Send(send_abort) => send_abort,
        };

        let send_session = session.clone();
        let send_handle = Arc::clone(&handle);
        let send_result = tokio::task::spawn_blocking(move || {
            let mut harness = lock_harness(&send_handle);
            if send_abort.load(Ordering::SeqCst) {
                return SendOutcome::Skipped;
            }
            SendOutcome::Sent(harness.send_prompt(&send_session, adapter_prompt))
        })
        .await;
        let send_outcome = match send_result {
            Ok(outcome) => outcome,
            Err(error) => SendOutcome::Sent(Err(HarnessError::Unavailable(format!(
                "harness send prompt task failed: {error}"
            )))),
        };
        let after_send = self.update_state(|state| {
            let updates = StateUpdates::default();
            let Some(entry) = state.runs.get_mut(&run_id) else {
                return (updates, SendFollowUp::Skip);
            };
            entry.prompt_sending = false;
            if entry.record.is_terminal() || entry.settling {
                return (updates, SendFollowUp::Skip);
            }
            match send_outcome {
                SendOutcome::Skipped => {
                    if entry.cancel_requested {
                        (updates, SendFollowUp::SkippedCancelled)
                    } else {
                        (updates, SendFollowUp::SkippedStopped)
                    }
                }
                SendOutcome::Sent(Ok(())) => {
                    entry.prompt_sent = true;
                    entry.record.updated_ms = now_ms();
                    let cancel_after = entry.cancel_requested;
                    (
                        updates,
                        SendFollowUp::Sent {
                            result: Ok(()),
                            cancel_after,
                        },
                    )
                }
                SendOutcome::Sent(Err(error)) => {
                    let cancel_after = entry.cancel_requested;
                    (
                        updates,
                        SendFollowUp::Sent {
                            result: Err(ServiceError::from(error)),
                            cancel_after,
                        },
                    )
                }
            }
        });
        match after_send {
            SendFollowUp::Skip => {}
            SendFollowUp::SkippedCancelled => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Cancelled { error: None }, true)
                    .await;
            }
            SendFollowUp::SkippedStopped => {
                let _ = self
                    .settle_run(
                        &run_id,
                        RunOutcome::Interrupted {
                            error: Some(format!(
                                "unavailable: harness {} stopped before the prompt was sent",
                                plan.harness
                            )),
                        },
                        false,
                    )
                    .await;
            }
            SendFollowUp::Sent {
                result: Ok(()),
                cancel_after,
            } => {
                if cancel_after {
                    let interrupt_error = self
                        .interrupt_session(&handle, &session)
                        .await
                        .err()
                        .map(|error| ServiceError::from(error).to_string());
                    if let Some(error) = interrupt_error {
                        self.record_interrupt_error(&run_id, error);
                    }
                }
            }
            SendFollowUp::Sent {
                result: Err(error),
                cancel_after,
            } => {
                let outcome = if cancel_after {
                    RunOutcome::Cancelled { error: None }
                } else {
                    RunOutcome::Failed(error.to_string())
                };
                let _ = self.settle_run(&run_id, outcome, cancel_after).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessRegistry;
    use async_channel::TryRecvError;
    use std::sync::atomic::AtomicU64;

    fn scratch_service(registry: HarnessRegistry) -> RuntimeService {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "warp-agent-runtime-service-unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        RuntimeService::with_paths(registry, RuntimePaths::under(root))
    }

    #[tokio::test]
    async fn stale_events_are_dropped_when_untracked_or_closing() {
        let service = scratch_service(HarnessRegistry::new());
        let events = service.subscribe();
        let key = (HarnessId::new("fake"), None);
        service.shared.publish_harness_event(
            &key,
            HarnessEvent::SessionCreated {
                session: SessionId::new("ghost"),
                title: Some("Ghost".into()),
                parent: None,
                agent: None,
            },
        );
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        assert!(
            service
                .list_sessions()
                .await
                .expect("session list")
                .is_empty()
        );
        {
            let mut state = lock_state(&service.shared);
            state.phase = ServicePhase::Closing;
        }
        service.shared.publish_harness_event(
            &key,
            HarnessEvent::SessionCreated {
                session: SessionId::new("ghost-2"),
                title: Some("Ghost 2".into()),
                parent: None,
                agent: None,
            },
        );
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        assert!(
            service
                .list_sessions()
                .await
                .expect("session list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn publish_prunes_a_dropped_subscriber() {
        let service = scratch_service(HarnessRegistry::new());
        let live = service.subscribe();
        let dropped = service.subscribe();
        drop(dropped);
        service
            .shared
            .emit_lifecycle(LifecycleEvent::ServiceStopped);
        assert!(matches!(
            live.try_recv(),
            Ok(RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped))
        ));
        assert_eq!(lock_state(&service.shared).subscribers.len(), 1);
    }

    #[tokio::test]
    async fn settings_and_cache_mutations_wait_for_lifecycle_before_closing() {
        let service = scratch_service(HarnessRegistry::new());
        let lifecycle = service.shared.lifecycle.lock().await;
        {
            let mut state = lock_state(&service.shared);
            state.phase = ServicePhase::Closing;
        }
        let settings = {
            let service = service.clone();
            tokio::spawn(async move { service.set_settings(AppSettings::default()).await })
        };
        let cache = {
            let service = service.clone();
            tokio::spawn(async move { service.save_model_cache(&[]).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !settings.is_finished() && !cache.is_finished(),
            "mutations wait behind the lifecycle lock that shutdown holds"
        );
        drop(lifecycle);
        assert!(matches!(
            settings.await.expect("settings task joins"),
            Err(ServiceError::Shutdown)
        ));
        assert!(matches!(
            cache.await.expect("cache task joins"),
            Err(ServiceError::Shutdown)
        ));
    }
}
