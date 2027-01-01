//! The headless runtime service: one owner for a harness registry, the live
//! harness host, the session index and the typed event stream.
//!
//! The service is an asynchronous handle over shared state. Harness lifecycle
//! and adapter calls run through [`tokio::task::spawn_blocking`], including
//! health reads and event-stream acquisition, so blocking process/network work
//! and adapter locks never sit on an async worker or a caller's thread.
//! Lifecycle transitions (start, stop, shutdown) are serialized so shutdown
//! waits for an in-flight start and then stops every instance it installed.
//! Starts hold the shared side of the lifecycle lock (several cold starts for
//! different keys may overlap) while stops, shutdown and settings/cache
//! mutations hold its exclusive side; concurrent callers for one key join the
//! single in-flight start instead of queueing behind it.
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
//! `stop_harness` interrupts active runs, while a harness `Exited`/
//! `Disconnected` or a server-level error fails them. A clean `shutdown`
//! instead stops the adapters while preserving active runtime-owned runs
//! nonterminal for the next start's recovery; in-process waiters wake with
//! that nonterminal record (or a typed shutdown result from `run_prompt`). A
//! run's send gate and every recovery path re-check the service phase, so a
//! run between start and send, or recovery concurrent with Closing, cannot
//! send or settle terminal after the service began closing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender, unbounded};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::journal::{JournalBatch, JournalWriter};
use super::permissions::{
    AskEvent, AskFailure, AskKind, AskOutcome, AskRecord, AskRequest, AskResolution, AskResolvedBy,
    AutoAllowClock, AutoAllowPolicy, AutoAllowTick, SystemAutoAllowClock, form_answer_summary,
    owner_session_id,
};
use super::runs::{
    RunEvent, RunId, RunOutcome, RunOwnership, RunRecord, RunState, next_run_id, now_ms,
    settled_record,
};
use super::sessions::{SessionEvent, SessionIndex, SessionOwnership, SessionRecord};
use super::settings::{
    RuntimeDefaults, RuntimePaths, load_model_cache_file, load_settings_file, normalize_settings,
    save_model_cache_file, save_settings_file,
};
use super::state::{
    DurableSessionRecord, JournalFaults, LoadedJournal, RuntimeDiagnostic, RuntimeStateFile,
    WorkspaceRecord, load_journal, merge_workspace, prompt_fingerprint, run_file_path,
    runs_to_prune, save_run_file, save_runtime_state, strip_consumed_prompt,
    validate_idempotency_key,
};
use super::turns::{RunPromptRequest, TurnTracker};
use crate::harness::call::Call;
use crate::harness::{
    ConnectionKind, FormAnswer, Harness, HarnessCapabilities, HarnessConfig, HarnessError,
    HarnessEvent, HarnessHandle, HarnessHealth, HarnessHost, HarnessId, HarnessRegistry,
    InstanceScope, ManagedChildIdentity, ManagedChildRecord, McpStatus, MessageRole, Model,
    ModelChoice, NewSession, PermissionDecision, Prompt, SessionId, SessionState, TurnObservation,
    TurnObservationRequest,
};
use crate::recovery::{
    AdoptFailure, AdoptedChild, AdoptionReport, RecoveryDecision, RecoveryOutcome, RecoveryReport,
    decide_missing_session, decide_recovery, managed_child_is_current,
    recovery_observation_request, verify_record,
};
use crate::settings::{AppSettings, ModelInfo};

type InstanceKey = (HarnessId, Option<PathBuf>);

/// How often the runtime evaluates workspace servers for idle stop. The
/// configured idle window is in minutes, so one periodic pass keeps the
/// bookkeeping small and deterministic; the first pass waits one full period
/// so a freshly started host always gives its instances the configured window.
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// How often an active run's adapter is asked whether its turn has ended.
const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// Maximum time a cancelled run waits for terminal evidence after its
/// interrupt was issued before settling `cancelled` on its own.
const DEFAULT_CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a cancelled run waits for terminal evidence once the adapter has
/// accepted its interrupt. A live `Idle` still settles immediately; an
/// accepted abort whose confirmation never arrives no longer leaves Stop/Steer
/// waiting the whole fallback bound.
const CANCEL_CONFIRM_GRACE: Duration = Duration::from_secs(2);
/// Maximum time startup recovery waits on one read-only `observe_turn` call
/// before reporting the turn unavailable (and conservatively failing the run)
/// rather than hanging recovery behind a stuck adapter lock.
const OBSERVE_RECOVERED_TIMEOUT: Duration = Duration::from_secs(8);
/// Maximum time one adapter `delete_session` call during background session
/// retirement may take before the service stops waiting on it.
const RETIRE_DELETE_TIMEOUT: Duration = Duration::from_secs(15);

/// Last observed use of one running instance, plus whether the idle sweep has
/// committed to stopping it. Transient by design: a new host process starts
/// counting each instance's idle time from its start/adoption again.
#[derive(Clone, Copy, Debug)]
struct InstanceIdle {
    last_activity: Instant,
    stopping: bool,
}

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
    /// Deterministic journal write-failure seam for crash-boundary probes.
    pub journal_faults: JournalFaults,
    /// Cadence of the active-run transcript probe for adapters that support
    /// `probe_active_turn`.
    pub probe_interval: Duration,
    /// Maximum silence on an active run before the runtime interrupts and
    /// settles it explicitly instead of leaving it running forever.
    /// Maximum time a cancelled run waits for a terminal event/probe before
    /// settling cancelled after its interrupt was issued.
    pub cancel_settle_timeout: Duration,
}

impl Default for RuntimeServiceConfig {
    fn default() -> Self {
        Self {
            disabled_harnesses: BTreeSet::new(),
            paths: RuntimePaths::app_defaults(),
            journal_faults: JournalFaults::new(),
            probe_interval: DEFAULT_PROBE_INTERVAL,
            cancel_settle_timeout: DEFAULT_CANCEL_SETTLE_TIMEOUT,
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
#[allow(clippy::large_enum_variant)]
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
    prompt_sending: bool,
    /// Set by the blocking send the moment the adapter took the prompt, before
    /// the `sent` fact is journalled. A fast failure lands in between, and it
    /// is this run's own. One flag per run, shared with every staged copy.
    prompt_taken: Arc<AtomicBool>,
    /// A follow-up waits for the next Busy/Retry before reading its turn, so
    /// late events from the previous turn cannot win the new run. A
    /// session-scoped Error still fails it (async prompts can fail without a
    /// turn start), and Idle is terminal while cancellation is pending.
    awaiting_turn_start: bool,
    interrupt_error: Option<String>,
    /// Idle arrived while asks held the run; resolving the last ask completes it.
    idle_seen: bool,
    /// The one adapter interrupt for this cancelled turn has been issued.
    interrupt_issued: bool,
    /// The prompt was sent while cancel was already latched: `after_send`
    /// issued the interrupt, so the matching start Busy must not interrupt
    /// the same turn a second time.
    suppress_next_busy_interrupt: bool,
    settling: bool,
    /// Recovery left this run waiting on an ask it could not read back. The
    /// empty ask list is then no proof the ask was answered; only the turn
    /// moving again is.
    held_waiting: bool,
}

impl RunEntry {
    /// Background runs retire only sessions they created; a follow-up in an
    /// existing session never deletes it.
    fn needs_background_retirement(&self) -> bool {
        self.record.session_created_by_run
            && self.record.background
            && self.record.session.is_some()
    }

    fn prompt_active(&self) -> bool {
        self.record.sent || self.prompt_sending
    }
}

fn note_run_progress(entry: &mut RunEntry, marker: &str, accepted: bool) -> bool {
    let mut changed = false;
    if accepted && !entry.record.accepted {
        entry.record.accepted = true;
        changed = true;
    }
    if entry.record.last_progress.as_deref() != Some(marker) {
        entry.record.last_progress = Some(marker.to_string());
        changed = true;
    }
    if changed {
        entry.record.updated_ms = now_ms();
    }
    changed
}

fn apply_after_send(
    state: &mut ServiceState,
    run_id: &RunId,
    send_outcome: &SendOutcome,
) -> SendFollowUp {
    let Some(entry) = state.runs.get_mut(run_id) else {
        return SendFollowUp::Skip;
    };
    entry.prompt_sending = false;
    if entry.record.is_terminal() || entry.settling {
        return SendFollowUp::Skip;
    }
    if state.phase != ServicePhase::Open {
        // Clean stop preserves the active run for next-start recovery. A
        // send that actually completed still records the sent fact as
        // progress; a skipped/errored in-flight send leaves the run
        // nonterminal. Never settle or start follow-up work while Closing.
        if let SendOutcome::Sent(Ok(())) = send_outcome {
            entry.record.sent = true;
            entry.record.updated_ms = now_ms();
        }
        return SendFollowUp::Skip;
    }
    match send_outcome {
        SendOutcome::Skipped => {
            if entry.record.cancel_requested {
                SendFollowUp::SkippedCancelled
            } else {
                SendFollowUp::SkippedStopped
            }
        }
        SendOutcome::Sent(Ok(())) => {
            entry.record.sent = true;
            entry.record.updated_ms = now_ms();
            let cancel_after = entry.record.cancel_requested && !entry.interrupt_issued;
            if cancel_after {
                entry.interrupt_issued = true;
                entry.suppress_next_busy_interrupt = true;
            }
            SendFollowUp::Sent {
                result: Ok(()),
                cancel_after,
            }
        }
        SendOutcome::Sent(Err(error)) => SendFollowUp::Sent {
            result: Err(ServiceError::from(error.clone())),
            cancel_after: entry.record.cancel_requested,
        },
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

#[allow(clippy::large_enum_variant)]
enum SubmitOutcome {
    Existing(RunRecord),
    New { record: RunRecord, plan: RunPlan },
}

enum RecoveryBegin {
    Prompt {
        prompt: Prompt,
        session: SessionId,
        attempt: u32,
        continuation: bool,
    },
    CancelRequested,
    Interrupt {
        reason: String,
    },
    Completed {
        result: String,
    },
    Deferred(RunRecord),
    Terminal(RunRecord),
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

#[derive(Clone, PartialEq)]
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
    /// The service entered Closing after the run was scheduled but before
    /// this send could be committed: preserve the run, never settle it.
    Shutdown,
    Send,
}

fn commit_send(state: &mut ServiceState, run_id: &RunId, key: &InstanceKey) -> SendCommit {
    let phase = state.phase;
    let has_instance = state.instances.contains_key(key);
    let Some(entry) = state.runs.get_mut(run_id) else {
        return SendCommit::Skip;
    };
    if entry.record.is_terminal() || entry.settling {
        return SendCommit::Skip;
    }
    if phase != ServicePhase::Open {
        return SendCommit::Shutdown;
    }
    if !has_instance {
        return SendCommit::Stop;
    }
    if entry.record.cancel_requested {
        return SendCommit::Cancel;
    }
    entry.prompt_sending = true;
    SendCommit::Send
}

#[derive(Clone)]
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
    /// Prompt runs by stable id, backed by the durable run journal.
    runs: BTreeMap<RunId, RunEntry>,
    /// Sessions retired from the index (normally hidden background sessions).
    /// Late harness events and refreshes cannot recreate a tombstoned id.
    retired_sessions: BTreeSet<(HarnessId, SessionId)>,
    /// Sessions whose run settled `Cancelled`/`Interrupted` without confirmed
    /// stop evidence from the server. Transient by design: only a real server
    /// `Idle`/`SessionDeleted` (or probe stop evidence) releases the hold.
    unconfirmed_busy_sessions: BTreeSet<(HarnessId, SessionId)>,
    /// Pending permission/question asks, keyed by harness/session/kind/id.
    asks: BTreeMap<AskKey, AskEntry>,
    auto_allow_policy: AutoAllowPolicy,
    auto_allow_clock: Arc<dyn AutoAllowClock>,
    /// The last current-schema settings snapshot loaded or saved.
    settings: AppSettings,
    /// The loaded/regenerated model cache (single-writer runtime state).
    model_cache: Vec<ModelInfo>,
    /// Durable workspace index keyed by normalized path.
    workspaces: BTreeMap<String, WorkspaceRecord>,
    /// Client idempotency key -> durable run id.
    idempotency: BTreeMap<String, RunId>,
    /// Verified managed-child records for active runtime instances, keyed by
    /// the same harness/scope key as `instances`.
    children: BTreeMap<InstanceKey, ManagedChildRecord>,
    /// Read-only load diagnostics for the doctor/T14 surface.
    diagnostics: Vec<RuntimeDiagnostic>,
    /// Harnesses whose last start ended in a named interactive-login
    /// requirement, by harness id (the detail for `auth-required`). Not
    /// durable: cleared by a successful start or an explicit stop. Metadata
    /// reports it so status and the doctor can tell "log in" apart from "not
    /// running" without keeping a dead adapter registered.
    auth_pending: BTreeMap<HarnessId, String>,
    /// Runs for which this host already sent a recovery prompt. Transient by
    /// design: the one-attempt-per-restart bound is reset by a new process.
    recovery_prompts: BTreeSet<RunId>,
    phase: ServicePhase,
}

struct ServiceShared {
    registry: HarnessRegistry,
    config: RuntimeServiceConfig,
    host: Mutex<HarnessHost>,
    /// Shared while a start runs (different harness keys may cold-start at
    /// the same time); exclusive for stop, shutdown, idle stop and
    /// settings/cache mutations, which must wait for in-flight starts.
    lifecycle: tokio::sync::RwLock<()>,
    /// In-flight harness starts by instance key. A second caller for the same
    /// key awaits the leader's result instead of starting a second adapter or
    /// queueing behind the cold start.
    start_flights: Mutex<HashMap<InstanceKey, StartFlight>>,
    /// Serializes settings/model-cache writes so the runtime stays the single
    /// writer under concurrent mutations.
    storage: tokio::sync::Mutex<()>,
    /// Serializes staged durable transitions from state capture through the
    /// journal writer round-trip to apply/publish, without holding `state`
    /// across blocking I/O.
    journal_gate: tokio::sync::Mutex<()>,
    journal: JournalWriter,
    /// Per harness and folder, the MCP servers the last disabling
    /// [`RuntimeService::set_mcp_enabled`] switched off. Lives as long as the
    /// host.
    mcp_taken_down: Mutex<BTreeMap<InstanceKey, BTreeSet<String>>>,
    /// Serializes explicit recovery passes.
    recovery: tokio::sync::Mutex<()>,
    /// Flips to true once the service enters Closing so run waiters wake with
    /// the preserved nonterminal record (no synthetic terminal settlement).
    closing: watch::Sender<bool>,
    /// Transient per-instance activity for the runtime-owned idle stop. Kept
    /// outside `ServiceState` so staged journal drafts never carry or clobber
    /// a wall-clock observation.
    idle: Mutex<BTreeMap<InstanceKey, InstanceIdle>>,
    /// Wall-clock of the last real harness activity for one session, used by
    /// the active-run watchdog. Kept outside staged state for the same reason
    /// as `idle`.
    run_activity: Mutex<BTreeMap<(InstanceKey, SessionId), Instant>>,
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

fn lock_idle(shared: &ServiceShared) -> MutexGuard<'_, BTreeMap<InstanceKey, InstanceIdle>> {
    shared
        .idle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_harness(handle: &HarnessHandle) -> MutexGuard<'_, Box<dyn Harness>> {
    handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The settled result of one harness start, shared by every caller that
/// joined it. `None` while the start is still in flight.
type StartOutcome = Result<HarnessMetadata, ServiceError>;

/// Whether a start may wake an attached service its owner stopped. Sending and
/// an explicit Start may; reading may not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartIntent {
    Launch,
    Attach,
}

struct StartFlight {
    intent: StartIntent,
    result: tokio::sync::watch::Sender<Option<StartOutcome>>,
}

fn lock_start_flights(shared: &ServiceShared) -> MutexGuard<'_, HashMap<InstanceKey, StartFlight>> {
    shared
        .start_flights
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Settles a start flight exactly once: publishes the result to every waiter
/// and frees the key for a later start. A leader dropped without settling
/// (panic or abort) removes its entry and wakes waiters with a named error so
/// no caller can wait forever on a flight that will never answer.
struct StartFlightGuard {
    shared: Arc<ServiceShared>,
    key: InstanceKey,
    sender: Option<tokio::sync::watch::Sender<Option<StartOutcome>>>,
}

impl StartFlightGuard {
    fn finish(mut self, result: StartOutcome) -> StartOutcome {
        {
            let mut flights = lock_start_flights(&self.shared);
            flights.remove(&self.key);
        }
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Some(result.clone()));
        }
        result
    }
}

impl Drop for StartFlightGuard {
    fn drop(&mut self) {
        let Some(sender) = self.sender.take() else {
            return;
        };
        {
            let mut flights = lock_start_flights(&self.shared);
            flights.remove(&self.key);
        }
        let _ = sender.send(Some(Err(ServiceError::Unavailable(
            "harness start was aborted".into(),
        ))));
    }
}

/// A dead managed child reported by an adapter, without touching the service
/// state. The caller already holds the adapter.
fn dead_instance_health_of(instance: &dyn Harness) -> Option<HarnessHealth> {
    let health = instance.health();
    let reported_exited = matches!(health.state, crate::harness::HealthState::Unavailable)
        && health
            .detail
            .as_deref()
            .is_some_and(|detail| detail.ends_with(" exited"));
    if reported_exited {
        return Some(health);
    }
    match instance.managed_child() {
        Some(attachment) if !managed_child_is_current(&attachment.identity) => {
            Some(HarnessHealth::unavailable("harness process exited"))
        }
        _ => None,
    }
}

/// The same dead-child check without waiting for the adapter. A long catalog
/// or session operation holds the adapter lock; the status view must still
/// answer instead of turning into a door timeout.
fn try_dead_instance_health(handle: &HarnessHandle) -> Option<HarnessHealth> {
    let instance = handle.try_lock().ok()?;
    dead_instance_health_of(instance.as_ref())
}

/// Read an adapter's health only if its lock is free. Reporting ready for a
/// tracked-but-busy instance is preferable to blocking the whole status reply;
/// a genuinely dead child is still caught once its lock is free.
fn try_health(handle: &HarnessHandle) -> Option<HarnessHealth> {
    handle.try_lock().ok().map(|instance| instance.health())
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

/// How long a growing block of text may wait for its next version. Every
/// version carries the whole text, so the ones in between are only cost: each
/// one is journalled, pushed and drawn.
const TEXT_COALESCE: Duration = Duration::from_millis(50);

/// The part a streamed text event redraws; `None` for everything else.
fn streamed_text(event: &HarnessEvent) -> Option<(&SessionId, &str)> {
    match event {
        HarnessEvent::PartSnapshot { part }
            if matches!(
                part.payload,
                crate::harness::PartPayload::Text(_) | crate::harness::PartPayload::Reasoning(_)
            ) =>
        {
            Some((&part.session, part.id.as_str()))
        }
        _ => None,
    }
}

/// Takes the events that arrived within one [`TEXT_COALESCE`] of `first`, with
/// each streamed text kept once in its newest form. Anything that is not
/// streamed text ends the wait, so nothing is ever overtaken by it.
async fn coalesce_text(first: HarnessEvent, events: &Receiver<HarnessEvent>) -> Vec<HarnessEvent> {
    let mut batch = vec![first];
    if streamed_text(&batch[0]).is_none() {
        return batch;
    }
    let deadline = tokio::time::Instant::now() + TEXT_COALESCE;
    while let Ok(Ok(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
        let Some(part) = streamed_text(&event) else {
            batch.push(event);
            break;
        };
        match batch
            .iter()
            .position(|held| streamed_text(held) == Some(part))
        {
            Some(held) => batch[held] = event,
            None => batch.push(event),
        }
    }
    batch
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
            for event in coalesce_text(event, &events).await {
                let actions = shared.publish_harness_event(&key, event).await;
                if !actions.is_empty() {
                    service.handle_run_actions(actions).await;
                }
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

/// Which MCP servers a [`RuntimeService::set_mcp_enabled`] call saw and toggled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSetReport {
    /// Every configured MCP server name reported for the workspace.
    pub servers: Vec<String>,
    /// The names this call actually disconnected (disabling) or reconnected
    /// (enabling); servers already in the requested state are left alone.
    pub changed: Vec<String>,
}

/// Toggle a workspace's MCP servers through the adapter's own runtime MCP
/// methods, on its locked instance. A first `mcp_servers` read on a cold
/// workspace can come back empty while its location initializes, so an empty
/// list gets a short bounded retry before being read as "no MCP servers".
fn set_mcp_on_instance(
    harness: &mut dyn Harness,
    directory: Option<&Path>,
    enabled: bool,
    taken_down: Option<&BTreeSet<String>>,
) -> Result<McpSetReport, HarnessError> {
    harness.set_mcp_location(directory.map(Path::to_path_buf));
    let result = set_mcp_batch(harness, enabled, taken_down);
    harness.set_mcp_location(None);
    result
}

/// `taken_down` names what the last disabling batch switched off: enabling
/// brings back exactly those, so a server the person switched off alone stays
/// off. Their reported status is not asked, because an adapter may report its
/// configuration, not its live servers. Without a record (this host never
/// disabled any) every disabled server comes back.
fn set_mcp_batch(
    harness: &mut dyn Harness,
    enabled: bool,
    taken_down: Option<&BTreeSet<String>>,
) -> Result<McpSetReport, HarnessError> {
    let mut servers = harness.mcp_servers()?;
    for _ in 0..2 {
        if !servers.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
        servers = harness.mcp_servers()?;
    }
    let names: Vec<String> = servers.iter().map(|server| server.name.clone()).collect();
    let targets: Vec<String> = servers
        .into_iter()
        .filter(|server| match (enabled, taken_down) {
            (true, Some(names)) => names.contains(&server.name),
            (true, None) => server.status == McpStatus::Disabled,
            (false, _) => server.status != McpStatus::Disabled,
        })
        .map(|server| server.name)
        .collect();
    let mut changed = Vec::new();
    let mut failures = Vec::new();
    for name in targets {
        let result = if enabled {
            harness.connect_mcp(&name)
        } else {
            harness.disconnect_mcp(&name)
        };
        match result {
            Ok(()) => changed.push(name),
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    if !failures.is_empty() {
        if !enabled && !changed.is_empty() {
            for name in &changed {
                let _ = harness.connect_mcp(name);
            }
        }
        return Err(HarnessError::Failed(format!(
            "MCP {} failed: {}",
            if enabled { "enable" } else { "disable" },
            failures.join("; ")
        )));
    }
    Ok(McpSetReport {
        servers: names,
        changed,
    })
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

/// Whether one adapter event is evidence of user, turn or session activity for
/// the idle stop. Connection health/presence and catalog snapshots are passive
/// background chatter: a managed workspace adapter's health task emits
/// `Health` periodically (roughly every ten seconds for the v1 adapter) and
/// its stream task emits reconnect/connected notices, so counting those would
/// reset the idle clock forever and no workspace server would ever stop.
/// Messages, parts, session lifecycle/status changes,
/// asks, command output and errors are real activity; in particular the final
/// `Idle` status of a turn still resets the window. An explicit catalog/model
/// request already counts as activity in `ensure_started_key`; only the
/// unsolicited load events are passive here.
fn event_counts_as_activity(event: &HarnessEvent) -> bool {
    match event {
        HarnessEvent::Connected
        | HarnessEvent::Reconnecting { .. }
        | HarnessEvent::Disconnected { .. }
        | HarnessEvent::Exited
        | HarnessEvent::Health(_)
        | HarnessEvent::ModelsLoaded { .. }
        | HarnessEvent::AgentsLoaded { .. }
        | HarnessEvent::CommandsLoaded { .. }
        | HarnessEvent::SkillsLoaded { .. } => false,
        HarnessEvent::SessionCreated { .. }
        | HarnessEvent::SessionChanged { .. }
        | HarnessEvent::SessionDeleted { .. }
        | HarnessEvent::SessionStatus { .. }
        | HarnessEvent::MessageSnapshot { .. }
        | HarnessEvent::PartSnapshot { .. }
        | HarnessEvent::PartRemoved { .. }
        | HarnessEvent::Todos { .. }
        | HarnessEvent::PermissionAsked { .. }
        | HarnessEvent::PermissionReplied { .. }
        | HarnessEvent::QuestionAsked { .. }
        | HarnessEvent::QuestionResolved { .. }
        | HarnessEvent::CommandOutput { .. }
        | HarnessEvent::Error { .. } => true,
    }
}

/// Whether an active run is actually attached to the instance whose managed
/// child just exited. A run is attached once the adapter accepted/sent it, or
/// while its send commit is in flight. A freshly submitted follow-up that is
/// still being prepared by `drive_run` (queued/running, `accepted == false`,
/// `sent == false`, no send in flight) belongs to the *next* instance: it is
/// the very caller whose `ensure_started_key` is retiring the dead adapter and
/// starting a replacement. Instance-exit settlement must skip it so it can be
/// sent once to the fresh server instead of failing with "harness exited"
/// before any request ever reached the dead child.
fn run_is_attached_to_exit(entry: &RunEntry) -> bool {
    entry.record.accepted
        || entry.record.sent
        || entry.prompt_sending
        // A run creating its own session has no other instance it could be
        // re-homed to: it is still on the exiting instance while its session
        // is being created. Only an existing-session follow-up (session
        // already bound) being prepared for the replacement is skipped.
        || entry.record.session.is_none()
}

/// Clear the `running` flag of sessions served by an instance whose harness
/// process exited, disconnected or failed at the server level, publishing one
/// Session update per changed row. Otherwise a persisted `running=true` row
/// would keep rejecting follow-up prompts with SessionBusy even after the
/// runtime run itself has settled.
///
/// Rows positively naming this workspace are always cleared; rows naming
/// another workspace (served by another managed child) are untouched. A
/// legacy/restored row with no directory is cleared only when no active
/// runtime run still references that session, or when this harness has no
/// other tracked instance that could own it. That keeps a directory-less row
/// on workspace B from being reported idle merely because workspace A died
/// while B's turn is still running. Call this after the exiting instance's
/// own nonterminal runs have been settled or marked settling.
fn clear_running_sessions_for_instance(
    state: &mut ServiceState,
    key: &InstanceKey,
    updates: &mut StateUpdates,
) {
    // A stopped/exited instance can no longer run any turn on its server, so
    // its in-memory unconfirmed-busy quarantine dies with it. Removing it here
    // also lets the running-row cleanup below clear quarantined rows.
    let quarantined: Vec<(HarnessId, SessionId)> =
        state.unconfirmed_busy_sessions.iter().cloned().collect();
    for (harness, session) in quarantined {
        if harness != key.0 {
            continue;
        }
        if key.1.is_some()
            && state
                .sessions
                .get(&harness, &session)
                .and_then(|record| record.directory.as_deref())
                != key.1.as_deref()
        {
            continue;
        }
        state.unconfirmed_busy_sessions.remove(&(harness, session));
    }
    let active_run_sessions: BTreeSet<(HarnessId, SessionId)> = state
        .runs
        .values()
        .filter(|entry| !entry.record.is_terminal() && !entry.settling)
        .filter_map(|entry| {
            entry
                .record
                .session
                .as_ref()
                .map(|session| (entry.record.harness.clone(), session.clone()))
        })
        .collect();
    let has_other_instances = state
        .instances
        .keys()
        .any(|instance| instance.0 == key.0 && instance != key);
    let running: Vec<SessionId> = state
        .sessions
        .list()
        .into_iter()
        .filter(|record| {
            if record.harness != key.0 || !record.running {
                return false;
            }
            if key.1.is_none() || record.directory.as_deref() == key.1.as_deref() {
                return true;
            }
            if record.directory.is_some() {
                // Positively another workspace's row.
                return false;
            }
            // Directory-less row: still running when another tracked instance
            // could own it and an active run references that session.
            !(has_other_instances
                && active_run_sessions.contains(&(record.harness.clone(), record.id.clone())))
        })
        .map(|record| record.id)
        .collect();
    for session in running {
        if let Some(event) = state.sessions.record_event(
            &key.0,
            key.1.as_deref(),
            &HarnessEvent::SessionStatus {
                session,
                state: SessionState::Idle,
            },
        ) {
            updates.event(RuntimeEvent::Session(event));
        }
    }
}

/// Clear one session's indexed `running` flag, publishing one durable
/// `SessionEvent::Updated` (running=false) through the transaction that
/// persists the rest of the staged runtime state.
fn clear_session_running(
    state: &mut ServiceState,
    harness: &HarnessId,
    session: &SessionId,
    updates: &mut StateUpdates,
) {
    if state
        .unconfirmed_busy_sessions
        .contains(&(harness.clone(), session.clone()))
    {
        return;
    }
    let Some(current) = state.sessions.get(harness, session) else {
        return;
    };
    if !current.running {
        return;
    }
    let directory = current.directory.clone();
    if let Some(event) = state.sessions.record_event(
        harness,
        directory.as_deref(),
        &HarnessEvent::SessionStatus {
            session: session.clone(),
            state: SessionState::Idle,
        },
    ) {
        updates.event(RuntimeEvent::Session(event));
    }
}

/// Clear one session's indexed `running` flag after a run for that session has
/// settled terminal, unless another nonterminal run still targets the same
/// harness and session. Recovery can interrupt or fail a persisted run whose
/// session row was durably recorded as `running=true`; leaving that row set
/// would reject the next follow-up as busy and show a stale spinner forever.
/// Call only after the settled run's record is terminal, so the run itself is
/// not counted as another active owner.
fn clear_session_running_after_settle(
    state: &mut ServiceState,
    record: &RunRecord,
    updates: &mut StateUpdates,
) {
    let Some(session) = record.session.as_ref() else {
        return;
    };
    let another_active_run = state.runs.values().any(|entry| {
        !entry.record.is_terminal()
            && !entry.settling
            && entry.record.harness == record.harness
            && entry.record.session.as_ref() == Some(session)
    });
    if another_active_run {
        return;
    }
    clear_session_running(state, &record.harness, session, updates);
}

/// Hold an unconfirmed-busy session until real stop evidence arrives. The
/// in-memory quarantine also rejects follow-ups, and marking `running=true`
/// makes the unknown server turn visible instead of silently admitting work.
fn mark_session_quarantined(
    state: &mut ServiceState,
    harness: &HarnessId,
    session: &SessionId,
    updates: &mut StateUpdates,
) {
    state
        .unconfirmed_busy_sessions
        .insert((harness.clone(), session.clone()));
    let mark_running = state
        .sessions
        .get(harness, session)
        .is_some_and(|record| !record.running);
    if mark_running
        && let Some(event) = state.sessions.record_event(
            harness,
            None,
            &HarnessEvent::SessionStatus {
                session: session.clone(),
                state: SessionState::Busy,
            },
        )
    {
        updates.event(RuntimeEvent::Session(event));
    }
}

/// Clear stale `running` rows whose session is referenced by durable runs but
/// has no nonterminal, nonsettling run left. A settling run already committed
/// to a terminal outcome, so its session must not keep rejecting follow-ups.
/// Rows with no referencing run are harness-reported busy/subagent state and
/// stay untouched; the `a busy session refuses a follow up` contract owns them.
fn clear_orphaned_running_sessions(state: &mut ServiceState, updates: &mut StateUpdates) {
    let mut referenced_active: BTreeMap<(HarnessId, SessionId), bool> = BTreeMap::new();
    for entry in state.runs.values() {
        let Some(session) = &entry.record.session else {
            continue;
        };
        let active = !entry.record.is_terminal() && !entry.settling;
        referenced_active
            .entry((entry.record.harness.clone(), session.clone()))
            .and_modify(|any_active| *any_active |= active)
            .or_insert(active);
    }
    let orphaned: Vec<(HarnessId, SessionId)> = state
        .sessions
        .list()
        .into_iter()
        .filter(|record| record.running)
        .filter_map(|record| {
            let key = (record.harness.clone(), record.id.clone());
            if state.unconfirmed_busy_sessions.contains(&key) {
                return None;
            }
            referenced_active
                .get(&key)
                .is_some_and(|active| !*active)
                .then_some(key)
        })
        .collect();
    for (harness, session) in orphaned {
        clear_session_running(state, &harness, &session, updates);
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
        .unconfirmed_busy_sessions
        .remove(&(harness.clone(), session.clone()));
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

/// Sessions the door must not project: permanent retired tombstones plus the
/// sessions of active background runs this runtime created. A background run
/// retires its session before it settles terminal, so the active-run half
/// covers the window before the tombstone lands.
fn hidden_session_contains(state: &ServiceState, harness: &HarnessId, session: &SessionId) -> bool {
    if state
        .retired_sessions
        .contains(&(harness.clone(), session.clone()))
    {
        return true;
    }
    state.runs.values().any(|entry| {
        !entry.record.is_terminal()
            && entry.record.background
            && entry.record.session_created_by_run
            && &entry.record.harness == harness
            && entry.record.session.as_ref() == Some(session)
    })
}

fn hidden_sessions(state: &ServiceState) -> BTreeSet<(HarnessId, SessionId)> {
    let mut hidden = state.retired_sessions.clone();
    for entry in state.runs.values() {
        if entry.record.is_terminal()
            || !entry.record.background
            || !entry.record.session_created_by_run
        {
            continue;
        }
        if let Some(session) = &entry.record.session {
            hidden.insert((entry.record.harness.clone(), session.clone()));
        }
    }
    hidden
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

fn workspace_snapshot(state: &ServiceState, extra_runs: &[&RunRecord]) -> Vec<WorkspaceRecord> {
    let mut workspaces: BTreeMap<String, WorkspaceRecord> = state
        .workspaces
        .iter()
        .map(|(path, record)| (path.clone(), record.clone()))
        .collect();
    for session in state.sessions.list() {
        if let Some(directory) = &session.directory {
            merge_workspace(
                &mut workspaces,
                directory,
                session.created_ms,
                session.updated_ms,
            );
        }
    }
    for entry in state.runs.values() {
        if let Some(directory) = &entry.record.directory {
            merge_workspace(
                &mut workspaces,
                directory,
                entry.record.created_ms,
                entry.record.updated_ms,
            );
        }
    }
    for run in extra_runs {
        if let Some(directory) = &run.directory {
            merge_workspace(&mut workspaces, directory, run.created_ms, run.updated_ms);
        }
    }
    workspaces.into_values().collect()
}

/// Clone the mutable service state into a staging draft. Expensive handles
/// (pump tasks, subscriber queues, the journal writer) are deliberately not
/// shared with the draft; transitions are prepared here and applied to the
/// live state only after the journal batch succeeds.
fn clone_staging_state(live: &ServiceState) -> ServiceState {
    let runs = live
        .runs
        .iter()
        .map(|(id, entry)| {
            let watch = watch::channel(entry.record.clone()).0;
            (
                id.clone(),
                RunEntry {
                    record: entry.record.clone(),
                    watch,
                    task: None,
                    turn: entry.turn.clone(),
                    send_abort: Arc::new(AtomicBool::new(entry.send_abort.load(Ordering::SeqCst))),
                    prompt_sending: entry.prompt_sending,
                    prompt_taken: Arc::clone(&entry.prompt_taken),
                    awaiting_turn_start: entry.awaiting_turn_start,
                    interrupt_error: entry.interrupt_error.clone(),
                    idle_seen: entry.idle_seen,
                    interrupt_issued: entry.interrupt_issued,
                    suppress_next_busy_interrupt: entry.suppress_next_busy_interrupt,
                    settling: entry.settling,
                    held_waiting: entry.held_waiting,
                },
            )
        })
        .collect();
    ServiceState {
        sessions: live.sessions.clone(),
        subscribers: Vec::new(),
        instances: live
            .instances
            .iter()
            .map(|(key, instance)| {
                (
                    key.clone(),
                    RunningInstance {
                        handle: Arc::clone(&instance.handle),
                        pump: None,
                    },
                )
            })
            .collect(),
        pending: live.pending.clone(),
        runs,
        retired_sessions: live.retired_sessions.clone(),
        unconfirmed_busy_sessions: live.unconfirmed_busy_sessions.clone(),
        asks: live.asks.clone(),
        auto_allow_policy: live.auto_allow_policy.clone(),
        auto_allow_clock: Arc::clone(&live.auto_allow_clock),
        settings: live.settings.clone(),
        model_cache: live.model_cache.clone(),
        workspaces: live.workspaces.clone(),
        idempotency: live.idempotency.clone(),
        children: live.children.clone(),
        diagnostics: live.diagnostics.clone(),
        auth_pending: live.auth_pending.clone(),
        recovery_prompts: live.recovery_prompts.clone(),
        phase: live.phase,
    }
}

/// Once a record is accepted or terminal its prompt body is no longer
/// resendable, so the staging draft drops it before the persistence batch is
/// computed and the same stripped copy feeds the watch/event fan-out.
fn strip_consumed_prompts(draft: &mut ServiceState, updates: &mut StateUpdates) {
    for entry in draft.runs.values_mut() {
        strip_consumed_prompt(&mut entry.record);
    }
    for (_, record) in &mut updates.watches {
        strip_consumed_prompt(record);
    }
    for event in &mut updates.events {
        if let RuntimeEvent::Run(RunEvent::Submitted(record) | RunEvent::Updated(record)) = event {
            strip_consumed_prompt(record);
        }
    }
}

/// Patch the fields a staged transition changed back onto the live state.
/// Fields the transition did not touch are left alone so short non-journal
/// mutations (auto-allow policy, transient prompt flags) are not clobbered
/// while the writer thread is busy.
fn apply_staged_state(live: &mut ServiceState, baseline: &ServiceState, draft: &ServiceState) {
    if baseline.sessions != draft.sessions {
        live.sessions = draft.sessions.clone();
    }
    for key in baseline.asks.keys() {
        if !draft.asks.contains_key(key) {
            live.asks.remove(key);
        }
    }
    for (key, ask) in &draft.asks {
        if baseline.asks.get(key) != Some(ask) {
            live.asks.insert(key.clone(), ask.clone());
        }
    }
    for key in baseline
        .retired_sessions
        .difference(&draft.retired_sessions)
    {
        live.retired_sessions.remove(key);
    }
    for key in draft
        .retired_sessions
        .difference(&baseline.retired_sessions)
    {
        live.retired_sessions.insert(key.clone());
    }
    for key in baseline
        .unconfirmed_busy_sessions
        .difference(&draft.unconfirmed_busy_sessions)
    {
        live.unconfirmed_busy_sessions.remove(key);
    }
    for key in draft
        .unconfirmed_busy_sessions
        .difference(&baseline.unconfirmed_busy_sessions)
    {
        live.unconfirmed_busy_sessions.insert(key.clone());
    }
    if baseline.workspaces != draft.workspaces {
        live.workspaces = draft.workspaces.clone();
    }
    if baseline.idempotency != draft.idempotency {
        live.idempotency = draft.idempotency.clone();
    }
    if baseline.children != draft.children {
        live.children = draft.children.clone();
    }
    if baseline.auto_allow_policy != draft.auto_allow_policy {
        live.auto_allow_policy = draft.auto_allow_policy.clone();
    }
    if baseline.settings != draft.settings {
        live.settings = draft.settings.clone();
    }
    if baseline.model_cache != draft.model_cache {
        live.model_cache = draft.model_cache.clone();
    }
    if baseline.phase != draft.phase {
        live.phase = draft.phase;
    }
    if baseline.auth_pending != draft.auth_pending {
        live.auth_pending = draft.auth_pending.clone();
    }
    for run in baseline
        .recovery_prompts
        .difference(&draft.recovery_prompts)
    {
        live.recovery_prompts.remove(run);
    }
    for run in draft
        .recovery_prompts
        .difference(&baseline.recovery_prompts)
    {
        live.recovery_prompts.insert(run.clone());
    }
    if !Arc::ptr_eq(&baseline.auto_allow_clock, &draft.auto_allow_clock) {
        live.auto_allow_clock = Arc::clone(&draft.auto_allow_clock);
    }

    for (id, draft_entry) in &draft.runs {
        let Some(base_entry) = baseline.runs.get(id) else {
            let watch = watch::channel(draft_entry.record.clone()).0;
            live.runs.insert(
                id.clone(),
                RunEntry {
                    record: draft_entry.record.clone(),
                    watch,
                    task: None,
                    turn: draft_entry.turn.clone(),
                    send_abort: Arc::new(AtomicBool::new(
                        draft_entry.send_abort.load(Ordering::SeqCst),
                    )),
                    prompt_sending: draft_entry.prompt_sending,
                    prompt_taken: Arc::clone(&draft_entry.prompt_taken),
                    awaiting_turn_start: draft_entry.awaiting_turn_start,
                    interrupt_error: draft_entry.interrupt_error.clone(),
                    idle_seen: draft_entry.idle_seen,
                    interrupt_issued: draft_entry.interrupt_issued,
                    suppress_next_busy_interrupt: draft_entry.suppress_next_busy_interrupt,
                    settling: draft_entry.settling,
                    held_waiting: draft_entry.held_waiting,
                },
            );
            continue;
        };
        let Some(live_entry) = live.runs.get_mut(id) else {
            continue;
        };
        if base_entry.record != draft_entry.record {
            live_entry.record = draft_entry.record.clone();
        }
        live_entry.turn = draft_entry.turn.clone();
        if base_entry.send_abort.load(Ordering::SeqCst)
            != draft_entry.send_abort.load(Ordering::SeqCst)
        {
            live_entry.send_abort.store(
                draft_entry.send_abort.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
        }
        if base_entry.prompt_sending != draft_entry.prompt_sending {
            live_entry.prompt_sending = draft_entry.prompt_sending;
        }
        if base_entry.awaiting_turn_start != draft_entry.awaiting_turn_start {
            live_entry.awaiting_turn_start = draft_entry.awaiting_turn_start;
        }
        if base_entry.interrupt_error != draft_entry.interrupt_error {
            live_entry.interrupt_error = draft_entry.interrupt_error.clone();
        }
        if base_entry.idle_seen != draft_entry.idle_seen {
            live_entry.idle_seen = draft_entry.idle_seen;
        }
        if base_entry.interrupt_issued != draft_entry.interrupt_issued {
            live_entry.interrupt_issued = draft_entry.interrupt_issued;
        }
        if base_entry.suppress_next_busy_interrupt != draft_entry.suppress_next_busy_interrupt {
            live_entry.suppress_next_busy_interrupt = draft_entry.suppress_next_busy_interrupt;
        }
        if base_entry.held_waiting != draft_entry.held_waiting {
            live_entry.held_waiting = draft_entry.held_waiting;
        }
        if base_entry.settling != draft_entry.settling {
            live_entry.settling = draft_entry.settling;
        }
    }
    for id in baseline.runs.keys() {
        if !draft.runs.contains_key(id) {
            live.runs.remove(id);
        }
    }
    if draft.diagnostics.len() > baseline.diagnostics.len() {
        live.diagnostics.extend(
            draft.diagnostics[baseline.diagnostics.len()..]
                .iter()
                .cloned(),
        );
    }
}

fn staged_runtime_state(state: &ServiceState) -> RuntimeStateFile {
    RuntimeStateFile {
        workspaces: workspace_snapshot(state, &[]),
        sessions: state
            .sessions
            .list()
            .iter()
            .map(DurableSessionRecord::from_record)
            .collect(),
        children: state.children.values().cloned().collect(),
    }
}

fn persistence_batch(baseline: &ServiceState, draft: &ServiceState) -> JournalBatch {
    let mut run_records = Vec::new();
    let mut changed_runs = Vec::new();
    for (id, entry) in &draft.runs {
        let changed = baseline
            .runs
            .get(id)
            .is_none_or(|base| base.record != entry.record);
        if changed {
            run_records.push(entry.record.clone());
            changed_runs.push(id.clone());
        }
    }
    let runtime_changed = baseline.sessions != draft.sessions
        || baseline.workspaces != draft.workspaces
        || baseline.children != draft.children;
    JournalBatch {
        run_records,
        runtime_state: runtime_changed.then(|| staged_runtime_state(draft)),
        changed_runs,
    }
}

/// Recovery eligibility is decided by durable run ownership plus session
/// ownership, never by adapter id or workspace. External, unmanaged and
/// client-owned turns are left completely untouched.
fn recovery_eligible(state: &ServiceState, record: &RunRecord) -> bool {
    if record.owner != RunOwnership::Runtime {
        return false;
    }
    match &record.session {
        None => record.session_ownership == Some(SessionOwnership::Runtime),
        Some(session) => {
            let indexed = state.sessions.get(&record.harness, session);
            if let Some(indexed) = indexed
                && indexed.ownership != SessionOwnership::Runtime
            {
                return false;
            }
            match record.session_ownership {
                Some(SessionOwnership::Runtime) => true,
                None => {
                    indexed.is_some_and(|session| session.ownership == SessionOwnership::Runtime)
                }
                Some(SessionOwnership::External | SessionOwnership::Unmanaged) => false,
            }
        }
    }
}

/// Restore a runtime-owned session record when a run's adapter evidence proves
/// its session exists but the runtime index lost the metadata (for example a
/// lost/corrupt runtime.json). This is metadata restoration, never the
/// creation of a replacement backend session.
fn ensure_recovered_session(state: &mut ServiceState, record: &RunRecord) -> bool {
    let Some(session) = &record.session else {
        return false;
    };
    if state.sessions.get(&record.harness, session).is_some() {
        return false;
    }
    let title = record
        .new_session
        .title
        .clone()
        .unwrap_or_else(|| "Recovered chat".into());
    state.sessions.restore(SessionRecord {
        id: session.clone(),
        harness: record.harness.clone(),
        directory: record.directory.clone(),
        title,
        parent: record.new_session.parent.clone(),
        running: false,
        ownership: SessionOwnership::Runtime,
        updated_ms: now_ms(),
        created_ms: record.created_ms,
        origin: None,
    });
    true
}

fn terminal_recovery_outcome(record: &RunRecord) -> RecoveryOutcome {
    let run = record.id.clone();
    match record.state {
        RunState::Completed => RecoveryOutcome::Completed {
            run,
            result: record.result.clone(),
        },
        RunState::Cancelled => RecoveryOutcome::Cancelled { run },
        RunState::Interrupted => RecoveryOutcome::Interrupted {
            run,
            reason: record.error.clone().unwrap_or_default(),
        },
        RunState::Failed => RecoveryOutcome::Failed {
            run,
            reason: record.error.clone().unwrap_or_default(),
        },
        _ => RecoveryOutcome::Skipped {
            run,
            reason: "run is not terminal".into(),
        },
    }
}

fn publish_updates_only(state: &mut ServiceState, updates: StateUpdates) {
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
    let mut settled = Vec::new();
    for entry in state.runs.values_mut() {
        if entry.record.is_terminal() || !matches(&entry.record) {
            continue;
        }
        entry.send_abort.store(true, Ordering::SeqCst);
        if entry.record.background
            && entry.record.session_created_by_run
            && let Some(session) = &entry.record.session
        {
            hidden.push((entry.record.harness.clone(), session.clone()));
        }
        let record = settle_entry_now(entry, outcome.clone());
        updates.settled(record.clone());
        settled.push(record);
        if let Some(task) = entry.task.take() {
            tasks.push(task);
        }
    }
    for (harness, session) in hidden {
        if let Some(event) = tombstone_session(state, &harness, &session) {
            updates.event(RuntimeEvent::Session(event));
        }
    }
    for record in &settled {
        clear_session_running_after_settle(state, record, updates);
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

/// Evidence that this session's turn is going on past whatever held it.
fn event_moves_turn(event: &HarnessEvent, run_session: &SessionId) -> bool {
    match event {
        HarnessEvent::SessionStatus { session, state } => {
            session == run_session && matches!(state, SessionState::Busy | SessionState::Retry)
        }
        HarnessEvent::MessageSnapshot { message } => &message.session == run_session,
        HarnessEvent::PartSnapshot { part } => &part.session == run_session,
        HarnessEvent::PermissionReplied { session, .. }
        | HarnessEvent::QuestionResolved { session, .. } => session.as_ref() == Some(run_session),
        _ => false,
    }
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

/// Withdraw asks rooted at a settled run's session when no other active run
/// still owns that lineage. A cancelled turn's asks are dead even when the
/// harness stream never sends the matching resolved event.
fn withdraw_asks_for_settled_run(
    state: &mut ServiceState,
    record: &RunRecord,
    updates: &mut StateUpdates,
) {
    let Some(session) = record.session.clone() else {
        return;
    };
    let harness = record.harness.clone();
    let still_active = state.runs.values().any(|entry| {
        if entry.record.is_terminal() || entry.settling || entry.record.harness != harness {
            return false;
        }
        let Some(run_session) = entry.record.session.as_ref() else {
            return false;
        };
        if run_session == &session {
            return true;
        }
        owner_session_id(&state.sessions, &harness, run_session).0 == session
    });
    if still_active {
        return;
    }
    let keys: Vec<AskKey> = state
        .asks
        .iter()
        .filter(|(_, entry)| {
            entry.record.harness == harness
                && ask_roots(&entry.record)
                    .iter()
                    .any(|(root_harness, root)| root_harness == &harness && root == &session)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        if let Some(entry) = state.asks.remove(&key) {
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
    settled: &mut Vec<RunRecord>,
) {
    if entry.needs_background_retirement() {
        entry.settling = true;
        actions.push(RunAction::Settlement(RunSettlement {
            run: entry.record.id.clone(),
            outcome,
        }));
    } else {
        let record = settle_entry_now(entry, outcome);
        updates.settled(record.clone());
        settled.push(record);
    }
}

/// Prompt-free diagnostic label for one adapter observation. Never print the
/// `TurnObservation` itself: `Completed` carries the assistant result.
fn observation_kind(observation: &TurnObservation) -> &'static str {
    match observation {
        TurnObservation::Completed { .. } => "completed",
        TurnObservation::Active { .. } => "active",
        TurnObservation::Waiting { .. } => "waiting",
        TurnObservation::IdleWithPrompt { .. } => "idle-with-prompt",
        TurnObservation::NeverAccepted => "never-accepted",
        TurnObservation::MissingSession => "missing-session",
        TurnObservation::Indeterminate { .. } => "indeterminate",
    }
}

/// Prompt-free diagnostic label for one recovery decision.
fn recovery_decision_kind(decision: &RecoveryDecision) -> &'static str {
    match decision {
        RecoveryDecision::Completed { .. } => "completed",
        RecoveryDecision::Reattach => "reattach",
        RecoveryDecision::RestoreWaiting { .. } => "restore-waiting",
        RecoveryDecision::KeepWaiting { .. } => "keep-waiting",
        RecoveryDecision::Continue { .. } => "continue",
        RecoveryDecision::ResubmitOriginal => "resubmit-original",
        RecoveryDecision::Interrupt { .. } => "interrupt",
    }
}

/// Result of one live probe attempt for an active run.
enum RunProbeTick {
    /// The adapter was busy; the next tick retries without blocking it.
    Busy,
    /// This adapter has no live probe; the watchdog stops watching the run.
    Unsupported,
    /// The adapter supplied an observation.
    Observation(TurnObservation),
    /// The probe itself failed; the run remains active and is retried.
    Error(String),
}

/// Keep run Waiting state in step with the pending ask set. An ask holds every
/// active run rooted at its session (directly or through subagent lineage) in
/// Waiting; resolving the last ask either resumes observation or completes a
/// turn whose Idle already arrived while it was blocked.
fn reconcile_run_asks(state: &mut ServiceState, updates: &mut StateUpdates) -> Vec<RunAction> {
    if state.phase != ServicePhase::Open {
        // Clean stop preserves active runs and withdraws asks; a late
        // reconciliation must not settle a run or re-expose a waiting state.
        return Vec::new();
    }
    let pending = pending_ask_roots(&state.asks);
    let mut actions = Vec::new();
    let mut settled = Vec::new();
    for entry in state.runs.values_mut() {
        if entry.record.is_terminal() || entry.settling || !entry.prompt_active() {
            continue;
        }
        let Some(run_session) = entry.record.session.clone() else {
            continue;
        };
        if entry.record.cancel_requested && entry.idle_seen {
            // Cancel wins even while asks are still pending once the turn has
            // already idled. Background runs keep their retirement settlement
            // path on the way to Cancelled.
            let outcome = RunOutcome::Cancelled {
                error: entry.interrupt_error.clone(),
            };
            settle_run_entry_from_reconcile(entry, outcome, &mut actions, updates, &mut settled);
            continue;
        }
        let blocked = pending.contains(&(entry.record.harness.clone(), run_session));
        if blocked {
            if !entry.record.cancel_requested && entry.record.state != RunState::Waiting {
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
        if entry.held_waiting && !entry.record.cancel_requested && !entry.idle_seen {
            continue;
        }
        if entry.record.cancel_requested {
            entry.record.state = RunState::Running;
            entry.record.updated_ms = now_ms();
            let record = entry.record.clone();
            updates.updated(record);
        } else if entry.idle_seen {
            let outcome = RunOutcome::Completed(entry.turn.final_text());
            settle_run_entry_from_reconcile(entry, outcome, &mut actions, updates, &mut settled);
        } else {
            entry.record.state = RunState::Running;
            entry.record.updated_ms = now_ms();
            let record = entry.record.clone();
            updates.updated(record);
        }
    }
    for record in &settled {
        clear_session_running_after_settle(state, record, updates);
        if record.state == RunState::Cancelled {
            withdraw_asks_for_settled_run(state, record, updates);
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
    /// Advance the idle clock for an instance whose adapter produced an event.
    /// Unknown or already-stopping instances are ignored so a late queued
    /// event cannot resurrect or delay a stop that is already under way.
    fn note_event_activity(&self, key: &InstanceKey) {
        let now = Instant::now();
        let mut idle = lock_idle(self);
        if let Some(entry) = idle.get_mut(key)
            && !entry.stopping
        {
            entry.last_activity = now;
        }
    }

    /// Record that a real turn event arrived for one session; the active-run
    /// watchdog uses this wall-clock instead of persisted progress markers,
    /// which do not change while one text part streams many deltas.
    fn note_run_activity(&self, key: &InstanceKey, session: &SessionId) {
        self.run_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((key.clone(), session.clone()), Instant::now());
    }

    /// Prepare a durable transition on a staging draft, persist the resulting
    /// batch off the state mutex, then apply and fan out. Nothing becomes
    /// visible (memory, watches, events, actions) until the journal commit
    /// succeeds; a failed write records a diagnostic and leaves live state and
    /// disk as they were.
    async fn transact<T>(
        &self,
        prepare: impl FnOnce(&mut ServiceState, &mut StateUpdates) -> Result<T, ServiceError>,
    ) -> Result<T, ServiceError> {
        let _gate = self.journal_gate.lock().await;
        let (result, updates, baseline, draft, batch) = {
            let live = lock_state(self);
            let baseline = clone_staging_state(&live);
            let mut draft = clone_staging_state(&live);
            let mut updates = StateUpdates::default();
            let result = match prepare(&mut draft, &mut updates) {
                Ok(result) => result,
                Err(error) => return Err(error),
            };
            strip_consumed_prompts(&mut draft, &mut updates);
            let batch = persistence_batch(&baseline, &draft);
            (result, updates, baseline, draft, batch)
        };
        if let Err(error) = self.journal.write(batch).await {
            let mut live = lock_state(self);
            live.diagnostics.push(RuntimeDiagnostic {
                path: error.path.clone(),
                kind: error.kind,
                message: format!("journal write failed: {}", error.message),
            });
            return Err(ServiceError::Unavailable(error.service_message()));
        }
        let mut live = lock_state(self);
        apply_staged_state(&mut live, &baseline, &draft);
        publish_events(&mut live, &updates.events);
        for (run, record) in updates.watches {
            if let Some(entry) = live.runs.get(&run) {
                let _ = entry.watch.send_replace(record);
            }
        }
        Ok(result)
    }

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
    async fn publish_harness_event(
        &self,
        key: &InstanceKey,
        event: HarnessEvent,
    ) -> Vec<RunAction> {
        let counts_as_activity = event_counts_as_activity(&event);
        let event_session = event_session_id(&event).cloned();
        let is_session_deleted = matches!(event, HarnessEvent::SessionDeleted { .. });
        let key = key.clone();
        let result = self
            .transact(|state, updates| {
                let key = &key;
                if state.phase != ServicePhase::Open || !state.instances.contains_key(key) {
                    return Ok(Vec::new());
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
                // A real server Idle (or session deletion) is the only event
                // evidence that clears an unconfirmed-busy quarantine.
                match &event {
                    HarnessEvent::SessionStatus {
                        session,
                        state: status,
                    } if *status == SessionState::Idle => {
                        state
                            .unconfirmed_busy_sessions
                            .remove(&(key.0.clone(), session.clone()));
                    }
                    HarnessEvent::SessionDeleted { session } => {
                        state
                            .unconfirmed_busy_sessions
                            .remove(&(key.0.clone(), session.clone()));
                    }
                    _ => {}
                }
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
                    HarnessEvent::Disconnected { reason } => {
                        Some(RunOutcome::Failed(match reason {
                            Some(reason) => {
                                format!("unavailable: harness {} disconnected: {reason}", key.0)
                            }
                            None => format!("unavailable: harness {} disconnected", key.0),
                        }))
                    }
                    // An error that names no session (a broken SKILL.md, a failed
                    // config read) says nothing about a turn: it is published as
                    // the warning it is. A dead server reports Exited.
                    _ => None,
                };
                let mut actions = Vec::new();
                let mut ask_events = Vec::new();
                observe_ask_event(state, key, &event, &mut ask_events);
                if instance_outcome.is_some() {
                    state.children.remove(key);
                    withdraw_asks_for_instance(state, key, updates);
                }
                let pending_roots = pending_ask_roots(&state.asks);
                let mut settled = Vec::new();
                for entry in state.runs.values_mut() {
                    if entry.record.is_terminal() || entry.settling {
                        continue;
                    }
                    if !run_on_instance(&entry.record, key) {
                        continue;
                    }
                    if let Some(outcome) = &instance_outcome {
                        if !run_is_attached_to_exit(entry) {
                            // A brand-new follow-up being prepared for a fresh
                            // replacement instance, not a run on the dead one.
                            continue;
                        }
                        entry.send_abort.store(true, Ordering::SeqCst);
                        // Cancel wins: a stream drop or a dead child while a
                        // Stop is already latched must settle Cancelled (with
                        // any interrupt error), never mask it as Failed.
                        let outcome = if entry.record.cancel_requested {
                            RunOutcome::Cancelled {
                                error: entry.interrupt_error.clone(),
                            }
                        } else {
                            outcome.clone()
                        };
                        if entry.needs_background_retirement() {
                            entry.settling = true;
                            actions.push(RunAction::Settlement(RunSettlement {
                                run: entry.record.id.clone(),
                                outcome,
                            }));
                        } else {
                            let record = settle_entry_now(entry, outcome);
                            updates.settled(record.clone());
                            settled.push(record);
                        }
                        continue;
                    }
                    if !entry.prompt_active() {
                        continue;
                    }
                    let Some(run_session) = entry.record.session.clone() else {
                        continue;
                    };
                    if event_moves_turn(&event, &run_session) {
                        entry.held_waiting = false;
                    }
                    let mut outcome = None;
                    match &event {
                        HarnessEvent::SessionStatus { session, state }
                            if session == &run_session =>
                        {
                            let is_start =
                                matches!(state, SessionState::Busy | SessionState::Retry);
                            if entry.awaiting_turn_start {
                                if is_start {
                                    entry.awaiting_turn_start = false;
                                    entry.idle_seen = false;
                                    entry.turn.observe_status(*state);
                                    note_run_progress(
                                        entry,
                                        if *state == SessionState::Retry {
                                            "status:retry"
                                        } else {
                                            "status:busy"
                                        },
                                        true,
                                    );
                                    if entry.record.cancel_requested
                                        && let Some(handle) = &instance_handle
                                    {
                                        if entry.suppress_next_busy_interrupt {
                                            entry.suppress_next_busy_interrupt = false;
                                        } else if !entry.interrupt_issued {
                                            entry.interrupt_issued = true;
                                            actions.push(RunAction::Interrupt {
                                                run: entry.record.id.clone(),
                                                handle: Arc::clone(handle),
                                                session: run_session.clone(),
                                            });
                                        }
                                    }
                                } else if *state == SessionState::Idle
                                    && entry.record.cancel_requested
                                {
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
                                    note_run_progress(
                                        entry,
                                        if *state == SessionState::Retry {
                                            "status:retry"
                                        } else {
                                            "status:busy"
                                        },
                                        true,
                                    );
                                    if entry.record.cancel_requested
                                        && let Some(handle) = &instance_handle
                                    {
                                        if entry.suppress_next_busy_interrupt {
                                            entry.suppress_next_busy_interrupt = false;
                                        } else if !entry.interrupt_issued {
                                            entry.interrupt_issued = true;
                                            actions.push(RunAction::Interrupt {
                                                run: entry.record.id.clone(),
                                                handle: Arc::clone(handle),
                                                session: run_session.clone(),
                                            });
                                        }
                                    }
                                } else if *state == SessionState::Idle {
                                    note_run_progress(entry, "status:idle", false);
                                    if entry.record.cancel_requested {
                                        outcome = Some(RunOutcome::Cancelled {
                                            error: entry.interrupt_error.clone(),
                                        });
                                    } else if pending_roots.contains(&(
                                        entry.record.harness.clone(),
                                        run_session.clone(),
                                    )) {
                                        // The turn stopped while a permission/question
                                        // is still pending. Remember the idle; resolving
                                        // the last ask completes the run.
                                        entry.idle_seen = true;
                                    } else if entry.turn.can_settle_on_idle() {
                                        outcome =
                                            Some(RunOutcome::Completed(entry.turn.final_text()));
                                    }
                                }
                            }
                        }
                        HarnessEvent::MessageSnapshot { message }
                            if message.session == run_session =>
                        {
                            if !entry.awaiting_turn_start {
                                entry.turn.observe_message(message);
                                let progress = note_run_progress(
                                    entry,
                                    &format!("message:{}", message.id),
                                    true,
                                );
                                if progress
                                    && message.role == MessageRole::Assistant
                                    && entry.record.recovery_attempts > 0
                                {
                                    entry.record.recovery_attempts = 0;
                                }
                            }
                        }
                        HarnessEvent::PartSnapshot { part } if part.session == run_session => {
                            if !entry.awaiting_turn_start {
                                entry.turn.observe_part(part);
                                let counts = entry.turn.part_counts_as_recovery_progress(part);
                                let progress =
                                    note_run_progress(entry, &format!("part:{}", part.id), true);
                                if progress && counts && entry.record.recovery_attempts > 0 {
                                    entry.record.recovery_attempts = 0;
                                }
                            }
                        }
                        HarnessEvent::PartRemoved { session, part_id }
                            if session == &run_session =>
                        {
                            if !entry.awaiting_turn_start {
                                entry.turn.observe_part_removed(part_id);
                                note_run_progress(entry, &format!("part-removed:{part_id}"), false);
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
                            if entry.record.cancel_requested {
                                outcome = Some(RunOutcome::Cancelled {
                                    error: entry
                                        .interrupt_error
                                        .clone()
                                        .or_else(|| Some(message.clone())),
                                });
                            } else if !entry.prompt_sending
                                || entry.record.sent
                                || entry.record.accepted
                                || entry.prompt_taken.load(Ordering::SeqCst)
                            {
                                // Until the adapter takes the prompt or its turn
                                // is seen moving, a session error belongs to an
                                // older turn or startup noise. After that it is
                                // this run's own, even when the send has not been
                                // journalled yet.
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
                        updates.settled(record.clone());
                        settled.push(record);
                    }
                }
                for record in &settled {
                    clear_session_running_after_settle(state, record, updates);
                    if record.state == RunState::Cancelled {
                        // The stopped turn asked; nobody is left to hear it.
                        withdraw_asks_for_settled_run(state, record, updates);
                    }
                }
                if instance_outcome.is_some() {
                    // After this instance's own runs settled above (or were
                    // marked settling for background retirement), clear its
                    // running session rows without touching rows that still
                    // have an active run on another managed child.
                    clear_running_sessions_for_instance(state, key, updates);
                }
                actions.extend(reconcile_run_asks(state, updates));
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
                events.extend(std::mem::take(&mut updates.events));
                updates.events = events;
                Ok(actions)
            })
            .await;
        match result {
            Ok(actions) => {
                // Only real user/turn/session activity restarts the idle
                // window; passive health/connection/catalog events (a managed
                // workspace health task emits one periodically) must not keep
                // a server alive forever.
                if counts_as_activity {
                    self.note_event_activity(&key);
                    if let Some(session) = event_session {
                        if is_session_deleted {
                            self.run_activity
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&(key.clone(), session));
                        } else {
                            self.note_run_activity(&key, &session);
                        }
                    }
                }
                actions
            }
            Err(error) => {
                tracing::warn!(
                    "harness event persistence failed; dropping event and actions: {error}"
                );
                Vec::new()
            }
        }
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
        let config = RuntimeServiceConfig {
            paths,
            ..RuntimeServiceConfig::default()
        };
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

    /// Scratch-path variant of [`Self::with_auto_allow`] for probes and
    /// embedded hosts: journal/settings/cache paths are explicit so the
    /// default runtime directory is never touched.
    pub fn with_auto_allow_at(
        registry: HarnessRegistry,
        paths: RuntimePaths,
        policy: AutoAllowPolicy,
        clock: Arc<dyn AutoAllowClock>,
    ) -> Self {
        let config = RuntimeServiceConfig {
            paths,
            ..RuntimeServiceConfig::default()
        };
        Self::with_config_inner(registry, config, Some(policy), clock)
    }

    fn with_config_inner(
        registry: HarnessRegistry,
        config: RuntimeServiceConfig,
        auto_allow_override: Option<AutoAllowPolicy>,
        auto_allow_clock: Arc<dyn AutoAllowClock>,
    ) -> Self {
        let paths = config.paths.clone();
        let (mut settings, model_cache, loaded_journal) = if auto_allow_override.is_some() {
            (
                AppSettings::default(),
                Vec::new(),
                LoadedJournal {
                    state: RuntimeStateFile::default(),
                    sessions: Vec::new(),
                    runs: BTreeMap::new(),
                    idempotency: BTreeMap::new(),
                    diagnostics: Vec::new(),
                },
            )
        } else {
            (
                load_settings_file(&paths.settings_file, &registry),
                load_model_cache_file(&paths.models_cache_file),
                load_journal(&paths),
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
        let mut sessions = SessionIndex::new();
        for session in loaded_journal.sessions {
            sessions.restore(session);
        }
        let workspaces = loaded_journal
            .state
            .workspaces
            .into_iter()
            .map(|workspace| (workspace.path.clone(), workspace))
            .collect();
        let idempotency = loaded_journal.idempotency;
        let children = loaded_journal
            .state
            .children
            .into_iter()
            .map(|record| ((record.harness.clone(), record.directory.clone()), record))
            .collect();
        let diagnostics = loaded_journal.diagnostics;
        let runs = loaded_journal
            .runs
            .into_iter()
            .map(|(run, record)| {
                // A record written before prompt stripping existed can still
                // carry its accepted/terminal prompt; drop it in memory too so
                // the next save compacts it and startup RAM stays small.
                let mut record = record;
                strip_consumed_prompt(&mut record);
                let watch = watch::channel(record.clone()).0;
                let cancel_requested = record.cancel_requested;
                let awaiting_turn_start =
                    record.session.is_some() && !record.session_created_by_run && !record.accepted;
                (
                    run,
                    RunEntry {
                        record,
                        watch,
                        task: None,
                        turn: TurnTracker::default(),
                        send_abort: Arc::new(AtomicBool::new(cancel_requested)),
                        prompt_sending: false,
                        prompt_taken: Arc::new(AtomicBool::new(false)),
                        awaiting_turn_start,
                        interrupt_error: None,
                        idle_seen: false,
                        interrupt_issued: false,
                        suppress_next_busy_interrupt: false,
                        settling: false,
                        held_waiting: false,
                    },
                )
            })
            .collect();
        let host = HarnessHost::new(registry.clone());
        let journal = JournalWriter::start(config.paths.clone(), config.journal_faults.clone());
        let service = Self {
            shared: Arc::new(ServiceShared {
                registry,
                config,
                host: Mutex::new(host),
                lifecycle: tokio::sync::RwLock::new(()),
                start_flights: Mutex::new(HashMap::new()),
                storage: tokio::sync::Mutex::new(()),
                journal_gate: tokio::sync::Mutex::new(()),
                journal,
                mcp_taken_down: Mutex::new(BTreeMap::new()),
                recovery: tokio::sync::Mutex::new(()),
                closing: watch::channel(false).0,
                idle: Mutex::new(BTreeMap::new()),
                run_activity: Mutex::new(BTreeMap::new()),
                state: Mutex::new(ServiceState {
                    sessions,
                    subscribers: Vec::new(),
                    instances: BTreeMap::new(),
                    pending: BTreeSet::new(),
                    runs,
                    retired_sessions: BTreeSet::new(),
                    unconfirmed_busy_sessions: BTreeSet::new(),
                    asks: BTreeMap::new(),
                    auto_allow_policy,
                    auto_allow_clock,
                    settings,
                    model_cache,
                    workspaces,
                    idempotency,
                    children,
                    diagnostics,
                    auth_pending: BTreeMap::new(),
                    recovery_prompts: BTreeSet::new(),
                    phase: ServicePhase::Open,
                }),
            }),
        };
        service.spawn_idle_sweeper();
        service
    }

    /// Start the runtime-owned periodic idle sweep when a Tokio runtime is
    /// available. The task holds only a weak reference so dropping the last
    /// service handle ends it; shutdown flips `phase` and the pass returns
    /// `Shutdown` without touching adapters the shutdown path is stopping.
    fn spawn_idle_sweeper(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&self.shared);
        handle.spawn(async move {
            let start = tokio::time::Instant::now() + IDLE_SWEEP_INTERVAL;
            let mut ticker = tokio::time::interval_at(start, IDLE_SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(shared) = weak.upgrade() else {
                    break;
                };
                let service = RuntimeService { shared };
                match service.sweep_idle_instances(Instant::now()).await {
                    Ok(_) => {}
                    Err(ServiceError::Shutdown) => break,
                    Err(error) => tracing::warn!("idle harness sweep failed: {error}"),
                }
            }
        });
    }

    /// Record that a running instance was just started or used. Returns false
    /// only when the idle sweep already marked it for stop; the caller must
    /// then go through the start path instead of using its old handle.
    fn mark_instance_activity(&self, key: &InstanceKey, now: Instant) -> bool {
        let mut idle = lock_idle(&self.shared);
        if let Some(entry) = idle.get_mut(key) {
            if entry.stopping {
                return false;
            }
            entry.last_activity = now;
        } else {
            idle.insert(
                key.clone(),
                InstanceIdle {
                    last_activity: now,
                    stopping: false,
                },
            );
        }
        true
    }

    /// Register a freshly started/replaced instance with a zero idle clock.
    fn record_instance_activity(&self, key: &InstanceKey, now: Instant) {
        lock_idle(&self.shared).insert(
            key.clone(),
            InstanceIdle {
                last_activity: now,
                stopping: false,
            },
        );
    }

    fn touch_instance_activity(&self, key: &InstanceKey) {
        let _ = self.mark_instance_activity(key, Instant::now());
    }

    fn forget_instance_activity(&self, key: &InstanceKey) {
        lock_idle(&self.shared).remove(key);
        self.shared
            .run_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(instance, _), _| instance != key);
    }

    /// Atomically check the idle window and, when due, mark the instance as
    /// stopping so no new caller can acquire its handle while stop retires it.
    fn begin_idle_stop(&self, key: &InstanceKey, now: Instant, idle_after: Duration) -> bool {
        let mut idle = lock_idle(&self.shared);
        let Some(entry) = idle.get_mut(key) else {
            return false;
        };
        if entry.stopping || now.saturating_duration_since(entry.last_activity) < idle_after {
            return false;
        }
        entry.stopping = true;
        true
    }

    /// A failed idle stop leaves the adapter tracked for a later retry; keep
    /// it out of the idle window until a full fresh period has passed.
    fn cancel_idle_stop(&self, key: &InstanceKey, now: Instant) {
        let mut idle = lock_idle(&self.shared);
        if let Some(entry) = idle.get_mut(key) {
            entry.stopping = false;
            entry.last_activity = now;
        }
    }

    /// Deterministic probe seam: move one tracked instance's idle clock to
    /// `at` without touching its adapter. Does nothing (returns false) for an
    /// instance that is not running or is already being stopped. Used by the
    /// idle probes to age an instance without sleeping real minutes, then
    /// prove passive events cannot silently refresh that aged clock.
    #[doc(hidden)]
    pub fn debug_set_instance_activity_at(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        at: Instant,
    ) -> bool {
        let Ok(key) = self.resolve_key(harness, directory, false) else {
            return false;
        };
        let running = lock_state(&self.shared).instances.contains_key(&key);
        running && self.mark_instance_activity(&key, at)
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
        publish_updates_only(&mut state, updates);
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
        let _lifecycle = self.shared.lifecycle.write().await;
        let _storage = self.shared.storage.lock().await;
        if self.is_shutdown() {
            return Err(ServiceError::Shutdown);
        }
        let normalized = normalize_settings(candidate, &self.shared.registry)
            .map_err(|message| ServiceError::Invalid(format!("settings: {message}")))?;
        let path = self.shared.config.paths.settings_file.clone();
        let to_save = normalized.clone();
        tokio::task::spawn_blocking(move || save_settings_file(&path, &to_save))
            .await
            .map_err(|error| {
                ServiceError::Unavailable(format!("settings save task failed: {error}"))
            })?
            .map_err(ServiceError::Unavailable)?;
        self.transact(|state, updates| {
            let policy = AutoAllowPolicy::from_settings(&normalized);
            state.settings = normalized.clone();
            apply_auto_allow_policy(state, policy, updates);
            Ok(())
        })
        .await?;
        Ok(normalized)
    }

    /// Evaluate the idle-stop policy once against `now`. Returns how many
    /// workspace servers this pass stopped. The runtime's own 60-second task
    /// calls it with `Instant::now()`; the explicit instant lets probes decide
    /// expiry deterministically without waiting real minutes.
    ///
    /// The policy is [`AppSettings::server_idle_stop_minutes`]:
    /// - zero (or negative, which settings validation rejects) disables it;
    /// - only workspace-scoped, managed harnesses are candidates, so the
    ///   shared app-wide server and an attached external service are never
    ///   stopped by idle time;
    /// - an instance is busy while any nonterminal run targets it, any
    ///   permission/question ask on it is pending, or any indexed session it
    ///   serves is still reported running. A busy pass advances its idle
    ///   clock to `now`, so the configured window starts when the work ends;
    /// - a due instance is stopped through the same lifecycle path as
    ///   [`Self::stop_harness`]: the adapter stops its managed child, the
    ///   instance leaves the host, `HarnessStopped` is announced, and status
    ///   stops reporting it connected. A later request starts a fresh one via
    ///   the ordinary ensure/start path.
    pub async fn sweep_idle_instances(&self, now: Instant) -> Result<usize, ServiceError> {
        let _lifecycle = self.shared.lifecycle.write().await;
        let (idle_minutes, keys) = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let idle_minutes = state.settings.server_idle_stop_minutes;
            if idle_minutes <= 0 {
                return Ok(0);
            }
            let keys: Vec<InstanceKey> = state
                .instances
                .keys()
                .filter(|key| {
                    key.1.is_some()
                        && self.shared.registry.get(&key.0).is_some_and(|descriptor| {
                            descriptor.scope == InstanceScope::Workspace
                                && descriptor.connection == ConnectionKind::Managed
                        })
                })
                .cloned()
                .collect();
            (idle_minutes, keys)
        };
        let idle_after = Duration::from_secs(idle_minutes as u64 * 60);
        let mut stopped = 0;
        for key in keys {
            let busy = {
                let state = lock_state(&self.shared);
                state.runs.values().any(|entry| {
                    !entry.record.is_terminal() && run_on_instance(&entry.record, &key)
                }) || state
                    .asks
                    .values()
                    .any(|entry| ask_on_instance(&entry.record, &key))
                    || state.sessions.list().into_iter().any(|session| {
                        session.running
                            && session.harness == key.0
                            && session.directory.as_deref() == key.1.as_deref()
                    })
            };
            if busy {
                // Busy time is not idle time: every pass while work is live
                // moves the window forward, so stopping is only considered
                // after a full configured period with no activity.
                self.mark_instance_activity(&key, now);
                continue;
            }
            if !self.begin_idle_stop(&key, now, idle_after) {
                continue;
            }
            match self.stop_harness_locked(key.clone()).await {
                Ok(()) => {
                    stopped += 1;
                    tracing::info!(
                        harness = %key.0,
                        workspace = ?key.1,
                        idle_minutes,
                        "stopped idle workspace harness"
                    );
                }
                Err(error) => {
                    // The failed stop kept the instance tracked. Clear the
                    // stopping marker and start a fresh window before retry.
                    self.cancel_idle_stop(&key, Instant::now());
                    tracing::warn!(
                        harness = %key.0,
                        workspace = ?key.1,
                        "idle harness stop failed; will retry after another idle window: {error}"
                    );
                }
            }
        }
        Ok(stopped)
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
        let _lifecycle = self.shared.lifecycle.write().await;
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
        let _lifecycle = self.shared.lifecycle.write().await;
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
            let key = running_key.unwrap_or((id, None));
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
            let handle = {
                let state = lock_state(&self.shared);
                state
                    .instances
                    .get(&key)
                    .map(|entry| Arc::clone(&entry.handle))
            };
            let Some(handle) = handle else {
                continue;
            };
            // A tracked adapter whose managed child already exited is not a
            // connected workspace: drop it from the status view immediately,
            // before a later start/send retires and replaces it. This read is
            // deliberately non-blocking: a slow model/session call must not
            // make every status snapshot time out.
            if try_dead_instance_health(&handle).is_some() {
                continue;
            }
            metadata.push(self.metadata_for_key(&key).await?);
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
        let tracked = lock_state(&self.shared)
            .instances
            .get(&key)
            .map(|entry| Arc::clone(&entry.handle));
        let metadata = self.start_key(key, StartIntent::Launch).await?;
        if let Some(handle) = tracked {
            tokio::task::spawn_blocking(move || lock_harness(&handle).revive())
                .await
                .map_err(|error| task_failure("start", &error))?
                .map_err(ServiceError::from)?;
        }
        Ok(metadata)
    }

    /// Stop one harness instance and remove it from the service. Stopping an
    /// instance that is not running is a no-op. A stop failure leaves the
    /// instance tracked (and its adapter registered with the host) so a later
    /// stop or shutdown retries it; only a successful stop removes the instance
    /// and announces `HarnessStopped`. The adapter's own stop path owns its
    /// managed child or attached connection; this service never spawns or
    /// reaps children itself. If the terminal state of the instance's active
    /// runs cannot be journalled, stop returns `unavailable:` without removing
    /// the instance, aborting its task or calling the adapter stop, so the
    /// run and harness remain consistent and a later stop retries.
    pub async fn stop_harness(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
    ) -> Result<(), ServiceError> {
        let key = self.resolve_key(harness, directory, false)?;
        let _lifecycle = self.shared.lifecycle.write().await;
        self.stop_harness_locked(key).await
    }

    /// Stop one resolved instance while the caller already holds the
    /// lifecycle lock. Shared by the explicit stop above and the idle sweep,
    /// which must keep activity from being re-acquired between its idle
    /// decision and the actual stop.
    async fn stop_harness_locked(&self, key: InstanceKey) -> Result<(), ServiceError> {
        let outcome = RunOutcome::Interrupted {
            error: Some(format!("unavailable: harness {} stopped", key.0)),
        };
        // Journal first: if settling the active runs cannot be persisted, the
        // harness is left running and the caller may retry stop.
        self.transact(|state, updates| {
            settle_active_runs(
                state,
                &outcome,
                |record| run_on_instance(record, &key),
                updates,
            );
            withdraw_asks_for_instance(state, &key, updates);
            clear_running_sessions_for_instance(state, &key, updates);
            Ok(())
        })
        .await?;
        let (entry, run_tasks) = {
            let mut state = lock_state(&self.shared);
            let tasks: Vec<JoinHandle<()>> = state
                .runs
                .values_mut()
                .filter(|entry| entry.record.is_terminal() && run_on_instance(&entry.record, &key))
                .filter_map(|entry| entry.task.take())
                .collect();
            let entry = state.instances.remove(&key);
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
            {
                let mut state = lock_state(&self.shared);
                state.pending.remove(&key);
                state.auth_pending.remove(&key.0);
            }
            self.clear_auth_required(&key.0);
            self.forget_instance_activity(&key);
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
                {
                    let mut state = lock_state(&self.shared);
                    state.pending.remove(&key);
                    state.auth_pending.remove(&key.0);
                }
                self.clear_auth_required(&key.0);
                self.forget_instance_activity(&key);
                let key_for_child = key.clone();
                if let Err(error) = self
                    .transact(move |state, _updates| {
                        state.children.remove(&key_for_child);
                        Ok(())
                    })
                    .await
                {
                    tracing::warn!("managed child cleanup persistence failed: {error}");
                }
                self.shared.emit_lifecycle(LifecycleEvent::HarnessStopped {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                });
                // The adapter can own a private tokio runtime. Dropping the
                // last handle on an async worker panics/aborts that worker, so
                // release the stopped instance on a blocking worker (the Err
                // branch keeps `entry` for reinsertion).
                if let Err(error) = tokio::task::spawn_blocking(move || drop(entry)).await {
                    tracing::warn!("dropping stopped harness handle failed: {error}");
                }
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
            if let Some(health) = self.dead_instance_health(&handle).await {
                return Ok(health);
            }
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
    /// a blocking worker — except `interrupt`, which never cold-starts a
    /// stopped instance (see [`Self::interrupt_session_call`]). The result is
    /// the same typed JSON the harness call vocabulary returns; errors keep
    /// their prefixes. Session creation and listing with runtime ownership go
    /// through [`Self::create_session`] and [`Self::refresh_sessions`]; a raw
    /// call only updates the index when its adapter emits the matching session
    /// event.
    pub async fn call(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        method: &str,
        params: &Value,
    ) -> Result<Value, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let call = Call::parse(method, params, key.1.as_deref()).map_err(ServiceError::Call)?;
        if let Call::Interrupt { session } = &call {
            return self.interrupt_session_call(&key, session).await;
        }
        let intent = if matches!(call, Call::SendPrompt { .. } | Call::RunCommand { .. }) {
            StartIntent::Launch
        } else {
            StartIntent::Attach
        };
        let handle = self.ensure_started(key, intent).await?;
        let result = tokio::task::spawn_blocking(move || {
            let mut instance = lock_harness(&handle);
            call.execute(instance.as_mut())
        })
        .await
        .map_err(|error| task_failure("call", &error))?;
        result.map_err(ServiceError::Call)
    }

    /// Direct session interrupt through `harness interrupt` (the GUI Stop
    /// fallback when no cancelable durable run is mapped).
    ///
    /// Unlike ordinary harness calls it never cold-starts a stopped instance:
    /// an absent/stopped instance means there is no tracked server process to
    /// abort, and starting a fresh empty server only hides the stale row. On
    /// success (or when nothing is running) it releases the quarantine and the
    /// session's `running` row so a later follow-up is not rejected forever.
    async fn interrupt_session_call(
        &self,
        key: &InstanceKey,
        session: &SessionId,
    ) -> Result<Value, ServiceError> {
        let handle = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            state
                .instances
                .get(key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        if let Some(handle) = handle {
            let wait = self
                .shared
                .config
                .cancel_settle_timeout
                .min(Duration::from_secs(5))
                .max(Duration::from_millis(1));
            let valid = Arc::new(AtomicBool::new(true));
            match tokio::time::timeout(
                wait,
                self.interrupt_session(&handle, session, Arc::clone(&valid)),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(
                        "session interrupt for {session} failed: {}",
                        ServiceError::from(error.clone())
                    );
                    return Err(ServiceError::from(error));
                }
                Err(_) => {
                    valid.store(false, Ordering::SeqCst);
                    return Err(ServiceError::from(HarnessError::Unavailable(format!(
                        "harness interrupt did not answer within {} ms",
                        wait.as_millis()
                    ))));
                }
            }
        }
        let key_owned = key.clone();
        let session_owned = session.clone();
        self.transact(move |state, updates| {
            state
                .unconfirmed_busy_sessions
                .remove(&(key_owned.0.clone(), session_owned.clone()));
            if let Some(event) = state.sessions.record_event(
                &key_owned.0,
                key_owned.1.as_deref(),
                &HarnessEvent::SessionStatus {
                    session: session_owned,
                    state: SessionState::Idle,
                },
            ) {
                updates.event(RuntimeEvent::Session(event));
            }
            Ok(())
        })
        .await?;
        Ok(json!({"ok": true}))
    }

    /// Connect or disconnect a workspace's configured MCP servers as one
    /// batch on its harness instance.
    ///
    /// Uses the adapter's own `mcp_servers` / `connect_mcp` / `disconnect_mcp`
    /// surface (the same operations the composer's MCP toggle drives), so a
    /// client can run one step with MCP off and turn it back
    /// on afterwards without touching configuration files. For an adapter
    /// that does not manage MCP at runtime, `mcp_servers`
    /// answers `Unsupported` and nothing is toggled.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] when the harness cannot start, does not expose runtime
    /// MCP management, or fails to list, disconnect or connect its servers.
    pub async fn set_mcp_enabled(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        enabled: bool,
    ) -> Result<McpSetReport, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let handle = self.ensure_started_key(key).await?;
        let location = directory.map(Path::to_path_buf);
        let scope = (harness.clone(), location.clone());
        let shared = Arc::clone(&self.shared);
        let report = tokio::task::spawn_blocking(move || {
            let mut instance = lock_harness(&handle);
            // The adapter's lock already makes two switches of one folder take
            // turns, so the records are only locked to be read and written.
            let records = || {
                shared
                    .mcp_taken_down
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
            let taken_down = records().get(&scope).cloned();
            let report = set_mcp_on_instance(
                instance.as_mut(),
                location.as_deref(),
                enabled,
                taken_down.as_ref(),
            )?;
            if enabled {
                records().remove(&scope);
            } else if !report.changed.is_empty() {
                records()
                    .entry(scope)
                    .or_default()
                    .extend(report.changed.iter().cloned());
            }
            Ok::<_, HarnessError>(report)
        })
        .await
        .map_err(|error| task_failure("mcp_set", &error))?;
        report.map_err(ServiceError::from)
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
        let handle = self
            .ensure_started(key.clone(), StartIntent::Launch)
            .await?;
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
        self.transact(|state, updates| {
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
                updates.event(RuntimeEvent::Session(event));
            }
            Ok(record)
        })
        .await
    }

    /// Fork one session through the adapter and record the fork in the
    /// session index with the inherited ownership. The harness starts on
    /// demand; an unmanaged parent forks as unmanaged, while a runtime or
    /// external parent's owned fork keeps that owner (an existing record for
    /// the same id is never downgraded).
    pub async fn fork_session_with_ownership(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
        before: Option<&str>,
        ownership: SessionOwnership,
    ) -> Result<SessionRecord, ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        let handle = self.ensure_started_key(key.clone()).await?;
        let parent = session.clone();
        let before = before.map(str::to_string);
        let summary = tokio::task::spawn_blocking(move || {
            lock_harness(&handle).fork_session(&parent, before.as_deref())
        })
        .await
        .map_err(|error| task_failure("fork session", &error))?
        .map_err(ServiceError::from)?;
        let forked = summary.id.clone();
        let record_directory = summary.directory.clone().or_else(|| key.1.clone());
        self.transact(|state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if state
                .retired_sessions
                .contains(&(key.0.clone(), forked.clone()))
            {
                return Err(ServiceError::Invalid(format!(
                    "session {forked} was retired and cannot be recreated"
                )));
            }
            if ownership == SessionOwnership::Runtime
                && let Some(existing) = state.sessions.get(&key.0, &forked)
                && existing.ownership == SessionOwnership::External
            {
                return Ok(existing.clone());
            }
            let event = state
                .sessions
                .record_created(&key.0, summary, record_directory, ownership);
            let record = state
                .sessions
                .get(&key.0, &forked)
                .cloned()
                .ok_or_else(|| {
                    ServiceError::from(HarnessError::Failed(format!(
                        "session {forked} was not recorded"
                    )))
                })?;
            if let Some(event) = event {
                updates.event(RuntimeEvent::Session(event));
            }
            Ok(record)
        })
        .await
    }

    /// Rename a session through the adapter and update the session index/title
    /// in one typed runtime path. Hidden (background/tombstoned) sessions are
    /// not addressable through this visible-session mutation.
    pub async fn rename_session(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
        title: &str,
    ) -> Result<SessionRecord, ServiceError> {
        if title.trim().is_empty() {
            return Err(ServiceError::Invalid("title is required".into()));
        }
        let key = self.resolve_key(harness, directory, true)?;
        if self.is_session_hidden(&key.0, session) {
            return Err(ServiceError::UnknownSession {
                harness: key.0,
                session: session.clone(),
            });
        }
        let handle = self.ensure_started_key(key.clone()).await?;
        let session_for_adapter = session.clone();
        let title_for_adapter = title.to_string();
        tokio::task::spawn_blocking(move || {
            lock_harness(&handle).rename_session(&session_for_adapter, &title_for_adapter)
        })
        .await
        .map_err(|error| task_failure("rename session", &error))?
        .map_err(ServiceError::from)?;
        let title = title.to_string();
        self.transact(move |state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if hidden_session_contains(state, &key.0, session) {
                return Err(ServiceError::UnknownSession {
                    harness: key.0.clone(),
                    session: session.clone(),
                });
            }
            let event = state.sessions.record_event(
                &key.0,
                key.1.as_deref(),
                &HarnessEvent::SessionChanged {
                    session: session.clone(),
                    title: Some(title),
                    parent: None,
                    agent: None,
                },
            );
            if let Some(event) = event {
                updates.event(RuntimeEvent::Session(event));
            }
            state.sessions.get(&key.0, session).cloned().ok_or_else(|| {
                ServiceError::UnknownSession {
                    harness: key.0.clone(),
                    session: session.clone(),
                }
            })
        })
        .await
    }

    /// Delete a session through the adapter and remove/retire it from the
    /// visible index. The tombstone prevents late harness events or refreshes
    /// from resurrecting it, matching background retirement's visibility rule.
    pub async fn delete_session(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
    ) -> Result<(), ServiceError> {
        let key = self.resolve_key(harness, directory, true)?;
        if self.is_session_hidden(&key.0, session) {
            return Err(ServiceError::UnknownSession {
                harness: key.0,
                session: session.clone(),
            });
        }
        let handle = self.ensure_started_key(key.clone()).await?;
        let session_for_adapter = session.clone();
        tokio::task::spawn_blocking(move || {
            lock_harness(&handle).delete_session(&session_for_adapter)
        })
        .await
        .map_err(|error| task_failure("delete session", &error))?
        .map_err(ServiceError::from)?;
        self.transact(move |state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if hidden_session_contains(state, &key.0, session) {
                return Err(ServiceError::UnknownSession {
                    harness: key.0.clone(),
                    session: session.clone(),
                });
            }
            if let Some(event) = tombstone_session(state, &key.0, session) {
                updates.event(RuntimeEvent::Session(event));
            }
            Ok(())
        })
        .await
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
        self.transact(|state, updates| {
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
                updates.event(RuntimeEvent::Session(event));
            }
            Ok(record)
        })
        .await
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

    /// Every hidden session for this service lifetime: retired tombstones and
    /// sessions created by active background runs. The T12 door filters raw
    /// harness events and status/session listings with this projection.
    pub async fn hidden_sessions(&self) -> Result<Vec<(HarnessId, SessionId)>, ServiceError> {
        let state = lock_state(&self.shared);
        Ok(hidden_sessions(&state).into_iter().collect())
    }

    /// The hidden-session predicate for one harness/session pair.
    pub fn is_session_hidden(&self, harness: &HarnessId, session: &SessionId) -> bool {
        let state = lock_state(&self.shared);
        hidden_session_contains(&state, harness, session)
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
        let idempotency_key = match &request.idempotency_key {
            Some(key) => {
                validate_idempotency_key(key).map_err(|message| {
                    ServiceError::Invalid(format!("idempotency key: {message}"))
                })?;
                Some(key.clone())
            }
            None => None,
        };
        {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if let Some(key) = &idempotency_key
                && let Some(run) = state.idempotency.get(key)
            {
                return state
                    .runs
                    .get(run)
                    .map(|entry| entry.record.clone())
                    .ok_or_else(|| {
                        ServiceError::Unavailable(format!(
                            "idempotency key maps to missing run {run}"
                        ))
                    });
            }
        }
        let key = self.resolve_key(&request.harness, request.directory.as_deref(), true)?;
        // A new prompt is activity for an already-running target. When the
        // idle sweep has already committed to stopping that instance, wait
        // for the stop under the lifecycle lock before recording the run:
        // creating it while stop holds the lifecycle lock would let stop's
        // settlement interrupt the brand-new run, instead of drive_run
        // starting one fresh server for it.
        if lock_state(&self.shared).instances.contains_key(&key)
            && !self.mark_instance_activity(&key, Instant::now())
        {
            let _lifecycle = self.shared.lifecycle.write().await;
            let _ = self.mark_instance_activity(&key, Instant::now());
        }
        let background = request.background || request.prompt.background;
        let mut prompt = request.prompt.clone();
        prompt.background = background;
        let fingerprint = prompt_fingerprint(&prompt);
        let run_id = next_run_id();
        let harness = request.harness.clone();
        let request_directory = request.directory.clone();
        let request_session = request.session.clone();
        let new_session_input = request.new_session.clone();
        let awaiting_turn_start = request_session.is_some();
        let outcome = self
            .transact(|state, updates| {
                if state.phase != ServicePhase::Open {
                    return Err(ServiceError::Shutdown);
                }
                if let Some(key) = &idempotency_key
                    && let Some(run) = state.idempotency.get(key)
                {
                    return state
                        .runs
                        .get(run)
                        .map(|entry| SubmitOutcome::Existing(entry.record.clone()))
                        .ok_or_else(|| {
                            ServiceError::Unavailable(format!(
                                "idempotency key maps to missing run {run}"
                            ))
                        });
                }
                let mut workspace_directory = request_directory.clone().or_else(|| key.1.clone());
                if let Some(session) = &request_session {
                    // A late Busy frame from a cancelled turn can re-mark the
                    // session running after its only run settled. Heal rows
                    // referenced only by terminal runs before deciding the
                    // session is busy, so a steered follow-up is accepted.
                    clear_orphaned_running_sessions(state, updates);
                    let Some(existing) = state.sessions.get(&harness, session).cloned() else {
                        return Err(ServiceError::UnknownSession {
                            harness: harness.clone(),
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
                            && !entry.settling
                            && entry.record.harness == harness
                            && entry.record.session.as_ref() == Some(session)
                    });
                    if existing.running
                        || active_run
                        || state
                            .unconfirmed_busy_sessions
                            .contains(&(harness.clone(), session.clone()))
                    {
                        return Err(ServiceError::SessionBusy {
                            harness: harness.clone(),
                            session: session.clone(),
                        });
                    }
                    if existing.ownership == SessionOwnership::Unmanaged
                        && let Some(event) = state.sessions.set_ownership(
                            &harness,
                            session,
                            SessionOwnership::Runtime,
                        )
                    {
                        updates.event(RuntimeEvent::Session(event));
                    }
                    if workspace_directory.is_none() {
                        workspace_directory = existing.directory.clone();
                    }
                }
                let mut new_session = new_session_input.clone();
                if new_session.directory.is_none() {
                    new_session.directory = workspace_directory.clone();
                }
                if new_session.choice == ModelChoice::default() {
                    new_session.choice = prompt.choice.clone();
                }
                let now = now_ms();
                let model = prompt.choice.model.clone();
                let variant = prompt.choice.variant.clone();
                let agent = prompt.choice.agent.clone();
                let record = RunRecord {
                    id: run_id.clone(),
                    state: RunState::Queued,
                    owner: RunOwnership::Runtime,
                    harness: harness.clone(),
                    model,
                    variant,
                    agent,
                    directory: workspace_directory.clone(),
                    session: request_session.clone(),
                    session_ownership: Some(SessionOwnership::Runtime),
                    new_session: new_session.clone(),
                    prompt: prompt.clone(),
                    prompt_fingerprint: fingerprint.clone(),
                    idempotency_key: idempotency_key.clone(),
                    recovery_attempts: 0,
                    last_progress: None,
                    accepted: false,
                    sent: false,
                    session_created_by_run: false,
                    background,
                    cancel_requested: false,
                    result: None,
                    error: None,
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
                        prompt_sending: false,
                        prompt_taken: Arc::new(AtomicBool::new(false)),
                        awaiting_turn_start,
                        interrupt_error: None,
                        idle_seen: false,
                        interrupt_issued: false,
                        suppress_next_busy_interrupt: false,
                        settling: false,
                        held_waiting: false,
                    },
                );
                if let Some(key) = &idempotency_key {
                    state.idempotency.insert(key.clone(), run_id.clone());
                }
                updates.event(RuntimeEvent::Run(RunEvent::Submitted(record.clone())));
                let plan = RunPlan {
                    harness: harness.clone(),
                    key: key.clone(),
                    directory: workspace_directory,
                    session: request_session.clone(),
                    new_session,
                    prompt: prompt.clone(),
                    background,
                };
                Ok(SubmitOutcome::New { record, plan })
            })
            .await?;
        match outcome {
            SubmitOutcome::Existing(record) => Ok(record),
            SubmitOutcome::New { record, plan } => {
                // A new durable run is activity even before drive_run reaches
                // the adapter; while it is nonterminal the sweep also treats
                // the instance as busy.
                self.touch_instance_activity(&plan.key);
                let service = self.clone();
                let task_run = record.id.clone();
                let task = tokio::spawn(async move {
                    service.drive_run(task_run, plan).await;
                });
                {
                    let mut state = lock_state(&self.shared);
                    if let Some(entry) = state.runs.get_mut(&record.id) {
                        entry.task = Some(task);
                    }
                }
                Ok(record)
            }
        }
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

    /// The run recorded for a client idempotency key, if any.
    pub async fn find_run_by_idempotency(
        &self,
        key: &str,
    ) -> Result<Option<RunRecord>, ServiceError> {
        let state = lock_state(&self.shared);
        let Some(run) = state.idempotency.get(key) else {
            return Ok(None);
        };
        state
            .runs
            .get(run)
            .map(|entry| Some(entry.record.clone()))
            .ok_or_else(|| {
                ServiceError::Unavailable(format!("idempotency key maps to missing run {run}"))
            })
    }

    /// The normalized workspace folders used by durable sessions and runs,
    /// ordered by path.
    pub async fn workspaces(&self) -> Result<Vec<WorkspaceRecord>, ServiceError> {
        let state = lock_state(&self.shared);
        Ok(workspace_snapshot(&state, &[]))
    }

    /// Read-only diagnostics for unsupported/corrupt/newer state documents
    /// and inconsistent indexes found during load. The T14 doctor surface
    /// consumes these; they never rewrite the files they name.
    pub async fn diagnostics(&self) -> Result<Vec<RuntimeDiagnostic>, ServiceError> {
        Ok(lock_state(&self.shared).diagnostics.clone())
    }

    /// Wait until a run reaches a terminal state and return its record, or
    /// wake with the current **nonterminal** record when a clean shutdown
    /// begins. A clean stop preserves active runs for the next start's
    /// recovery, so it never fabricates a terminal state just to wake a
    /// waiter; callers must inspect [`RunRecord::is_terminal`] and keep the
    /// recovered run's durable state intact.
    pub async fn wait_run(&self, run: &RunId) -> Result<RunRecord, ServiceError> {
        let mut watch = {
            let state = lock_state(&self.shared);
            state
                .runs
                .get(run)
                .map(|entry| entry.watch.subscribe())
                .ok_or_else(|| ServiceError::UnknownRun(run.clone()))?
        };
        let mut closing = self.shared.closing.subscribe();
        loop {
            let record = watch.borrow_and_update().clone();
            if record.is_terminal() {
                return Ok(record);
            }
            if *closing.borrow() || self.is_shutdown() {
                return Ok(record);
            }
            tokio::select! {
                changed = watch.changed() => {
                    if changed.is_err() {
                        return Ok(watch.borrow().clone());
                    }
                }
                changed = closing.changed() => {
                    if changed.is_err() {
                        return Ok(watch.borrow().clone());
                    }
                }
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
    /// the turn actually stops (`Idle`, a session error, or an explicit
    /// `stop_harness`); only then does it settle `cancelled` (with an
    /// interrupt failure recorded if one occurred). A clean `shutdown`
    /// preserves the run and its `cancel_requested` intent nonterminal for
    /// the next start's recovery. When a `Waiting` run already saw `Idle` while
    /// its asks were pending, cancelling settles it `Cancelled` immediately
    /// (still through the background-retirement path when applicable) and
    /// reconciles the run so `wait_run` returns. Waiters use
    /// [`Self::wait_run`], which returns a terminal record or the preserved
    /// nonterminal record when a clean stop wakes it.
    pub async fn cancel_run(&self, run: &RunId) -> Result<RunRecord, ServiceError> {
        #[allow(clippy::large_enum_variant)]
        enum Decision {
            Return(RunRecord),
            /// The prompt was never sent: latch cancel and settle immediately
            /// instead of waiting for a slow harness start / session creation
            /// to notice the flag.
            SettleUnsent,
            Interrupt {
                handle: Option<HarnessHandle>,
                session: SessionId,
            },
        }
        let decision = self
            .transact(|state, _updates| {
                let Some(entry) = state.runs.get(run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(Decision::Return(entry.record.clone()));
                }
                if entry.settling {
                    // Settlement is already underway; report the current
                    // record instead of holding the door open on its progress.
                    return Ok(Decision::Return(entry.record.clone()));
                }
                if entry.record.cancel_requested {
                    // A repeated cancel re-asserts the interrupt intent. An
                    // explicit repeated Stop after a failed abort also retries
                    // the interrupt now instead of waiting out the fallback
                    // timeout with `interrupt_issued` latched.
                    let sent = entry.record.sent
                        && !entry.prompt_sending
                        && entry.record.session.is_some()
                        && (!entry.interrupt_issued || entry.interrupt_error.is_some());
                    if sent {
                        let harness = entry.record.harness.clone();
                        let directory = entry.record.directory.clone();
                        let session = entry.record.session.clone().expect("session checked");
                        let key =
                            instance_key_for(&self.shared.registry, &harness, directory.as_deref());
                        let handle = state
                            .instances
                            .get(&key)
                            .map(|entry| Arc::clone(&entry.handle));
                        let entry = state.runs.get_mut(run).expect("run was looked up");
                        entry.interrupt_issued = true;
                        entry.suppress_next_busy_interrupt = false;
                        return Ok(Decision::Interrupt { handle, session });
                    }
                    let record = entry.record.clone();
                    state
                        .runs
                        .get_mut(run)
                        .expect("run was looked up")
                        .suppress_next_busy_interrupt = false;
                    return Ok(Decision::Return(record));
                }
                let harness = entry.record.harness.clone();
                let directory = entry.record.directory.clone();
                let session = entry.record.session.clone();
                let interrupt_now = entry.record.sent
                    && !entry.prompt_sending
                    && session.is_some()
                    && !entry.interrupt_issued;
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
                let mut candidate = entry.record.clone();
                candidate.cancel_requested = true;
                candidate.updated_ms = now_ms();
                let prompt_sending = entry.prompt_sending;
                let entry = state.runs.get_mut(run).expect("run was looked up");
                entry.record = candidate.clone();
                entry.send_abort.store(true, Ordering::SeqCst);
                if interrupt_now {
                    entry.interrupt_issued = true;
                }
                if interrupt_now {
                    Ok(Decision::Interrupt {
                        handle,
                        session: session.expect("the session was checked"),
                    })
                } else if !candidate.sent && !prompt_sending {
                    // Nothing reached the adapter yet. Settling here keeps
                    // Stop responsive during a cold harness start or session
                    // creation; a concurrent drive_run sees the terminal run
                    // at its next commit and never sends the prompt.
                    Ok(Decision::SettleUnsent)
                } else {
                    Ok(Decision::Return(candidate))
                }
            })
            .await?;
        tracing::info!("cancel requested for run {run}");
        match decision {
            Decision::SettleUnsent => {
                let _ = self
                    .settle_run(run, RunOutcome::Cancelled { error: None }, true)
                    .await?;
                self.reconcile_asks_now().await?;
                self.get_run(run).await
            }
            Decision::Return(_record) => {
                self.reconcile_asks_now().await?;
                self.get_run(run).await
            }
            Decision::Interrupt { handle, session } => {
                if let Some(handle) = handle {
                    // Never hold the cancel answer on the adapter interrupt:
                    // a harness RPC can take longer than the client call
                    // timeout, and waiting makes Stop tear the GUI connection
                    // down instead of just stopping the turn. The intent is
                    // already recorded; the worker issues it and records any
                    // failure before the run settles.
                    let service = self.clone();
                    let run_for_task = run.clone();
                    tokio::spawn(async move {
                        service
                            .cancel_worker(&run_for_task, &handle, &session)
                            .await;
                    });
                } else {
                    // The instance is gone, so no interrupt can reach the
                    // session; the cancelled run must not wait forever for an
                    // event from an adapter that is no longer tracked.
                    let _ = self
                        .settle_probed_run(
                            run,
                            RunOutcome::Cancelled {
                                error: Some(
                                    "harness instance is no longer running; cancel settled without an interrupt"
                                        .into(),
                                ),
                            },
                        )
                        .await;
                }
                self.reconcile_asks_now().await?;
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
        if !terminal.is_terminal() {
            // `wait_run` only returns a nonterminal record when a clean stop
            // woke it. The run remains preserved/recoverable; the convenience
            // API reports the typed shutdown result rather than a fake outcome.
            return Err(ServiceError::Shutdown);
        }
        match terminal.state {
            RunState::Completed => Ok(terminal.result.clone().unwrap_or_default()),
            state => Err(ServiceError::RunTerminated {
                run: terminal.id,
                state,
                error: terminal.error,
            }),
        }
    }

    /// Clear durable `running` session rows whose session is referenced by
    /// runs but has no nonterminal, nonsettling run left. Rows with no
    /// referencing run are harness-reported busy/subagent state and stay
    /// untouched. The GUI calls this after attaching so a stale spinner from
    /// an older host lifetime is repaired without waiting for a restart.
    pub async fn heal_orphaned_running_sessions(&self) -> Result<(), ServiceError> {
        self.transact(|state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            clear_orphaned_running_sessions(state, updates);
            Ok(())
        })
        .await
    }

    /// Explicit recovery entry point for the host (T14 calls this after a
    /// fresh runtime load). It reconciles every eligible durable nonterminal
    /// runtime-owned run through the adapter's turn observation capability:
    /// completed results settle, active turns reattach, waiting asks are
    /// restored, idle recorded turns get one bounded continuation, never-
    /// accepted prompts are resubmitted at most once, and missing/indeterminate
    /// turns become explicit interrupted/failed outcomes. No prompt is ever
    /// sent from this call when the turn already completed or is still active.
    pub async fn recover(&self) -> Result<RecoveryReport, ServiceError> {
        let _recovery = self.shared.recovery.lock().await;
        self.transact(|state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            clear_orphaned_running_sessions(state, updates);
            Ok(())
        })
        .await?;
        // Retention runs after the orphaned-running-row repair so a terminal
        // run that still references a stale session row heals it first.
        if let Err(error) = self.prune_terminal_runs().await {
            tracing::warn!("terminal run retention failed: {error}");
        }
        let candidates: Vec<RunRecord> = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let mut runs: Vec<RunRecord> = state
                .runs
                .values()
                .filter(|entry| !entry.record.is_terminal())
                .map(|entry| entry.record.clone())
                .collect();
            runs.sort_by(|left, right| {
                left.created_ms
                    .cmp(&right.created_ms)
                    .then_with(|| left.id.cmp(&right.id))
            });
            runs
        };
        let mut report = RecoveryReport::default();
        for candidate in candidates {
            let run_id = candidate.id.clone();
            let record = match self.get_run(&run_id).await {
                Ok(record) => record,
                Err(_) => continue,
            };
            if record.is_terminal() {
                continue;
            }
            let eligible = {
                let state = lock_state(&self.shared);
                recovery_eligible(&state, &record)
            };
            if !eligible {
                report.runs.push(RecoveryOutcome::Skipped {
                    run: run_id,
                    reason: "run or session is not runtime-owned".into(),
                });
                continue;
            }
            match self.recover_run(record).await {
                Ok(outcome) => report.runs.push(outcome),
                Err(error) => report.runs.push(RecoveryOutcome::Blocked {
                    run: run_id,
                    reason: error.to_string(),
                }),
            }
        }
        // One-time startup maintenance for files written before the storage
        // diet: compact consumed run records and drop the retired run index
        // and idempotency keys from runtime.json. Loading stayed read-only.
        if let Err(error) = self.compact_consumed_run_files().await {
            tracing::warn!("run record compaction failed: {error}");
        }
        if let Err(error) = self.compact_legacy_runtime_state().await {
            tracing::warn!("runtime state legacy-key cleanup failed: {error}");
        }
        Ok(report)
    }

    /// Rewrite accepted/terminal run files that predate the compact format:
    /// one-line JSON with the prompt body trimmed and `prompt_stripped` set.
    /// Already-compact files and unsupported/corrupt ones are left alone.
    async fn compact_consumed_run_files(&self) -> Result<usize, ServiceError> {
        let _gate = self.shared.journal_gate.lock().await;
        let paths = self.shared.config.paths.clone();
        let records: Vec<RunRecord> = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            state
                .runs
                .values()
                .filter(|entry| entry.record.accepted || entry.record.state.is_terminal())
                .map(|entry| entry.record.clone())
                .collect()
        };
        if records.is_empty() {
            return Ok(0);
        }
        let rewritten = tokio::task::spawn_blocking(move || {
            let mut rewritten = 0usize;
            for record in records {
                let path = run_file_path(&paths, &record.id);
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let needs = match serde_json::from_str::<Value>(&text) {
                    Ok(value) => {
                        value.get("prompt_stripped").and_then(Value::as_bool) != Some(true)
                            || text.contains('\n')
                    }
                    Err(_) => false,
                };
                if !needs {
                    continue;
                }
                match save_run_file(&paths, &record) {
                    Ok(()) => rewritten += 1,
                    Err(error) => {
                        tracing::warn!("could not compact run record {}: {error}", path.display())
                    }
                }
            }
            rewritten
        })
        .await
        .map_err(|error| {
            ServiceError::Unavailable(format!("run compaction task failed: {error}"))
        })?;
        if rewritten > 0 {
            tracing::info!("compacted {rewritten} consumed run record(s)");
        }
        Ok(rewritten)
    }

    /// Drop the retired derived `runs` and `idempotency` keys from a
    /// current-schema runtime.json once, preserving every other unknown key.
    async fn compact_legacy_runtime_state(&self) -> Result<bool, ServiceError> {
        let _gate = self.shared.journal_gate.lock().await;
        let paths = self.shared.config.paths.clone();
        let (has_retired_keys, current) = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let path = &paths.runtime_state_file;
            let has_retired_keys = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.as_object().cloned())
                .is_some_and(|object| {
                    object.contains_key("runs") || object.contains_key("idempotency")
                });
            (has_retired_keys, staged_runtime_state(&state))
        };
        if !has_retired_keys {
            return Ok(false);
        }
        let result = tokio::task::spawn_blocking(move || save_runtime_state(&paths, &current))
            .await
            .map_err(|error| {
                ServiceError::Unavailable(format!("runtime cleanup task failed: {error}"))
            })?;
        match result {
            Ok(()) => Ok(true),
            Err(error) => Err(ServiceError::Unavailable(error)),
        }
    }

    /// Enforce terminal-run retention on the runs directory and in memory.
    /// Nonterminal runs are never pruned. A run file whose removal fails is
    /// kept in memory (and reported at WARN) so the next start retries it.
    async fn prune_terminal_runs(&self) -> Result<usize, ServiceError> {
        let _gate = self.shared.journal_gate.lock().await;
        let paths = self.shared.config.paths.clone();
        let candidates: Vec<RunId> = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let records: BTreeMap<RunId, RunRecord> = state
                .runs
                .iter()
                .map(|(id, entry)| (id.clone(), entry.record.clone()))
                .collect();
            let live_sessions: BTreeSet<(HarnessId, SessionId)> = state
                .sessions
                .list()
                .iter()
                .map(|session| (session.harness.clone(), session.id.clone()))
                .collect();
            runs_to_prune(&records, &live_sessions, now_ms())
        };
        if candidates.is_empty() {
            return Ok(0);
        }
        let to_delete = candidates.clone();
        let deleted = tokio::task::spawn_blocking(move || {
            let mut removed = Vec::new();
            for run in to_delete {
                let path = run_file_path(&paths, &run);
                match std::fs::remove_file(&path) {
                    Ok(()) => removed.push(run),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => removed.push(run),
                    Err(error) => {
                        tracing::warn!("could not prune run record {}: {error}", path.display());
                    }
                }
            }
            removed
        })
        .await
        .map_err(|error| {
            ServiceError::Unavailable(format!("run retention task failed: {error}"))
        })?;
        if deleted.is_empty() {
            return Ok(0);
        }
        let removed_set: BTreeSet<RunId> = deleted.iter().cloned().collect();
        let mut state = lock_state(&self.shared);
        for run in &deleted {
            state.runs.remove(run);
        }
        state
            .idempotency
            .retain(|_, mapped| !removed_set.contains(mapped));
        tracing::info!("pruned {} terminal run record(s)", deleted.len());
        Ok(deleted.len())
    }

    /// Adopt verified surviving managed children referenced by active
    /// runtime-owned runs. Identity/association are checked here and the
    /// adapter's reattach `start` verifies endpoint/auth/health without
    /// spawning. Verified children are reported so the caller can hand them
    /// to the reaper; every other child record is left for the normal sweep.
    pub async fn adopt_managed_children(&self) -> Result<AdoptionReport, ServiceError> {
        let _adoption = self.shared.recovery.lock().await;
        self.adopt_managed_children_locked().await
    }

    /// Adoption followed by stopping the recorded children it left out and the
    /// existing exact-shape stale sweep for the remainder. Only a host that
    /// owns the instance lock may call this: that lock is what proves the
    /// recorded children's own host is gone. The adopted identities, and any
    /// child of a live instance, are protected.
    pub async fn adopt_and_reap_managed_children(&self) -> Result<AdoptionReport, ServiceError> {
        let recorded = || -> Vec<ManagedChildIdentity> {
            lock_state(&self.shared)
                .children
                .values()
                .map(|record| record.reattach.identity.clone())
                .collect()
        };
        let before = recorded();
        let report = self.adopt_managed_children().await?;
        let kept = recorded();
        let protected = report.adopted_identities();
        let left: Vec<ManagedChildIdentity> = before
            .into_iter()
            .filter(|identity| !kept.contains(identity) && !protected.contains(identity))
            .collect();
        let _ = tokio::task::spawn_blocking(move || {
            crate::recovery::stop_recorded_children(&left);
            crate::recovery::reap_stale_children_after_adoption(&protected);
        })
        .await;
        Ok(report)
    }

    async fn adopt_managed_children_locked(&self) -> Result<AdoptionReport, ServiceError> {
        let (targets, records) = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let mut targets: BTreeSet<InstanceKey> = BTreeSet::new();
            for entry in state.runs.values() {
                if entry.record.is_terminal() || !recovery_eligible(&state, &entry.record) {
                    continue;
                }
                let Some(descriptor) = self.shared.registry.get(&entry.record.harness) else {
                    continue;
                };
                if descriptor.launch.is_none() {
                    continue;
                }
                targets.insert(instance_key_for(
                    &self.shared.registry,
                    &entry.record.harness,
                    entry.record.directory.as_deref(),
                ));
            }
            let records: BTreeMap<InstanceKey, ManagedChildRecord> = targets
                .iter()
                .filter_map(|key| {
                    state
                        .children
                        .get(key)
                        .cloned()
                        .map(|record| (key.clone(), record))
                })
                .collect();
            (targets, records)
        };
        let mut report = AdoptionReport::default();
        for key in targets {
            let Some(record) = records.get(&key).cloned() else {
                continue;
            };
            let existing = {
                lock_state(&self.shared)
                    .instances
                    .get(&key)
                    .map(|entry| Arc::clone(&entry.handle))
            };
            if let Some(handle) = existing {
                let query = Arc::clone(&handle);
                let attachment =
                    tokio::task::spawn_blocking(move || lock_harness(&query).managed_child())
                        .await
                        .ok()
                        .flatten();
                if attachment.as_ref().is_some_and(|attachment| {
                    attachment.identity == record.reattach.identity
                        && attachment.base_url == record.reattach.base_url
                }) {
                    report.adopted.push(AdoptedChild {
                        harness: key.0,
                        directory: key.1,
                        identity: record.reattach.identity,
                    });
                } else {
                    report.rejected.push(AdoptFailure {
                        harness: key.0,
                        directory: key.1,
                        pid: record.reattach.identity.pid,
                        reason: "an instance is already running with a different child".into(),
                    });
                }
                continue;
            }
            if let Err(reason) = verify_record(&record, &key.0, key.1.as_deref()) {
                report.rejected.push(AdoptFailure {
                    harness: key.0,
                    directory: key.1,
                    pid: record.reattach.identity.pid,
                    reason,
                });
                continue;
            }
            let (managed, factory, executable) = {
                let state = lock_state(&self.shared);
                let Some(descriptor) = self.shared.registry.get(&key.0) else {
                    report.rejected.push(AdoptFailure {
                        harness: key.0.clone(),
                        directory: key.1.clone(),
                        pid: record.reattach.identity.pid,
                        reason: "harness descriptor is missing".into(),
                    });
                    continue;
                };
                (
                    descriptor.launch.is_some(),
                    descriptor.factory,
                    state.settings.harness_executable(key.0.as_str()),
                )
            };
            let Some(factory) = factory.filter(|_| managed) else {
                report.rejected.push(AdoptFailure {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                    pid: record.reattach.identity.pid,
                    reason: "harness is not a managed-launch harness".into(),
                });
                continue;
            };
            let mut config = HarnessConfig::new(executable);
            config.directory = key.1.clone();
            config.reattach = Some(record.reattach.clone());
            let harness = factory(config);
            if harness.id() != key.0 {
                report.rejected.push(AdoptFailure {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                    pid: record.reattach.identity.pid,
                    reason: "adapter reported a different harness id".into(),
                });
                continue;
            }
            if let Err(error) = self.register_instance(harness) {
                report.rejected.push(AdoptFailure {
                    harness: key.0.clone(),
                    directory: key.1.clone(),
                    pid: record.reattach.identity.pid,
                    reason: error.to_string(),
                });
                continue;
            }
            match self.ensure_started_key(key.clone()).await {
                Ok(handle) => {
                    let query = Arc::clone(&handle);
                    let attachment =
                        tokio::task::spawn_blocking(move || lock_harness(&query).managed_child())
                            .await
                            .ok()
                            .flatten();
                    if attachment.as_ref().is_some_and(|attachment| {
                        attachment.identity == record.reattach.identity
                            && attachment.base_url == record.reattach.base_url
                    }) {
                        report.adopted.push(AdoptedChild {
                            harness: key.0,
                            directory: key.1,
                            identity: record.reattach.identity,
                        });
                    } else {
                        self.discard_rejected_adoption(&key).await;
                        report.rejected.push(AdoptFailure {
                            harness: key.0,
                            directory: key.1,
                            pid: record.reattach.identity.pid,
                            reason: "adapter did not confirm the stored child identity".into(),
                        });
                    }
                }
                Err(error) => {
                    report.rejected.push(AdoptFailure {
                        harness: key.0,
                        directory: key.1,
                        pid: record.reattach.identity.pid,
                        reason: error.to_string(),
                    });
                }
            }
        }
        // Keep only child records attached to a live instance; rejected,
        // stale or inactive records are left for the normal reaper.
        if let Err(error) = self
            .transact(|state, _updates| {
                let live: BTreeSet<InstanceKey> = state.instances.keys().cloned().collect();
                state.children.retain(|key, _| live.contains(key));
                Ok(())
            })
            .await
        {
            tracing::warn!("managed child record prune failed: {error}");
        }
        Ok(report)
    }

    async fn discard_rejected_adoption(&self, key: &InstanceKey) {
        let (entry, pending) = {
            let mut state = lock_state(&self.shared);
            (state.instances.remove(key), state.pending.remove(key))
        };
        self.forget_instance_activity(key);
        if let Some(mut entry) = entry {
            abort_pump(entry.pump.take()).await;
            let handle = entry.handle;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = lock_harness(&handle).stop();
            })
            .await;
        } else if pending {
            let shared = Arc::clone(&self.shared);
            let stop_key = key.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let Some(handle) = lock_host(&shared).handle_at(&stop_key.0, stop_key.1.as_deref())
                else {
                    return;
                };
                let _ = lock_harness(&handle).stop();
            })
            .await;
        }
        let shared = Arc::clone(&self.shared);
        let stop_key = key.clone();
        let _ = tokio::task::spawn_blocking(move || {
            lock_host(&shared).remove_instance_at(&stop_key.0, stop_key.1.as_deref());
        })
        .await;
    }

    fn recovery_prompt_attempted(&self, run: &RunId) -> bool {
        lock_state(&self.shared).recovery_prompts.contains(run)
    }

    async fn ensure_started_for_recovery(
        &self,
        record: &RunRecord,
    ) -> Result<HarnessHandle, ServiceError> {
        let key = instance_key_for(
            &self.shared.registry,
            &record.harness,
            record.directory.as_deref(),
        );
        // resuming an accepted prompt is part of sending it
        self.ensure_started(key, StartIntent::Launch).await
    }

    async fn observe_recovered_turn(
        &self,
        handle: &HarnessHandle,
        record: &RunRecord,
    ) -> Result<TurnObservation, ServiceError> {
        self.observe_recovered_turn_with_timeout(handle, record, OBSERVE_RECOVERED_TIMEOUT)
            .await
    }

    async fn observe_recovered_turn_with_timeout(
        &self,
        handle: &HarnessHandle,
        record: &RunRecord,
        budget: Duration,
    ) -> Result<TurnObservation, ServiceError> {
        let Some(session) = record.session.clone() else {
            return Err(ServiceError::Unavailable(format!(
                "run {} has no session to observe",
                record.id
            )));
        };
        let request: TurnObservationRequest = recovery_observation_request(record);
        let handle = Arc::clone(handle);
        // `observe_turn` is read-only on the server, so bounding the outer
        // wait never needs a side-effect guard: a late completion is simply
        // dropped by the dropped JoinHandle.
        match tokio::time::timeout(
            budget,
            tokio::task::spawn_blocking(move || {
                lock_harness(&handle).observe_turn(&session, &request)
            }),
        )
        .await
        {
            Ok(result) => result
                .map_err(|error| {
                    ServiceError::Unavailable(format!("observe turn task failed: {error}"))
                })?
                .map_err(ServiceError::from),
            Err(_) => Err(ServiceError::Unavailable(format!(
                "observe turn timed out after {} ms behind adapter lock",
                budget.as_millis()
            ))),
        }
    }

    /// Best-effort adapter cleanup before an unrecoverable turn settles
    /// `interrupted` (for example clearing a stale busy flag on a fresh child).
    async fn release_recovered_session(&self, handle: &HarnessHandle, session: Option<&SessionId>) {
        let Some(session) = session.cloned() else {
            return;
        };
        let handle = Arc::clone(handle);
        let valid = Arc::new(AtomicBool::new(true));
        let worker_valid = Arc::clone(&valid);
        let session_label = session.clone();
        match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut harness = lock_harness(&handle);
                if !worker_valid.load(Ordering::SeqCst) {
                    return Err(HarnessError::Unavailable(
                        "release recovered turn superseded before reaching harness".into(),
                    ));
                }
                harness.release_recovered_turn(&session)
            }),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => {
                tracing::warn!(
                    "release_recovered_turn failed for session {session_label}: {error}"
                );
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    "release_recovered_turn task failed for session {session_label}: {error}"
                );
            }
            Err(_) => {
                valid.store(false, Ordering::SeqCst);
                tracing::warn!(
                    "release_recovered_turn timed out for session {session_label} after 5000 ms"
                );
            }
        }
    }

    /// Start the bounded active-run probe for one run. Safe to call more than
    /// once: each loop stops at the first terminal state and probes are
    /// idempotent.
    fn spawn_active_probe(&self, run: &RunId, handle: &HarnessHandle) {
        let service = self.clone();
        let run = run.clone();
        let handle = Arc::clone(handle);
        tokio::spawn(async move {
            service.watch_active_run(run, handle).await;
        });
    }

    fn instance_handle_for(&self, record: &RunRecord) -> Option<HarnessHandle> {
        let key = instance_key_for(
            &self.shared.registry,
            &record.harness,
            record.directory.as_deref(),
        );
        let state = lock_state(&self.shared);
        state
            .instances
            .get(&key)
            .map(|entry| Arc::clone(&entry.handle))
    }

    async fn probe_run_turn(
        &self,
        handle: &HarnessHandle,
        session: &SessionId,
        request: &TurnObservationRequest,
    ) -> RunProbeTick {
        let handle = Arc::clone(handle);
        let session = session.clone();
        let request = request.clone();
        match tokio::task::spawn_blocking(move || {
            let Ok(mut harness) = handle.try_lock() else {
                return RunProbeTick::Busy;
            };
            match harness.probe_active_turn(&session, &request) {
                Ok(observation) => RunProbeTick::Observation(observation),
                Err(HarnessError::Unsupported(_)) => RunProbeTick::Unsupported,
                Err(error) => RunProbeTick::Error(error.to_string()),
            }
        })
        .await
        {
            Ok(tick) => tick,
            Err(error) => RunProbeTick::Error(format!("active probe task failed: {error}")),
        }
    }

    /// Reconcile one active run until it settles. Event-driven adapters keep
    /// their existing settlement; live probes only confirm a terminal
    /// transcript (`Completed`) or a missing session, and reconcile asks.
    /// Silence alone never interrupts or settles an active run — a quiet tool
    /// or slow model is left running like the pre-split GUI behavior.
    async fn watch_active_run(&self, run: RunId, handle: HarnessHandle) {
        let interval = self
            .shared
            .config
            .probe_interval
            .max(Duration::from_millis(1));
        let mut completed_confirm: Option<(String, Option<String>)> = None;
        let mut missing_confirm = false;
        loop {
            tokio::time::sleep(interval).await;
            let record = {
                let state = lock_state(&self.shared);
                if state.phase != ServicePhase::Open {
                    return;
                }
                match state.runs.get(&run) {
                    Some(entry) if entry.record.is_terminal() || entry.settling => return,
                    Some(entry) => entry.record.clone(),
                    None => return,
                }
            };
            let Some(session) = record.session.clone() else {
                return;
            };
            let request = recovery_observation_request(&record);
            match self.probe_run_turn(&handle, &session, &request).await {
                RunProbeTick::Busy => {
                    // Another call holds the adapter; silence is never a stall.
                }
                RunProbeTick::Unsupported => return,
                RunProbeTick::Error(error) => {
                    missing_confirm = false;
                    tracing::warn!("active probe for run {run} failed: {error}");
                }
                RunProbeTick::Observation(observation) => match observation {
                    TurnObservation::Completed { result, cursor } => {
                        missing_confirm = false;
                        self.clear_session_quarantine(&record.harness, &session)
                            .await;
                        if record.cancel_requested {
                            tracing::info!(
                                "run {run} completed while cancel was pending; settling cancelled"
                            );
                            let _ = self
                                .settle_probed_run(&run, RunOutcome::Completed(result))
                                .await;
                            return;
                        }
                        if completed_confirm.as_ref() == Some(&(result.clone(), cursor.clone())) {
                            tracing::info!("run {run}: transcript probe confirmed turn completion");
                            let _ = self
                                .settle_probed_run(&run, RunOutcome::Completed(result))
                                .await;
                            return;
                        }
                        completed_confirm = Some((result, cursor));
                    }
                    TurnObservation::MissingSession => {
                        if !missing_confirm {
                            // One missing-session read can be a transient hiccup;
                            // require a second observation one interval later.
                            missing_confirm = true;
                            completed_confirm = None;
                            continue;
                        }
                        let reason = format!(
                            "session {session} is missing from harness {}",
                            record.harness
                        );
                        self.clear_session_quarantine(&record.harness, &session)
                            .await;
                        tracing::warn!("run {run}: {reason}");
                        let outcome = if record.cancel_requested {
                            RunOutcome::Cancelled { error: None }
                        } else {
                            RunOutcome::Interrupted {
                                error: Some(reason),
                            }
                        };
                        let _ = self.settle_probed_run(&run, outcome).await;
                        return;
                    }
                    TurnObservation::IdleWithPrompt { .. } => {
                        completed_confirm = None;
                        missing_confirm = false;
                        self.clear_session_quarantine(&record.harness, &session)
                            .await;
                        if record.cancel_requested {
                            tracing::info!(
                                "run {run}: session reported idle while cancel was pending"
                            );
                            let _ = self
                                .settle_probed_run(&run, RunOutcome::Cancelled { error: None })
                                .await;
                            return;
                        }
                    }
                    TurnObservation::Waiting { .. }
                    | TurnObservation::Active { .. }
                    | TurnObservation::Indeterminate { .. }
                    | TurnObservation::NeverAccepted => {
                        completed_confirm = None;
                        missing_confirm = false;
                    }
                },
            }
        }
    }

    async fn clear_session_quarantine(&self, harness: &HarnessId, session: &SessionId) {
        let harness = harness.clone();
        let session = session.clone();
        if let Err(error) = self
            .transact(|state, updates| {
                state
                    .unconfirmed_busy_sessions
                    .remove(&(harness.clone(), session.clone()));
                clear_session_running(state, &harness, &session, updates);
                Ok(())
            })
            .await
        {
            tracing::warn!("clearing session quarantine for {session} failed: {error}");
        }
    }

    async fn settle_probed_run(
        &self,
        run: &RunId,
        preferred: RunOutcome,
    ) -> Result<(), ServiceError> {
        self.settle_probed_run_inner(run, preferred, false).await
    }

    /// Settle from probe evidence, optionally quarantining the run's session in
    /// the same transaction. Quarantine lands with the terminal run record so
    /// no reader ever observes "run cancelled, session idle" followed by the
    /// session flipping back to busy a moment later.
    async fn settle_probed_run_inner(
        &self,
        run: &RunId,
        preferred: RunOutcome,
        quarantine: bool,
    ) -> Result<(), ServiceError> {
        let target = run.clone();
        let actions = self
            .transact(move |state, updates| {
                if state.phase != ServicePhase::Open {
                    return Ok(Vec::new());
                }
                let (record, action) = {
                    let Some(entry) = state.runs.get_mut(&target) else {
                        return Ok(Vec::new());
                    };
                    if entry.record.is_terminal() || entry.settling {
                        return Ok(Vec::new());
                    }
                    let mut outcome = preferred.clone();
                    if entry.record.cancel_requested
                        && !matches!(outcome, RunOutcome::Cancelled { .. })
                    {
                        outcome = RunOutcome::Cancelled {
                            error: entry.interrupt_error.clone(),
                        };
                    } else if matches!(outcome, RunOutcome::Cancelled { error: None })
                        && entry.interrupt_error.is_some()
                    {
                        outcome = RunOutcome::Cancelled {
                            error: entry.interrupt_error.clone(),
                        };
                    }
                    if entry.needs_background_retirement() {
                        let action = RunAction::Settlement(RunSettlement {
                            run: target.clone(),
                            outcome,
                        });
                        entry.settling = true;
                        (None, Some(action))
                    } else {
                        let record = settle_entry_now(entry, outcome);
                        (Some(record), None)
                    }
                };
                if let Some(action) = action {
                    return Ok(vec![action]);
                }
                let record = record.expect("non-background settlement produced a record");
                updates.settled(record.clone());
                clear_session_running_after_settle(state, &record, updates);
                if quarantine && let Some(session) = record.session.as_ref() {
                    mark_session_quarantined(state, &record.harness, session, updates);
                }
                withdraw_asks_for_settled_run(state, &record, updates);
                Ok(Vec::new())
            })
            .await?;
        self.handle_run_actions(actions).await;
        Ok(())
    }

    /// Persist the terminal outcome of a recovered run, letting a persisted
    /// cancel intent win inside the same transaction. Background sessions
    /// created by the run are retired first, preserving T06 ordering.
    async fn settle_recovery_run(
        &self,
        run_id: &RunId,
        preferred: RunOutcome,
        ensure_session: bool,
    ) -> Result<RunRecord, ServiceError> {
        let run = run_id.clone();
        let retire = {
            let state = lock_state(&self.shared);
            let Some(entry) = state.runs.get(run_id) else {
                return Err(ServiceError::UnknownRun(run_id.clone()));
            };
            if entry.record.is_terminal() {
                return Ok(entry.record.clone());
            }
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            entry.needs_background_retirement().then(|| {
                (
                    entry.record.harness.clone(),
                    entry.record.directory.clone(),
                    entry
                        .record
                        .session
                        .clone()
                        .expect("retirement has a session"),
                )
            })
        };
        let session_retired = retire.is_some();
        let retirement_error = if let Some((harness, directory, session)) = retire {
            self.retire_session(&harness, directory.as_deref(), &session)
                .await
        } else {
            None
        };
        self.transact(move |state, updates| {
            let Some(entry) = state.runs.get(&run) else {
                return Err(ServiceError::UnknownRun(run.clone()));
            };
            if entry.record.is_terminal() {
                return Ok(entry.record.clone());
            }
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let current = entry.record.clone();
            let interrupt_error = entry.interrupt_error.clone();
            if ensure_session && !session_retired {
                ensure_recovered_session(state, &current);
            }
            let outcome = if current.cancel_requested {
                RunOutcome::Cancelled {
                    error: interrupt_error,
                }
            } else {
                preferred
            };
            let mut record = settled_record(&current, &outcome);
            if let Some(error) = retirement_error
                && record.error.is_none()
            {
                record.error = Some(error);
            }
            let entry = state.runs.get_mut(&run).expect("run was looked up");
            entry.record = record.clone();
            entry.settling = false;
            entry.prompt_sending = false;
            updates.settled(record.clone());
            clear_session_running_after_settle(state, &record, updates);
            withdraw_asks_for_settled_run(state, &record, updates);
            Ok(record)
        })
        .await
    }

    async fn reattach_recovery_run(&self, run_id: &RunId) -> Result<RecoveryOutcome, ServiceError> {
        let run = run_id.clone();
        let record = self
            .transact(move |state, updates| {
                let Some(entry) = state.runs.get(&run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(entry.record.clone());
                }
                if state.phase != ServicePhase::Open {
                    return Err(ServiceError::Shutdown);
                }
                if entry.record.cancel_requested {
                    let current = entry.record.clone();
                    let record = settled_record(&current, &RunOutcome::Cancelled { error: None });
                    let entry = state.runs.get_mut(&run).expect("run was looked up");
                    entry.record = record.clone();
                    entry.settling = false;
                    entry.prompt_sending = false;
                    updates.settled(record.clone());
                    clear_session_running_after_settle(state, &record, updates);
                    withdraw_asks_for_settled_run(state, &record, updates);
                    return Ok(record);
                }
                let current = entry.record.clone();
                ensure_recovered_session(state, &current);
                let entry = state.runs.get_mut(&run).expect("run was looked up");
                entry.record.state = RunState::Running;
                entry.record.sent = true;
                entry.record.accepted = true;
                entry.record.error = None;
                entry.record.updated_ms = now_ms();
                entry.prompt_sending = false;
                entry.awaiting_turn_start = false;
                entry.idle_seen = false;
                entry.settling = false;
                let record = entry.record.clone();
                updates.updated(record.clone());
                Ok(record)
            })
            .await?;
        if record.state == RunState::Running {
            tracing::info!(
                "recovery reattached run {} to session {}",
                run_id,
                record
                    .session
                    .as_ref()
                    .map(SessionId::as_str)
                    .unwrap_or("<none>")
            );
            if let Some(session) = record.session.clone() {
                let key = instance_key_for(
                    &self.shared.registry,
                    &record.harness,
                    record.directory.as_deref(),
                );
                let handle = {
                    let state = lock_state(&self.shared);
                    state
                        .instances
                        .get(&key)
                        .map(|entry| Arc::clone(&entry.handle))
                };
                if let Some(handle) = handle {
                    self.shared.note_run_activity(&key, &session);
                    self.spawn_active_probe(run_id, &handle);
                } else {
                    tracing::warn!(
                        "recovery reattached run {} but its harness instance is gone",
                        run_id
                    );
                }
            }
            Ok(RecoveryOutcome::Reattached {
                run: run_id.clone(),
            })
        } else {
            Ok(terminal_recovery_outcome(&record))
        }
    }

    async fn restore_recovery_waiting(
        &self,
        record: &RunRecord,
        permissions: Vec<crate::harness::PermissionRequest>,
        questions: Vec<crate::harness::FormRequest>,
    ) -> Result<RecoveryOutcome, ServiceError> {
        let Some(session) = record.session.clone() else {
            return Ok(RecoveryOutcome::Waiting {
                run: record.id.clone(),
                reason: Some("backend reports waiting without a session".into()),
            });
        };
        let permissions: Vec<_> = permissions
            .into_iter()
            .filter(|request| request.session == session)
            .collect();
        let questions: Vec<_> = questions
            .into_iter()
            .filter(|request| request.session == session)
            .collect();
        if permissions.is_empty() && questions.is_empty() {
            return self
                .keep_recovery_waiting(
                    record,
                    format!(
                        "waiting: backend no longer exposes the pending permission or question for run {}; keeping it waiting",
                        record.id
                    ),
                )
                .await;
        }
        let run = record.id.clone();
        let snapshot = record.clone();
        let instance_key = instance_key_for(
            &self.shared.registry,
            &snapshot.harness,
            snapshot.directory.as_deref(),
        );
        let result = self
            .transact(move |state, updates| {
                let Some(entry) = state.runs.get(&run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(entry.record.clone());
                }
                if state.phase != ServicePhase::Open {
                    return Err(ServiceError::Shutdown);
                }
                if entry.record.cancel_requested {
                    let current = entry.record.clone();
                    let record = settled_record(&current, &RunOutcome::Cancelled { error: None });
                    let entry = state.runs.get_mut(&run).expect("run was looked up");
                    entry.record = record.clone();
                    entry.settling = false;
                    entry.prompt_sending = false;
                    updates.settled(record.clone());
                    clear_session_running_after_settle(state, &record, updates);
                    withdraw_asks_for_settled_run(state, &record, updates);
                    return Ok(record);
                }
                ensure_recovered_session(state, &snapshot);
                let mut ask_events = Vec::new();
                for request in &permissions {
                    push_asked_ask(
                        state,
                        &instance_key,
                        AskKind::Permission,
                        &request.id,
                        &request.session,
                        AskRequest::Permission(request.clone()),
                        &mut ask_events,
                    );
                }
                for request in &questions {
                    push_asked_ask(
                        state,
                        &instance_key,
                        AskKind::Question,
                        &request.id,
                        &request.session,
                        AskRequest::Question(request.clone()),
                        &mut ask_events,
                    );
                }
                let entry = state.runs.get_mut(&run).expect("run was looked up");
                entry.record.state = RunState::Waiting;
                entry.record.sent = true;
                entry.record.accepted = true;
                entry.record.error = None;
                entry.record.updated_ms = now_ms();
                entry.prompt_sending = false;
                entry.awaiting_turn_start = false;
                entry.idle_seen = false;
                entry.settling = false;
                let record = entry.record.clone();
                updates.events.extend(ask_events);
                updates.updated(record.clone());
                Ok(record)
            })
            .await?;
        if result.state == RunState::Waiting {
            if let Some(handle) = self.instance_handle_for(&result) {
                self.spawn_active_probe(&record.id, &handle);
            }
            Ok(RecoveryOutcome::Waiting {
                run: record.id.clone(),
                reason: None,
            })
        } else {
            Ok(terminal_recovery_outcome(&result))
        }
    }

    async fn keep_recovery_waiting(
        &self,
        record: &RunRecord,
        reason: String,
    ) -> Result<RecoveryOutcome, ServiceError> {
        let run = record.id.clone();
        let snapshot = record.clone();
        let reason_for_tx = reason.clone();
        let result = self
            .transact(move |state, updates| {
                let Some(entry) = state.runs.get(&run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(entry.record.clone());
                }
                if state.phase != ServicePhase::Open {
                    return Err(ServiceError::Shutdown);
                }
                if entry.record.cancel_requested {
                    let current = entry.record.clone();
                    let record = settled_record(&current, &RunOutcome::Cancelled { error: None });
                    let entry = state.runs.get_mut(&run).expect("run was looked up");
                    entry.record = record.clone();
                    entry.settling = false;
                    entry.prompt_sending = false;
                    updates.settled(record.clone());
                    clear_session_running_after_settle(state, &record, updates);
                    withdraw_asks_for_settled_run(state, &record, updates);
                    return Ok(record);
                }
                ensure_recovered_session(state, &snapshot);
                let entry = state.runs.get_mut(&run).expect("run was looked up");
                entry.record.state = RunState::Waiting;
                entry.record.sent = true;
                entry.record.accepted = true;
                entry.record.error = Some(reason_for_tx);
                entry.record.updated_ms = now_ms();
                entry.prompt_sending = false;
                entry.awaiting_turn_start = false;
                entry.idle_seen = false;
                entry.held_waiting = true;
                entry.settling = false;
                let record = entry.record.clone();
                updates.updated(record.clone());
                Ok(record)
            })
            .await?;
        if result.state == RunState::Waiting {
            if let Some(handle) = self.instance_handle_for(&result) {
                self.spawn_active_probe(&record.id, &handle);
            }
            Ok(RecoveryOutcome::Waiting {
                run: record.id.clone(),
                reason: Some(reason),
            })
        } else {
            Ok(terminal_recovery_outcome(&result))
        }
    }

    async fn begin_recovery_attempt(
        &self,
        run_id: &RunId,
        observation: Option<&TurnObservation>,
        created_session: Option<&SessionId>,
    ) -> Result<RecoveryBegin, ServiceError> {
        let run = run_id.clone();
        let created_session = created_session.cloned();
        self.transact(move |state, updates| {
            let Some(entry) = state.runs.get(&run) else {
                return Err(ServiceError::UnknownRun(run.clone()));
            };
            if entry.record.is_terminal() {
                return Ok(RecoveryBegin::Terminal(entry.record.clone()));
            }
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if entry.record.cancel_requested {
                return Ok(RecoveryBegin::CancelRequested);
            }
            let attempted = state.recovery_prompts.contains(&run);
            let decision = if let Some(observation) = observation {
                decide_recovery(&entry.record, observation, attempted)
            } else {
                decide_missing_session(&entry.record, attempted)
            };
            let (continuation, prompt_text) = match decision {
                RecoveryDecision::Continue { prompt_text } => (true, Some(prompt_text)),
                RecoveryDecision::ResubmitOriginal => (false, None),
                RecoveryDecision::Completed { result } => {
                    return Ok(RecoveryBegin::Completed { result });
                }
                RecoveryDecision::Interrupt { reason } => {
                    return Ok(RecoveryBegin::Interrupt { reason });
                }
                _ => {
                    return Ok(RecoveryBegin::Deferred(entry.record.clone()));
                }
            };
            let current = entry.record.clone();
            let new_session = current.session.is_none();
            let session = match &current.session {
                Some(session) => session.clone(),
                None => created_session.clone().ok_or_else(|| {
                    ServiceError::Unavailable(format!(
                        "run {} has no session for recovery prompt",
                        current.id
                    ))
                })?,
            };
            if new_session {
                ensure_recovered_session(
                    state,
                    &RunRecord {
                        session: Some(session.clone()),
                        session_ownership: Some(SessionOwnership::Runtime),
                        ..current.clone()
                    },
                );
            } else {
                ensure_recovered_session(state, &current);
            }
            let mut prompt = if continuation {
                Prompt {
                    text: prompt_text.expect("continuation carries its text"),
                    choice: current.prompt.choice.clone(),
                    background: current.prompt.background,
                    attachments: Vec::new(),
                    command: None,
                    skill: None,
                }
            } else {
                current.prompt.clone()
            };
            // The runtime owns background-run lifecycle; adapters only get the
            // adapter-facing background flag when they advertise support.
            let supports_background = self
                .shared
                .registry
                .get(&current.harness)
                .is_some_and(|descriptor| descriptor.capabilities.background_sessions);
            prompt.background = current.prompt.background && supports_background;
            let awaiting_turn_start = if continuation {
                true
            } else if new_session {
                false
            } else {
                !current.session_created_by_run
            };
            let entry = state.runs.get_mut(&run).expect("run was looked up");
            if new_session {
                entry.record.session = Some(session.clone());
                entry.record.session_ownership = Some(SessionOwnership::Runtime);
                entry.record.session_created_by_run = true;
            }
            entry.record.recovery_attempts += 1;
            let attempt = entry.record.recovery_attempts;
            entry.record.state = RunState::Running;
            entry.record.sent = true;
            entry.record.accepted = false;
            entry.record.error = None;
            entry.record.updated_ms = now_ms();
            entry.prompt_sending = true;
            entry.awaiting_turn_start = awaiting_turn_start;
            entry.idle_seen = false;
            entry.settling = false;
            entry.interrupt_error = None;
            let record = entry.record.clone();
            state.recovery_prompts.insert(run.clone());
            updates.updated(record);
            Ok(RecoveryBegin::Prompt {
                prompt,
                session,
                attempt,
                continuation,
            })
        })
        .await
    }

    /// The live run's cancel flag and its "the adapter took the prompt" flag.
    /// A run that is gone has nothing left to send.
    fn live_send_flags(&self, run: &RunId) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
        let taken = lock_state(&self.shared)
            .runs
            .get(run)
            .map(|entry| Arc::clone(&entry.prompt_taken))
            .unwrap_or_default();
        (self.live_send_abort(run), taken)
    }

    /// The flag a cancel sets on the live run. A transaction works on a copied
    /// state, so a flag taken inside one never hears about a later cancel. A
    /// run that is gone has nothing left to send.
    fn live_send_abort(&self, run: &RunId) -> Arc<AtomicBool> {
        lock_state(&self.shared)
            .runs
            .get(run)
            .map(|entry| Arc::clone(&entry.send_abort))
            .unwrap_or_else(|| Arc::new(AtomicBool::new(true)))
    }

    async fn finish_recovery_prompt(&self, run_id: &RunId) -> Result<RunRecord, ServiceError> {
        let run = run_id.clone();
        self.transact(move |state, _updates| {
            let Some(entry) = state.runs.get_mut(&run) else {
                return Err(ServiceError::UnknownRun(run.clone()));
            };
            if entry.record.is_terminal() {
                return Ok(entry.record.clone());
            }
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            entry.prompt_sending = false;
            entry.record.sent = true;
            entry.record.updated_ms = now_ms();
            Ok(entry.record.clone())
        })
        .await
    }

    async fn execute_recovery_prompt(
        &self,
        record: &RunRecord,
        observation: Option<&TurnObservation>,
        created_session: Option<&SessionId>,
        handle: &HarnessHandle,
    ) -> Result<RecoveryOutcome, ServiceError> {
        let created_session_id = created_session.cloned();
        let begin = self
            .begin_recovery_attempt(&record.id, observation, created_session)
            .await?;
        let (prompt, session, attempt, continuation) = match begin {
            RecoveryBegin::Prompt {
                prompt,
                session,
                attempt,
                continuation,
            } => (prompt, session, attempt, continuation),
            RecoveryBegin::CancelRequested => {
                if record.session.is_none()
                    && let Some(created) = &created_session_id
                {
                    let _ = self
                        .retire_session(&record.harness, record.directory.as_deref(), created)
                        .await;
                }
                let terminal = self
                    .settle_recovery_run(&record.id, RunOutcome::Cancelled { error: None }, false)
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
            RecoveryBegin::Interrupt { reason } => {
                let terminal = self
                    .settle_recovery_run(
                        &record.id,
                        RunOutcome::Interrupted {
                            error: Some(reason),
                        },
                        false,
                    )
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
            RecoveryBegin::Completed { result } => {
                let terminal = self
                    .settle_recovery_run(&record.id, RunOutcome::Completed(result), true)
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
            RecoveryBegin::Deferred(record) => {
                return Ok(RecoveryOutcome::Skipped {
                    run: record.id,
                    reason: "turn state changed before a recovery prompt was sent".into(),
                });
            }
            RecoveryBegin::Terminal(record) => {
                return Ok(terminal_recovery_outcome(&record));
            }
        };
        if self.run_cancel_requested(&record.id) {
            // A new-session attempt is bound by begin; if cancellation won
            // before the prompt, retire that runtime-created session. A
            // background run is retired by settle_recovery_run itself.
            if record.session.is_none() && !record.background {
                let _ = self
                    .retire_session(&record.harness, record.directory.as_deref(), &session)
                    .await;
            }
            let terminal = self
                .settle_recovery_run(&record.id, RunOutcome::Cancelled { error: None }, false)
                .await?;
            return Ok(terminal_recovery_outcome(&terminal));
        }
        let send_handle = Arc::clone(handle);
        let send_session = session.clone();
        let send_prompt = prompt.clone();
        let send_abort = self.live_send_abort(&record.id);
        let send_abort_for_send = Arc::clone(&send_abort);
        let send_result = tokio::task::spawn_blocking(move || {
            // Read after the adapter lock: a cancel may land while another
            // call holds it.
            let mut harness = lock_harness(&send_handle);
            if send_abort_for_send.load(Ordering::SeqCst) {
                return SendOutcome::Skipped;
            }
            SendOutcome::Sent(harness.send_prompt(&send_session, send_prompt))
        })
        .await;
        let send_outcome = match send_result {
            Ok(outcome) => outcome,
            Err(error) => SendOutcome::Sent(Err(HarnessError::Unavailable(format!(
                "recovery prompt task failed: {error}"
            )))),
        };
        match send_outcome {
            SendOutcome::Skipped => {
                if self.is_shutdown() {
                    return Ok(RecoveryOutcome::Skipped {
                        run: record.id.clone(),
                        reason: "runtime is closing before the recovery prompt was sent".into(),
                    });
                }
                if self.run_cancel_requested(&record.id) {
                    let terminal = self
                        .settle_recovery_run(
                            &record.id,
                            RunOutcome::Cancelled { error: None },
                            false,
                        )
                        .await?;
                    return Ok(terminal_recovery_outcome(&terminal));
                }
                return Ok(RecoveryOutcome::Skipped {
                    run: record.id.clone(),
                    reason: "recovery prompt was not sent".into(),
                });
            }
            SendOutcome::Sent(Ok(())) => {}
            SendOutcome::Sent(Err(error)) => {
                let error = ServiceError::from(error).to_string();
                let terminal = self
                    .settle_recovery_run(
                        &record.id,
                        RunOutcome::Interrupted {
                            error: Some(format!("recovery prompt failed: {error}")),
                        },
                        false,
                    )
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
        }
        let after_send = self.finish_recovery_prompt(&record.id).await?;
        if after_send.is_terminal() {
            return Ok(terminal_recovery_outcome(&after_send));
        }
        if after_send.cancel_requested && !self.is_shutdown() {
            self.spawn_cancel_worker(&record.id, handle, &session);
        }
        self.spawn_active_probe(&record.id, handle);
        let run = record.id.clone();
        Ok(if continuation {
            RecoveryOutcome::Continuation { run, attempt }
        } else {
            RecoveryOutcome::Resubmitted { run, attempt }
        })
    }

    async fn recover_run(&self, record: RunRecord) -> Result<RecoveryOutcome, ServiceError> {
        let run = record.id.clone();
        if record.cancel_requested {
            let terminal = self
                .settle_recovery_run(&run, RunOutcome::Cancelled { error: None }, false)
                .await?;
            return Ok(terminal_recovery_outcome(&terminal));
        }
        if record.session.is_none() {
            let handle = match self.ensure_started_for_recovery(&record).await {
                Ok(handle) => handle,
                Err(error) => {
                    let terminal = self
                        .settle_recovery_run(&run, RunOutcome::Failed(error.to_string()), false)
                        .await?;
                    return Ok(terminal_recovery_outcome(&terminal));
                }
            };
            if self.run_cancel_requested(&run) {
                let terminal = self
                    .settle_recovery_run(&run, RunOutcome::Cancelled { error: None }, false)
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
            let decision = decide_missing_session(&record, self.recovery_prompt_attempted(&run));
            tracing::info!(
                "recovery run {} harness {} has no session; decision {}",
                run,
                record.harness,
                recovery_decision_kind(&decision)
            );
            return match decision {
                RecoveryDecision::Interrupt { reason } => {
                    let terminal = self
                        .settle_recovery_run(
                            &run,
                            RunOutcome::Interrupted {
                                error: Some(reason),
                            },
                            false,
                        )
                        .await?;
                    Ok(terminal_recovery_outcome(&terminal))
                }
                RecoveryDecision::ResubmitOriginal => {
                    let mut spec = record.new_session.clone();
                    if spec.directory.is_none() {
                        spec.directory = record.directory.clone();
                    }
                    if spec.choice == ModelChoice::default() {
                        spec.choice = record.prompt.choice.clone();
                    }
                    let created = match self
                        .create_session_with_ownership(
                            &record.harness,
                            record.directory.as_deref(),
                            spec,
                            SessionOwnership::Runtime,
                        )
                        .await
                    {
                        Ok(created) => created,
                        Err(error) => {
                            let terminal = self
                                .settle_recovery_run(
                                    &run,
                                    RunOutcome::Failed(error.to_string()),
                                    false,
                                )
                                .await?;
                            return Ok(terminal_recovery_outcome(&terminal));
                        }
                    };
                    if created.ownership != SessionOwnership::Runtime {
                        let terminal = self
                            .settle_recovery_run(
                                &run,
                                RunOutcome::Failed(format!(
                                    "session {} is external and cannot be recovered by the runtime",
                                    created.id
                                )),
                                false,
                            )
                            .await?;
                        return Ok(terminal_recovery_outcome(&terminal));
                    }
                    if self.run_cancel_requested(&run) {
                        // Cancel won after creation but before any prompt: retire
                        // the runtime-created session exactly like T06's
                        // retire_created path (tombstone + adapter delete).
                        let _retirement_error = self
                            .retire_session(
                                &record.harness,
                                record.directory.as_deref(),
                                &created.id,
                            )
                            .await;
                        let terminal = self
                            .settle_recovery_run(&run, RunOutcome::Cancelled { error: None }, false)
                            .await?;
                        return Ok(terminal_recovery_outcome(&terminal));
                    }
                    self.execute_recovery_prompt(&record, None, Some(&created.id), &handle)
                        .await
                }
                _ => Ok(RecoveryOutcome::Skipped {
                    run,
                    reason: "no session and no resubmission decision".into(),
                }),
            };
        }

        let handle = match self.ensure_started_for_recovery(&record).await {
            Ok(handle) => handle,
            Err(error) => {
                let terminal = self
                    .settle_recovery_run(&run, RunOutcome::Failed(error.to_string()), false)
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
        };
        if self.run_cancel_requested(&run) {
            let terminal = self
                .settle_recovery_run(&run, RunOutcome::Cancelled { error: None }, false)
                .await?;
            return Ok(terminal_recovery_outcome(&terminal));
        }
        let observation = match self.observe_recovered_turn(&handle, &record).await {
            Ok(observation) => observation,
            Err(ServiceError::Harness(HarnessError::Unsupported(_))) => {
                let terminal = self
                    .settle_recovery_run(
                        &run,
                        RunOutcome::Interrupted {
                            error: Some(
                                "adapter cannot observe the recovered turn; interrupting conservatively"
                                    .into(),
                            ),
                        },
                        false,
                    )
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
            Err(error) => {
                let terminal = self
                    .settle_recovery_run(&run, RunOutcome::Failed(error.to_string()), false)
                    .await?;
                return Ok(terminal_recovery_outcome(&terminal));
            }
        };
        if self.run_cancel_requested(&run) {
            let terminal = self
                .settle_recovery_run(&run, RunOutcome::Cancelled { error: None }, false)
                .await?;
            return Ok(terminal_recovery_outcome(&terminal));
        }
        tracing::info!(
            "recovery run {} harness {} session {} observation {}",
            run,
            record.harness,
            record
                .session
                .as_ref()
                .map(SessionId::as_str)
                .unwrap_or("<none>"),
            observation_kind(&observation)
        );
        let current = self.get_run(&run).await?;
        if current.is_terminal() {
            return Ok(terminal_recovery_outcome(&current));
        }
        let decision =
            decide_recovery(&current, &observation, self.recovery_prompt_attempted(&run));
        tracing::info!(
            "recovery run {} decision {}",
            run,
            recovery_decision_kind(&decision)
        );
        match decision {
            RecoveryDecision::Completed { result } => {
                let terminal = self
                    .settle_recovery_run(&run, RunOutcome::Completed(result), true)
                    .await?;
                Ok(terminal_recovery_outcome(&terminal))
            }
            RecoveryDecision::Reattach => self.reattach_recovery_run(&run).await,
            RecoveryDecision::RestoreWaiting {
                permissions,
                questions,
            } => {
                self.restore_recovery_waiting(&current, permissions, questions)
                    .await
            }
            RecoveryDecision::KeepWaiting { reason } => {
                self.keep_recovery_waiting(&current, reason).await
            }
            RecoveryDecision::Interrupt { reason } => {
                self.release_recovered_session(&handle, current.session.as_ref())
                    .await;
                let terminal = self
                    .settle_recovery_run(
                        &run,
                        RunOutcome::Interrupted {
                            error: Some(reason),
                        },
                        false,
                    )
                    .await?;
                Ok(terminal_recovery_outcome(&terminal))
            }
            RecoveryDecision::Continue { .. } | RecoveryDecision::ResubmitOriginal => {
                self.execute_recovery_prompt(&current, Some(&observation), None, &handle)
                    .await
            }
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
            self.record_ask_failure(&key, &saved, false, error_text)
                .await?;
            return Err(error);
        }
        let resolution = make_ask_resolution(
            &saved,
            AskOutcome::Permission(decision),
            AskResolvedBy::Runtime,
            false,
        );
        self.finish_ask_success(&key, &resolution).await?;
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
            self.record_ask_failure(&key, &saved, false, error_text)
                .await?;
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
        self.finish_ask_success(&key, &resolution).await?;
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
        self.transact(|state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let policy = state.auto_allow_policy.clone();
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
            Ok(())
        })
        .await?;
        let mut result = AutoAllowTick::default();
        for due in due {
            let still_enabled = { lock_state(&self.shared).auto_allow_policy.enabled };
            if !still_enabled {
                self.park_ask(&due.key).await?;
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
                    .await?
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
            self.finish_ask_success(&due.key, &resolution).await?;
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
        self.transact(|state, updates| {
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            let mut session_ids = Vec::new();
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
                    updates.event(RuntimeEvent::Session(event));
                }
            }
            Ok(session_ids
                .iter()
                .filter_map(|session| state.sessions.get(&key.0, session).cloned())
                .collect())
        })
        .await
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
    /// Clean stop preserves active runtime-owned runs (including their
    /// progress and cancel intent) so the next start can recover/adopt them;
    /// it never writes them terminal. Child records are cleared once their
    /// managed children stop. A failed adapter stop leaves the service
    /// retryable and keeps its child record for the retry.
    pub async fn shutdown(&self) -> Result<(), ServiceError> {
        let _lifecycle = self.shared.lifecycle.write().await;
        let (run_tasks, entries, pending) = {
            let mut state = lock_state(&self.shared);
            if state.phase == ServicePhase::Closed {
                return Ok(());
            }
            let already_closing = state.phase == ServicePhase::Closing;
            state.phase = ServicePhase::Closing;
            let mut tasks = Vec::new();
            for entry in state.runs.values_mut() {
                if !entry.record.is_terminal() {
                    entry.send_abort.store(true, Ordering::SeqCst);
                }
                if let Some(task) = entry.task.take() {
                    tasks.push(task);
                }
            }
            let mut updates = StateUpdates::default();
            if !already_closing {
                withdraw_all_asks(&mut state, &mut updates);
                // Publish ask withdrawals under the same lock that flipped the
                // phase and took every task; no driver can start a send or
                // settlement after this point.
                publish_updates_only(&mut state, updates);
            }
            let _ = self.shared.closing.send_replace(true);
            let entries: Vec<(InstanceKey, RunningInstance)> =
                std::mem::take(&mut state.instances).into_iter().collect();
            let pending: Vec<InstanceKey> = state.pending.iter().cloned().collect();
            (tasks, entries, pending)
        };
        // No idle pass may claim an instance once shutdown owns the lifecycle
        // lock and has moved every tracked entry out of the state map.
        lock_idle(&self.shared).clear();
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
                    // The adapter can own a private tokio runtime. Dropping the
                    // last handle on an async worker panics/aborts that worker
                    // (and leaves the door's shutdown manager unfinished), so
                    // release the stopped harness on a blocking worker.
                    let stopped_entry = entry;
                    if let Err(error) =
                        tokio::task::spawn_blocking(move || drop(stopped_entry)).await
                    {
                        tracing::warn!("dropping stopped harness handle failed: {error}");
                    }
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
        self.finish_clean_shutdown().await
    }

    /// Flush the shutdown transition and publish `ServiceStopped` coherently:
    /// child records are removed from durable state (sessions/workspaces/runs
    /// stay in `runtime.json` for the next start), then the ephemeral session
    /// index/pending set are cleared in memory, then the event is delivered
    /// while the state lock is held, and only then are subscriber senders
    /// dropped. A subscriber reacting to the event can never observe stale
    /// sessions or pending entries.
    async fn finish_clean_shutdown(&self) -> Result<(), ServiceError> {
        let _gate = self.shared.journal_gate.lock().await;
        let (baseline, draft, batch) = {
            let live = lock_state(&self.shared);
            if live.phase == ServicePhase::Closed {
                return Ok(());
            }
            let baseline = clone_staging_state(&live);
            let mut draft = clone_staging_state(&live);
            draft.children.clear();
            draft.phase = ServicePhase::Closed;
            let batch = persistence_batch(&baseline, &draft);
            (baseline, draft, batch)
        };
        if let Err(error) = self.shared.journal.write(batch).await {
            let mut live = lock_state(&self.shared);
            live.diagnostics.push(RuntimeDiagnostic {
                path: error.path.clone(),
                kind: error.kind,
                message: format!("journal write failed: {}", error.message),
            });
            return Err(ServiceError::Unavailable(error.service_message()));
        }
        let mut live = lock_state(&self.shared);
        apply_staged_state(&mut live, &baseline, &draft);
        // Ephemeral projection: cleared in memory only, never persisted as an
        // empty durable session index. Publish while still holding the lock so
        // a subscriber woken by ServiceStopped always sees the cleared state.
        live.sessions = SessionIndex::new();
        live.pending.clear();
        live.asks.clear();
        publish_events(
            &mut live,
            std::slice::from_ref(&RuntimeEvent::Lifecycle(LifecycleEvent::ServiceStopped)),
        );
        live.subscribers.clear();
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
        let auth_pending = if handle.is_none() {
            lock_state(&self.shared).auth_pending.get(&key.0).cloned()
        } else {
            None
        };
        let health = match handle {
            // A tracked instance can be busy inside a long adapter call. Never
            // wait on that call from metadata: the status reply is shared by
            // every door client and a ten-second poll must stay cheap. The
            // probes still run off the async caller thread (the harness
            // contract: adapter calls never sit on a caller's thread).
            Some(handle) => {
                let handle = Arc::clone(&handle);
                tokio::task::spawn_blocking(move || {
                    if let Some(health) = try_dead_instance_health(&handle) {
                        return health;
                    }
                    try_health(&handle).unwrap_or_else(HarnessHealth::ready)
                })
                .await
                .unwrap_or_else(|_| HarnessHealth::ready())
            }
            None => match auth_pending {
                Some(detail) => HarnessHealth::auth_required(detail),
                None => HarnessHealth::unavailable("not running"),
            },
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

    /// Start the harness instance for one key, joining an in-flight start for
    /// that key when one exists. The leader runs on a detached task so a
    /// dropped caller (for example an aborted door handler) cannot abandon a
    /// spawn-blocking start halfway and leave every other waiter hanging.
    async fn start_key(
        &self,
        key: InstanceKey,
        intent: StartIntent,
    ) -> Result<HarnessMetadata, ServiceError> {
        loop {
            let (joined, result) = self.join_start(&key, intent).await;
            // A start that was not allowed to wake the service does not answer
            // for one that is.
            if result.is_err() && intent == StartIntent::Launch && joined == StartIntent::Attach {
                continue;
            }
            return result;
        }
    }

    /// Leads the key's start or waits for the one in flight; also says which
    /// intent that start had.
    async fn join_start(
        &self,
        key: &InstanceKey,
        intent: StartIntent,
    ) -> (StartIntent, StartOutcome) {
        let (mut receiver, joined) = {
            let mut flights = lock_start_flights(&self.shared);
            if let Some(flight) = flights.get(key) {
                (flight.result.subscribe(), flight.intent)
            } else {
                let (sender, receiver) = tokio::sync::watch::channel(None);
                flights.insert(
                    key.clone(),
                    StartFlight {
                        intent,
                        result: sender.clone(),
                    },
                );
                drop(flights);
                let service = self.clone();
                let shared = Arc::clone(&self.shared);
                let flight_key = key.clone();
                tokio::spawn(async move {
                    let guard = StartFlightGuard {
                        shared,
                        key: flight_key.clone(),
                        sender: Some(sender),
                    };
                    let result = service.start_key_leader(flight_key, intent).await;
                    let _ = guard.finish(result);
                });
                (receiver, intent)
            }
        };
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return (joined, result);
            }
            if receiver.changed().await.is_err() {
                return (
                    joined,
                    Err(ServiceError::Unavailable(
                        "harness start task ended without a result".into(),
                    )),
                );
            }
        }
    }

    async fn start_key_leader(
        &self,
        key: InstanceKey,
        intent: StartIntent,
    ) -> Result<HarnessMetadata, ServiceError> {
        // Shared side: a cold start may take tens of seconds (a slow machine
        // or an interactive login), so other keys' starts and status reads
        // must not queue behind it. Stop, shutdown and settings/cache writes
        // take the exclusive side and therefore wait for every in-flight
        // start before changing the lifecycle.
        let _lifecycle = self.shared.lifecycle.read().await;
        if self.harness_disabled(&key.0) {
            return Err(ServiceError::from(HarnessError::Disabled(key.0.clone())));
        }
        let existing_handle = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            state
                .instances
                .get(&key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        if let Some(handle) = existing_handle {
            if self.dead_instance_health(&handle).await.is_none() {
                self.mark_instance_activity(&key, Instant::now());
                return self.metadata_for_key(&key).await;
            }
            // The tracked adapter's managed child exited. A Start (or a later
            // send) must produce one fresh healthy server, never reuse the
            // dead client/port and never leave the old instance registered.
            tracing::warn!(
                "harness {} for workspace {:?} has exited; replacing it with a fresh start",
                key.0,
                key.1
            );
            self.retire_dead_instance(&key).await;
            tracing::info!("replacement start is preparing after retirement");
        }
        tracing::info!("launching replacement harness start worker");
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
                tracing::info!("replacement worker acquiring host registration");
                let handle = {
                    let mut host = lock_host(&shared);
                    tracing::info!("replacement worker acquired host registration");
                    host.ensure_instance(&start_key.0, &executable, start_key.1.as_deref())
                        .map_err(ServiceError::from)?
                };
                tracing::info!("replacement worker created or reused adapter handle");
                let events = {
                    let mut instance = lock_harness(&handle);
                    tracing::info!("replacement worker acquired adapter");
                    match intent {
                        StartIntent::Launch => instance.start(),
                        StartIntent::Attach => instance.start_attached(),
                    }
                    .map_err(ServiceError::from)?;
                    tracing::info!("replacement adapter start returned");
                    instance.events()
                };
                Ok((handle, events))
            },
        )
        .await
        .map_err(|error| task_failure("start", &error))?;
        tracing::info!("replacement harness start joined ok={}", started.is_ok());
        let (handle, events) = match started {
            Ok(started) => started,
            Err(error) => {
                self.cleanup_failed_start(&key).await;
                // An interactive-login failure is a named, actionable state:
                // keep it on the service so status and the doctor can say
                // "log in" instead of "not running" after the dead adapter is
                // cleaned up. A later successful start clears it.
                if let ServiceError::Harness(HarnessError::AuthRequired(detail)) = &error {
                    let detail = detail.clone();
                    lock_state(&self.shared)
                        .auth_pending
                        .insert(key.0.clone(), detail);
                    self.record_auth_required(&key.0).await;
                }
                match &error {
                    ServiceError::Harness(HarnessError::AuthRequired(reason)) => {
                        tracing::warn!(
                            harness = %key.0,
                            directory = ?key.1,
                            reason = %reason,
                            "harness start is waiting for an interactive login"
                        );
                    }
                    _ => {
                        tracing::error!(
                            harness = %key.0,
                            directory = ?key.1,
                            error = %error,
                            "harness start failed"
                        );
                    }
                }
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
            state.auth_pending.remove(&key.0);
            self.clear_auth_required(&key.0);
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
        self.record_instance_activity(&key, Instant::now());
        tracing::info!(harness = %key.0, directory = ?key.1, "harness started");
        self.record_managed_child(&key, &handle).await;
        self.metadata_for_key(&key).await
    }

    /// Persist the named interactive-login requirement so a later doctor run
    /// can report it even when this host has already cleaned up the dead
    /// adapter. Best effort: a write failure is logged, never propagated.
    async fn record_auth_required(&self, harness: &HarnessId) {
        let Some(path) = self.auth_required_file(harness) else {
            return;
        };
        let document = json!({
            "harness": harness.as_str(),
            "detail": "the harness requires an interactive login; finish its login page and start it again",
            "recorded_ms": now_ms(),
        });
        let saved = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let text = serde_json::to_string_pretty(&document)
                .map_err(|error| format!("serialize login record: {error}"))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("create {}: {error}", parent.display()))?;
            }
            let temp = path.with_extension("json.tmp");
            std::fs::write(&temp, text)
                .map_err(|error| format!("write {}: {error}", temp.display()))?;
            // Windows refuses to rename over an existing file: a repeated
            // login failure must still replace the previous record.
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            std::fs::rename(&temp, &path)
                .map_err(|error| format!("replace {}: {error}", path.display()))
        })
        .await;
        if let Err(error) = saved {
            tracing::warn!("recording the pending harness login failed: {error}");
        }
    }

    fn clear_auth_required(&self, harness: &HarnessId) {
        let Some(path) = self.auth_required_file(harness) else {
            return;
        };
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!("clearing the pending harness login failed: {error}"),
        }
    }

    /// The endpoint directory owns the login record: it is the data root
    /// holding `settings.json` (production `~/.warp/agent`, probes a scratch
    /// root), and the doctor reads the same file from it. One record per
    /// harness, so a second harness's login does not hide the first.
    fn auth_required_file(&self, harness: &HarnessId) -> Option<std::path::PathBuf> {
        self.shared
            .config
            .paths
            .settings_file
            .parent()
            .map(|root| crate::doctor::auth_required_file(root, harness.as_str()))
    }

    async fn record_managed_child(&self, key: &InstanceKey, handle: &HarnessHandle) {
        let query = Arc::clone(handle);
        let attachment = tokio::task::spawn_blocking(move || lock_harness(&query).managed_child())
            .await
            .ok()
            .flatten();
        let Some(reattach) = attachment else {
            return;
        };
        let key = key.clone();
        let record = ManagedChildRecord {
            harness: key.0.clone(),
            directory: key.1.clone(),
            reattach,
        };
        if let Err(error) = self
            .transact(|state, _updates| {
                if state.children.get(&key) == Some(&record) {
                    return Ok(());
                }
                state.children.insert(key.clone(), record);
                Ok(())
            })
            .await
        {
            tracing::warn!("managed child identity persistence failed: {error}");
        }
    }

    async fn ensure_started_key(&self, key: InstanceKey) -> Result<HarnessHandle, ServiceError> {
        self.ensure_started(key, StartIntent::Attach).await
    }

    async fn ensure_started(
        &self,
        key: InstanceKey,
        intent: StartIntent,
    ) -> Result<HarnessHandle, ServiceError> {
        // A tracked instance is reused only while its managed child is still
        // the same live process. A child that died since the last request is
        // replaced by start_key under the lifecycle lock, so the caller sends
        // to one fresh healthy server instead of the dead loopback port.
        let existing = {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            state
                .instances
                .get(&key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        if let Some(handle) = existing
            && self.dead_instance_health(&handle).await.is_none()
        {
            if self.mark_instance_activity(&key, Instant::now()) {
                return Ok(handle);
            }
            // The idle sweep has already committed to stopping this instance
            // and holds the lifecycle lock until it is gone. Fall through to
            // the normal start path, which waits for that stop and creates
            // one fresh healthy server for this caller.
        }
        self.start_key(key.clone(), intent).await?;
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

    /// The health a tracked instance's dead managed child must report, or
    /// None when the process is still the same live child (or the harness has
    /// no managed child to verify). This is a cheap process-identity check,
    /// not a network probe: a live server whose SSE stream is merely
    /// reconnecting is not dead and must not be restarted here.
    async fn dead_instance_health(&self, handle: &HarnessHandle) -> Option<HarnessHealth> {
        let handle = Arc::clone(handle);
        tokio::task::spawn_blocking(move || {
            let instance = lock_harness(&handle);
            dead_instance_health_of(instance.as_ref())
        })
        .await
        .ok()
        .flatten()
    }

    /// Retire a tracked instance whose managed child exited, so the next
    /// start can install a fresh adapter and the status view stops calling
    /// the workspace connected. The caller holds the lifecycle lock.
    ///
    /// Only the cheap state transition is synchronous: settle/withdraw/clear
    /// while the old instance is still addressable, then remove it from the
    /// service and host maps at once. Stopping and dropping the old adapter
    /// (which can own a private runtime with blocked I/O tasks) happens on a
    /// detached blocking worker, so a slow or wedged teardown can never hold
    /// the lifecycle lock or delay the replacement spawn / follow-up send.
    async fn retire_dead_instance(&self, key: &InstanceKey) -> bool {
        tracing::info!(
            harness = %key.0,
            workspace = ?key.1,
            "retiring exited managed harness"
        );
        // Apply the same terminal transition an observed Exited event would,
        // even when the adapter's try_send(Exited) was dropped or the pump was
        // aborted first: active runs on this instance settle (failed/
        // unavailable), pending asks withdraw, running session rows clear.
        // Without this a killed mid-turn managed child would leave its run
        // nonterminal and its session busy forever, blocking follow-ups.
        // Brand-new unsent follow-ups being prepared for the replacement are
        // skipped by the instance-outcome filter in publish_harness_event.
        let actions = self
            .shared
            .publish_harness_event(key, HarnessEvent::Exited)
            .await;
        tracing::info!("settled the exited instance's runs and sessions");
        let entry = {
            let mut state = lock_state(&self.shared);
            state.pending.remove(key);
            state.instances.remove(key)
        };
        let Some(mut entry) = entry else {
            return false;
        };
        self.forget_instance_activity(key);
        // The instance is no longer tracked: any late event from the aborted
        // pump is ignored by publish_harness_event. Do not wait for the pump
        // task itself; aborting is enough and awaiting it is part of the slow
        // teardown we are moving off the start path.
        if let Some(pump) = entry.pump.take() {
            pump.abort();
        }
        // Give the cancelled pump a turn to finish its drop before the
        // replacement starts. It is already aborted and may be slow to release
        // adapter resources; never wait for it beyond this scheduler yield.
        tokio::task::yield_now().await;
        tracing::info!("cancelled the exited instance's event pump");
        // Free the host registration synchronously (a map removal) so the
        // fresh `ensure_instance` in start_key creates a new adapter instead
        // of returning the dead one. Dropping the returned clone here only
        // decrements the Arc; `entry` still owns the adapter until the
        // detached teardown below.
        let _ = lock_host(&self.shared).remove_instance_at(&key.0, key.1.as_deref());
        tracing::info!("released the exited instance's host registration");
        self.handle_run_actions(actions).await;
        tracing::info!("completed the exited instance's retirement actions");
        let stop_handle = Arc::clone(&entry.handle);
        let teardown = tokio::task::spawn_blocking(move || {
            // Best-effort stop and release of the dead adapter on a worker of
            // its own. The handle stop may wait on a gated/slow adapter and
            // dropping the adapter may drop its private tokio runtime; neither
            // is allowed to delay the fresh start.
            let _ = lock_harness(&stop_handle).stop();
            drop(entry);
        });
        tokio::spawn(async move {
            if let Err(error) = teardown.await {
                tracing::warn!("dead harness instance teardown failed: {error}");
            }
        });
        tracing::info!("dispatched dead harness teardown off the start path");
        true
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

    async fn finish_ask_success(
        &self,
        key: &AskKey,
        resolution: &AskResolution,
    ) -> Result<(), ServiceError> {
        let key = key.clone();
        let resolution = resolution.clone();
        let actions = self
            .transact(|state, updates| {
                if state.asks.remove(&key).is_some() {
                    updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution.clone())));
                }
                Ok(reconcile_run_asks(state, updates))
            })
            .await?;
        self.handle_run_actions(actions).await;
        Ok(())
    }

    async fn record_ask_failure(
        &self,
        key: &AskKey,
        saved: &AskRecord,
        auto_attempt: bool,
        error: String,
    ) -> Result<AskReplyFailureOutcome, ServiceError> {
        let key = key.clone();
        let saved = saved.clone();
        let (outcome, actions) = self
            .transact(|state, updates| {
                let deferred = state
                    .asks
                    .get(&key)
                    .and_then(|entry| entry.deferred_resolution.clone());
                let outcome = if let Some(outcome) = deferred {
                    let entry = state.asks.remove(&key).expect("ask was looked up");
                    let resolution =
                        make_ask_resolution(&entry.record, outcome, AskResolvedBy::Harness, false);
                    updates.event(RuntimeEvent::Ask(AskEvent::Resolved(resolution.clone())));
                    AskReplyFailureOutcome::Deferred(resolution)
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
                    AskReplyFailureOutcome::Parked(failure)
                };
                let actions = reconcile_run_asks(state, updates);
                Ok((outcome, actions))
            })
            .await?;
        self.handle_run_actions(actions).await;
        Ok(outcome)
    }

    async fn park_ask(&self, key: &AskKey) -> Result<(), ServiceError> {
        let key = key.clone();
        let actions = self
            .transact(|state, updates| {
                if let Some(entry) = state.asks.get_mut(&key) {
                    entry.replying = false;
                    entry.record.auto_countdown = None;
                    updates.event(RuntimeEvent::Ask(AskEvent::Updated(entry.record.clone())));
                }
                Ok(reconcile_run_asks(state, updates))
            })
            .await?;
        self.handle_run_actions(actions).await;
        Ok(())
    }

    async fn transact<T>(
        &self,
        prepare: impl FnOnce(&mut ServiceState, &mut StateUpdates) -> Result<T, ServiceError>,
    ) -> Result<T, ServiceError> {
        self.shared.transact(prepare).await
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
                    self.spawn_cancel_worker(&run, &handle, &session);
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
            if entry.record.is_terminal() || state.phase != ServicePhase::Open {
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
        if let Err(error) = self
            .transact(|state, updates| {
                let Some(entry) = state.runs.get(&run) else {
                    return Ok(());
                };
                if entry.record.is_terminal() || state.phase != ServicePhase::Open {
                    return Ok(());
                }
                let mut candidate = settled_record(&entry.record, &outcome);
                if let Some(error) = &retirement_error
                    && candidate.error.is_none()
                {
                    candidate.error = Some(error.clone());
                }
                let entry = state.runs.get_mut(&run).expect("run was looked up");
                entry.record = candidate.clone();
                entry.settling = false;
                updates.settled(candidate.clone());
                clear_session_running_after_settle(state, &candidate, updates);
                withdraw_asks_for_settled_run(state, &candidate, updates);
                Ok(())
            })
            .await
        {
            // The session was already tombstoned in memory and on disk. Never
            // leave a nonterminal run (or `settling = false` limbo) attached to
            // a deleted session just because the run-file write failed.
            tracing::warn!(
                "retiring settlement could not be persisted after tombstone; settling in memory: {error}"
            );
            self.settle_after_journal_failure_in_memory(
                &run,
                &outcome,
                retirement_error.as_deref(),
            );
        }
    }

    /// Apply a post-tombstone terminal outcome to memory, watch channels and
    /// subscribers when the journal batch for that settlement could not be
    /// written. Session `running` flags and asks are reconciled the same way
    /// the staged transition would have reconciled them.
    fn settle_after_journal_failure_in_memory(
        &self,
        run: &RunId,
        outcome: &RunOutcome,
        retirement_error: Option<&str>,
    ) -> Option<RunRecord> {
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return None;
        }
        {
            let entry = state.runs.get_mut(run)?;
            if entry.record.is_terminal() {
                return Some(entry.record.clone());
            }
            let mut record = settled_record(&entry.record, outcome);
            if let Some(error) = retirement_error
                && record.error.is_none()
            {
                record.error = Some(error.to_string());
            }
            entry.record = record.clone();
            entry.settling = false;
            entry.prompt_sending = false;
        }
        let record = state.runs.get(run).map(|entry| entry.record.clone())?;
        let mut updates = StateUpdates::default();
        updates.settled(record.clone());
        clear_session_running_after_settle(&mut state, &record, &mut updates);
        withdraw_asks_for_settled_run(&mut state, &record, &mut updates);
        publish_events(&mut state, &updates.events);
        for (run_id, watch_record) in &updates.watches {
            if let Some(entry) = state.runs.get(run_id) {
                let _ = entry.watch.send_replace(watch_record.clone());
            }
        }
        Some(record)
    }

    async fn settle_run(
        &self,
        run: &RunId,
        outcome: RunOutcome,
        retire_created: bool,
    ) -> Result<RunRecord, ServiceError> {
        let mut retire = None;
        let mut wait = false;
        let initial = self
            .transact(|state, updates| {
                let Some(entry) = state.runs.get(run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(Some(entry.record.clone()));
                }
                if state.phase != ServicePhase::Open {
                    // Clean stop preserves the active run; a late drive-path
                    // settlement must not rewrite it terminal.
                    return Ok(Some(entry.record.clone()));
                }
                if entry.settling {
                    wait = true;
                    return Ok(None);
                }
                let should_retire = entry.record.session_created_by_run
                    && entry.record.session.is_some()
                    && (entry.record.background || retire_created);
                if should_retire {
                    let session = entry.record.session.clone().expect("session was checked");
                    retire = Some((
                        entry.record.harness.clone(),
                        entry.record.directory.clone(),
                        session,
                    ));
                    state.runs.get_mut(run).expect("run was looked up").settling = true;
                    return Ok(None);
                }
                let record = settled_record(&entry.record, &outcome);
                let entry = state.runs.get_mut(run).expect("run was looked up");
                entry.record = record.clone();
                entry.settling = false;
                updates.settled(record.clone());
                clear_session_running_after_settle(state, &record, updates);
                withdraw_asks_for_settled_run(state, &record, updates);
                Ok(Some(record))
            })
            .await;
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
        let settled = self
            .transact(|state, updates| {
                let Some(entry) = state.runs.get(run) else {
                    return Err(ServiceError::UnknownRun(run.clone()));
                };
                if entry.record.is_terminal() {
                    return Ok(entry.record.clone());
                }
                if state.phase != ServicePhase::Open {
                    return Ok(entry.record.clone());
                }
                let mut record = settled_record(&entry.record, &outcome);
                if let Some(error) = &retirement_error
                    && record.error.is_none()
                {
                    record.error = Some(error.clone());
                }
                let entry = state.runs.get_mut(run).expect("run was looked up");
                entry.record = record.clone();
                entry.settling = false;
                updates.settled(record.clone());
                clear_session_running_after_settle(state, &record, updates);
                withdraw_asks_for_settled_run(state, &record, updates);
                Ok(record)
            })
            .await;
        match settled {
            Ok(record) => Ok(record),
            Err(error) => {
                tracing::warn!(
                    "retiring settlement for run {run} could not be persisted after tombstone; settling in memory: {error}"
                );
                self.settle_after_journal_failure_in_memory(
                    run,
                    &outcome,
                    retirement_error.as_deref(),
                )
                .ok_or(error)
            }
        }
    }

    async fn retire_session(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
    ) -> Option<String> {
        self.retire_session_with_timeout(harness, directory, session, RETIRE_DELETE_TIMEOUT)
            .await
    }

    async fn retire_session_with_timeout(
        &self,
        harness: &HarnessId,
        directory: Option<&Path>,
        session: &SessionId,
        delete_timeout: Duration,
    ) -> Option<String> {
        let harness = harness.clone();
        let session = session.clone();
        if let Err(error) = self
            .transact(|state, updates| {
                if state.phase != ServicePhase::Open {
                    return Err(ServiceError::Shutdown);
                }
                if let Some(event) = tombstone_session(state, &harness, &session) {
                    updates.event(RuntimeEvent::Session(event));
                }
                let ask_keys: Vec<AskKey> = state
                    .asks
                    .iter()
                    .filter(|(_, entry)| {
                        entry.record.harness == harness && entry.record.session == session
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
                Ok(())
            })
            .await
        {
            return Some(error.to_string());
        }
        let key = instance_key_for(&self.shared.registry, &harness, directory);
        self.shared
            .run_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(key.clone(), session.clone()));
        let handle = {
            let state = lock_state(&self.shared);
            state
                .instances
                .get(&key)
                .map(|entry| Arc::clone(&entry.handle))
        };
        let handle = handle?;
        let session_for_delete = session.clone();
        let valid = Arc::new(AtomicBool::new(true));
        let worker_valid = Arc::clone(&valid);
        let result = tokio::time::timeout(
            delete_timeout,
            tokio::task::spawn_blocking(move || {
                let mut adapter = lock_harness(&handle);
                if !worker_valid.load(Ordering::SeqCst) {
                    return Err(HarnessError::Unavailable(
                        "session delete superseded before reaching harness".into(),
                    ));
                }
                adapter.delete_session(&session_for_delete)
            }),
        )
        .await;
        match result {
            Ok(joined) => match joined {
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
            },
            Err(_) => {
                valid.store(false, Ordering::SeqCst);
                let message = format!(
                    "session retirement timed out after {} ms deleting {session}",
                    delete_timeout.as_millis()
                );
                tracing::warn!("{message}");
                Some(message)
            }
        }
    }

    async fn interrupt_session(
        &self,
        handle: &HarnessHandle,
        session: &SessionId,
        valid: Arc<AtomicBool>,
    ) -> Result<(), HarnessError> {
        let handle = Arc::clone(handle);
        let session = session.clone();
        tokio::task::spawn_blocking(move || {
            let mut adapter = lock_harness(&handle);
            // Check AFTER acquiring the adapter lock: dropping JoinHandle on
            // outer timeout detaches the task, and a detached closure that
            // reaches the adapter later would abort a NEWER turn.
            if !valid.load(Ordering::SeqCst) {
                return Err(HarnessError::Unavailable(
                    "interrupt superseded before reaching harness".into(),
                ));
            }
            adapter.interrupt(&session)
        })
        .await
        .map_err(|error| {
            HarnessError::Unavailable(format!("harness interrupt task failed: {error}"))
        })?
    }

    /// Issue the adapter interrupt with a bounded outer wait and an invalidation
    /// flag so a timed-out task can never send `/abort` after the timeout. Never
    /// hold `journal_gate` (or `state`) across the HTTP interrupt: every SSE
    /// persistence transaction on the service shares `journal_gate`. Any
    /// failure is recorded in the in-memory `interrupt_error` slot under a brief
    /// state lock, and only while the run is still nonterminal.
    async fn interrupt_session_with_error(
        &self,
        run: &RunId,
        handle: &HarnessHandle,
        session: &SessionId,
    ) -> Result<(), String> {
        if self.is_shutdown() {
            return Err("runtime is closing".into());
        }
        let wait = self
            .shared
            .config
            .cancel_settle_timeout
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(1));
        let valid = Arc::new(AtomicBool::new(true));
        let worker_valid = Arc::clone(&valid);
        let interrupted =
            match tokio::time::timeout(wait, self.interrupt_session(handle, session, worker_valid))
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    valid.store(false, Ordering::SeqCst);
                    Err(HarnessError::Unavailable(format!(
                        "harness interrupt did not answer within {} ms",
                        wait.as_millis()
                    )))
                }
            };
        match interrupted {
            Ok(()) => {
                tracing::info!("interrupt issued for run {run} session {session}");
                Ok(())
            }
            Err(error) => {
                let message = ServiceError::from(error).to_string();
                tracing::warn!("interrupt for run {run} session {session} failed: {message}");
                let mut state = lock_state(&self.shared);
                if let Some(entry) = state.runs.get_mut(run)
                    && !entry.record.is_terminal()
                {
                    entry.interrupt_error = Some(message.clone());
                }
                Err(message)
            }
        }
    }

    fn spawn_cancel_worker(&self, run: &RunId, handle: &HarnessHandle, session: &SessionId) {
        let service = self.clone();
        let run = run.clone();
        let handle = Arc::clone(handle);
        let session = session.clone();
        tokio::spawn(async move {
            service.cancel_worker(&run, &handle, &session).await;
        });
    }

    /// Issue the interrupt for a cancelled run, then settle it within the
    /// bounded wait even when the adapter's terminal event never arrives.
    async fn cancel_worker(&self, run: &RunId, handle: &HarnessHandle, session: &SessionId) {
        let cancel_started = Instant::now();
        let interrupt = self
            .interrupt_session_with_error(run, handle, session)
            .await;
        self.settle_cancel_bounded(run, handle, session, interrupt.is_ok(), cancel_started)
            .await;
    }

    /// Bounded post-interrupt settle loop. `started` is captured before the
    /// interrupt attempt so `cancel_settle_timeout` budgets the whole cancel
    /// operation (interrupt + confirmation) instead of restarting per phase.
    async fn settle_cancel_bounded(
        &self,
        run: &RunId,
        handle: &HarnessHandle,
        session: &SessionId,
        interrupt_ok: bool,
        started: Instant,
    ) {
        let interval = self
            .shared
            .config
            .probe_interval
            .max(Duration::from_millis(1));
        let timeout = self.shared.config.cancel_settle_timeout;
        let request = match self.get_run(run).await {
            Ok(record) => recovery_observation_request(&record),
            Err(_) => return,
        };
        let grace = CANCEL_CONFIRM_GRACE.min(timeout);
        let mut quiet_probes = 0u32;
        loop {
            if self.is_shutdown() {
                return;
            }
            let record = match self.get_run(run).await {
                Ok(record) => record,
                Err(_) => return,
            };
            if record.is_terminal() {
                return;
            }
            if started.elapsed() >= timeout {
                tracing::warn!(
                    "cancel for run {run} reached the bounded settle wait; settling cancelled"
                );
                let error = if interrupt_ok {
                    Some(
                        "cancel settled after the bounded wait; the harness did not confirm the turn stopped"
                            .into(),
                    )
                } else {
                    None
                };
                // A failed abort plus no stop evidence leaves the server turn
                // possibly live; the same transaction settles the run and holds
                // the session until real stop evidence arrives.
                let _ = self
                    .settle_probed_run_inner(run, RunOutcome::Cancelled { error }, !interrupt_ok)
                    .await;
                return;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            let tick = match tokio::time::timeout(
                remaining.max(Duration::from_millis(10)),
                self.probe_run_turn(handle, session, &request),
            )
            .await
            {
                Ok(tick) => tick,
                // A slow read-only probe is treated like an occupied adapter;
                // its late result is dropped and the budget check still runs.
                Err(_) => RunProbeTick::Busy,
            };
            match tick {
                RunProbeTick::Busy => {
                    // The adapter lock is still busy; the grace/timeout check
                    // below still bounds the wait.
                }
                RunProbeTick::Unsupported => {
                    // No live probe exists for this adapter. An accepted
                    // interrupt settles at the grace; a failed one at the
                    // fallback bound, never by silently returning and leaving
                    // the run nonterminal forever.
                }
                RunProbeTick::Error(error) => {
                    tracing::warn!("cancel probe for run {run} failed: {error}");
                }
                RunProbeTick::Observation(observation) => match observation {
                    TurnObservation::Completed { .. }
                    | TurnObservation::MissingSession
                    | TurnObservation::NeverAccepted => {
                        tracing::info!("cancel for run {run} confirmed the turn stopped");
                        let _ = self
                            .settle_probed_run(run, RunOutcome::Cancelled { error: None })
                            .await;
                        return;
                    }
                    TurnObservation::Waiting { .. }
                    | TurnObservation::Active { .. }
                    | TurnObservation::Indeterminate { .. }
                    | TurnObservation::IdleWithPrompt { .. } => {
                        // `IdleWithPrompt` is not sole stop proof: a session
                        // with a stale prompt row can report it while an old
                        // turn is winding down. It counts as a quiet probe so
                        // an accepted abort still settles at grace / 2 quiet
                        // probes, while a failed abort waits for the timeout.
                        quiet_probes += 1;
                        if interrupt_ok && quiet_probes >= 2 {
                            tracing::info!(
                                "cancel for run {run}: interrupt accepted and terminal evidence is not arriving; settling cancelled"
                            );
                            let _ = self
                                .settle_probed_run(run, RunOutcome::Cancelled { error: None })
                                .await;
                            return;
                        }
                    }
                },
            }
            if interrupt_ok && started.elapsed() >= grace {
                tracing::info!(
                    "cancel for run {run}: interrupt accepted; settling cancelled at the confirmation grace"
                );
                let _ = self
                    .settle_probed_run(run, RunOutcome::Cancelled { error: None })
                    .await;
                return;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            tokio::time::sleep(interval.min(remaining).max(Duration::from_millis(1))).await;
        }
    }

    fn run_cancel_requested(&self, run: &RunId) -> bool {
        let state = lock_state(&self.shared);
        state
            .runs
            .get(run)
            .is_some_and(|entry| entry.record.cancel_requested)
    }

    async fn reconcile_asks_now(&self) -> Result<(), ServiceError> {
        let actions = self
            .transact(|state, updates| Ok(reconcile_run_asks(state, updates)))
            .await?;
        self.handle_run_actions(actions).await;
        Ok(())
    }

    async fn drive_run(&self, run_id: RunId, plan: RunPlan) {
        enum EarlyDecision {
            Continue,
            Cancel,
            Stop,
        }
        let early = self
            .transact(|state, updates| {
                let Some(entry) = state.runs.get(&run_id) else {
                    return Ok(EarlyDecision::Stop);
                };
                if entry.record.cancel_requested {
                    return Ok(EarlyDecision::Cancel);
                }
                if entry.record.state == RunState::Queued {
                    let mut next = entry.record.clone();
                    next.state = RunState::Running;
                    next.updated_ms = now_ms();
                    let entry = state.runs.get_mut(&run_id).expect("run was looked up");
                    entry.record = next.clone();
                    updates.updated(next);
                }
                Ok(EarlyDecision::Continue)
            })
            .await;
        match early {
            Ok(EarlyDecision::Continue) => {}
            Ok(EarlyDecision::Cancel) => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Cancelled { error: None }, false)
                    .await;
                return;
            }
            Ok(EarlyDecision::Stop) => return,
            Err(error) => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Failed(error.to_string()), false)
                    .await;
                return;
            }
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
                let bound = self
                    .transact(|state, updates| {
                        let Some(entry) = state.runs.get(&run_id) else {
                            return Ok(false);
                        };
                        if entry.record.is_terminal() || entry.settling {
                            return Ok(false);
                        }
                        let mut next = entry.record.clone();
                        next.session = Some(session.clone());
                        next.session_ownership = Some(created.ownership);
                        next.session_created_by_run = true;
                        next.updated_ms = now_ms();
                        let entry = state.runs.get_mut(&run_id).expect("run was looked up");
                        entry.record = next.clone();
                        updates.updated(next);
                        Ok(true)
                    })
                    .await;
                let bound = match bound {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        // The run settled while its session was being created
                        // (a cancel can now settle an unsent run immediately):
                        // retire the session this run just created so the GUI
                        // never sees an orphaned empty chat.
                        let _ = self
                            .retire_session(&plan.harness, plan.directory.as_deref(), &created.id)
                            .await;
                        return;
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = bound {
                    let _ = self
                        .transact(|state, updates| {
                            if let Some(event) =
                                tombstone_session(state, &plan.harness, &created.id)
                            {
                                updates.event(RuntimeEvent::Session(event));
                            }
                            Ok(())
                        })
                        .await;
                    let _ = self
                        .settle_run(
                            &run_id,
                            RunOutcome::Interrupted {
                                error: Some(error.to_string()),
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

        let handle = match self
            .ensure_started(plan.key.clone(), StartIntent::Launch)
            .await
        {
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

        let commit = self
            .transact(|state, _updates| Ok(commit_send(state, &run_id, &plan.key)))
            .await;
        let (send_abort, prompt_taken) = match commit {
            Ok(SendCommit::Skip) => return,
            Ok(SendCommit::Cancel) => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Cancelled { error: None }, true)
                    .await;
                return;
            }
            Ok(SendCommit::Stop) => {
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
            Ok(SendCommit::Shutdown) => return,
            Ok(SendCommit::Send) => self.live_send_flags(&run_id),
            Err(error) => {
                let _ = self
                    .settle_run(&run_id, RunOutcome::Failed(error.to_string()), true)
                    .await;
                return;
            }
        };

        let send_session = session.clone();
        let send_handle = Arc::clone(&handle);
        let send_result = tokio::task::spawn_blocking(move || {
            let mut harness = lock_harness(&send_handle);
            if send_abort.load(Ordering::SeqCst) {
                return SendOutcome::Skipped;
            }
            let sent = harness.send_prompt(&send_session, adapter_prompt);
            if sent.is_ok() {
                prompt_taken.store(true, Ordering::SeqCst);
            }
            SendOutcome::Sent(sent)
        })
        .await;
        let send_outcome = match send_result {
            Ok(outcome) => outcome,
            Err(error) => SendOutcome::Sent(Err(HarnessError::Unavailable(format!(
                "harness send prompt task failed: {error}"
            )))),
        };
        let outcome_for_txn = send_outcome.clone();
        let after_send = match self
            .transact(|state, _updates| Ok(apply_after_send(state, &run_id, &outcome_for_txn)))
            .await
        {
            Ok(follow_up) => follow_up,
            Err(error) => {
                // The prompt is already in flight. Keep observing in memory
                // even if the sent fact could not be journalled; the next
                // successful run-file write catches the record up.
                tracing::warn!("sent fact could not be persisted; continuing in memory: {error}");
                let _gate = self.shared.journal_gate.lock().await;
                let mut state = lock_state(&self.shared);
                apply_after_send(&mut state, &run_id, &send_outcome)
            }
        };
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
                    self.spawn_cancel_worker(&run_id, &handle, &session);
                }
                self.spawn_active_probe(&run_id, &handle);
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

    /// A status poll must answer while an adapter is busy inside a long
    /// model/session call. Waiting on the instance lock turns the whole door
    /// into timeouts and makes Stop/Steer unreachable during opencode v1
    /// catalog loads.
    #[tokio::test]
    async fn a_busy_adapter_does_not_block_harness_status() {
        use crate::harness::test_support::FakeHarness;
        use std::sync::Mutex as StdMutex;

        let service = scratch_service(HarnessRegistry::builtin());
        let handle: HarnessHandle = Arc::new(StdMutex::new(
            Box::new(FakeHarness::new("opencode-v2")) as Box<dyn Harness>,
        ));
        {
            let mut state = lock_state(&service.shared);
            state.instances.insert(
                (HarnessId::new("opencode-v2"), None),
                RunningInstance {
                    handle: Arc::clone(&handle),
                    pump: None,
                },
            );
        }
        // Hold the adapter the way a long catalog call would.
        let (locked_tx, locked_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let held = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().expect("adapter lock");
            let _ = locked_tx.send_blocking(());
            let _ = release_rx.recv_blocking();
        });
        locked_rx.recv().await.expect("holder took the lock");

        let metadata = tokio::time::timeout(Duration::from_millis(500), service.harnesses())
            .await
            .expect("harness status must not wait for the busy adapter")
            .expect("harness metadata");
        let tracked = metadata
            .iter()
            .find(|metadata| metadata.id == HarnessId::new("opencode-v2"))
            .expect("opencode-v2 metadata");
        assert_eq!(
            tracked.health.state,
            crate::harness::HealthState::Ready,
            "a tracked busy instance still reports alive instead of timing out"
        );

        release_tx.send(()).await.expect("release holder");
        holder.join().expect("holder joins");
    }

    /// Cancel must not wait behind a long adapter operation. The run records
    /// cancel intent at once; the interrupt worker advances as soon as the
    /// adapter lock frees, instead of turning Stop into a door timeout.
    #[tokio::test]
    async fn cancel_returns_while_a_busy_adapter_holds_the_instance() {
        use crate::harness::test_support::FakeHarness;
        use std::sync::Mutex as StdMutex;

        let (service, id) = send_race_state(ServicePhase::Open);
        let handle: HarnessHandle = Arc::new(StdMutex::new(
            Box::new(FakeHarness::new("fake")) as Box<dyn Harness>
        ));
        let key = (HarnessId::new("fake"), None);
        {
            let mut state = lock_state(&service.shared);
            state.runs.get_mut(&id).expect("run").record.sent = true;
            state.runs.get_mut(&id).expect("run").prompt_sending = false;
            state.instances.insert(
                key,
                RunningInstance {
                    handle: Arc::clone(&handle),
                    pump: None,
                },
            );
        }
        let (locked_tx, locked_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let held = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().expect("adapter lock");
            let _ = locked_tx.send_blocking(());
            let _ = release_rx.recv_blocking();
        });
        locked_rx.recv().await.expect("holder took the lock");

        let record = tokio::time::timeout(Duration::from_millis(500), service.cancel_run(&id))
            .await
            .expect("cancel must not wait for the busy adapter")
            .expect("cancel result");
        assert!(record.cancel_requested, "cancel intent is recorded");
        assert!(
            !record.is_terminal(),
            "the running turn has not settled yet"
        );

        release_tx.send(()).await.expect("release holder");
        holder.join().expect("holder joins");
    }

    /// A cancel answer does not wait for a slow adapter interrupt. The worker
    /// issues it in the background, so a harness RPC slower than the client
    /// call timeout cannot tear down the GUI connection at Stop.
    #[tokio::test]
    async fn cancel_returns_while_a_slow_interrupt_is_still_in_flight() {
        use crate::harness::test_support::{FakeHarness, FakeInterruptGate};
        use std::sync::Mutex as StdMutex;

        let (service, id) = send_race_state(ServicePhase::Open);
        let (entered_tx, entered_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let handle: HarnessHandle = Arc::new(StdMutex::new(Box::new(
            FakeHarness::new("fake").with_interrupt_gate(FakeInterruptGate {
                entered: entered_tx,
                release: release_rx,
            }),
        ) as Box<dyn Harness>));
        let key = (HarnessId::new("fake"), None);
        {
            let mut state = lock_state(&service.shared);
            state.runs.get_mut(&id).expect("run").record.sent = true;
            state.runs.get_mut(&id).expect("run").prompt_sending = false;
            state
                .instances
                .insert(key, RunningInstance { handle, pump: None });
        }

        let record = tokio::time::timeout(Duration::from_millis(500), service.cancel_run(&id))
            .await
            .expect("cancel must not wait for a slow interrupt")
            .expect("cancel result");
        assert!(record.cancel_requested, "cancel intent is recorded");
        assert!(!record.is_terminal());
        tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("the interrupt worker entered the adapter")
            .expect("entered signal");
        let _ = release_tx.send(()).await;
    }

    #[test]
    fn passive_health_connection_and_catalog_events_do_not_count_as_idle_activity() {
        for event in [
            HarnessEvent::Connected,
            HarnessEvent::Reconnecting { attempt: 1 },
            HarnessEvent::Disconnected { reason: None },
            HarnessEvent::Exited,
            HarnessEvent::Health(HarnessHealth::ready()),
            HarnessEvent::ModelsLoaded { models: Vec::new() },
            HarnessEvent::AgentsLoaded { agents: Vec::new() },
            HarnessEvent::CommandsLoaded {
                directory: None,
                commands: Vec::new(),
            },
            HarnessEvent::SkillsLoaded {
                directory: None,
                skills: Vec::new(),
            },
        ] {
            assert!(
                !event_counts_as_activity(&event),
                "passive event {event:?} must not reset the idle clock"
            );
        }
        for event in [
            HarnessEvent::SessionCreated {
                session: SessionId::new("s-idle"),
                title: None,
                parent: None,
                agent: None,
            },
            HarnessEvent::SessionChanged {
                session: SessionId::new("s-idle"),
                title: Some("renamed".into()),
                parent: None,
                agent: None,
            },
            HarnessEvent::SessionDeleted {
                session: SessionId::new("s-idle"),
            },
            HarnessEvent::SessionStatus {
                session: SessionId::new("s-idle"),
                state: SessionState::Idle,
            },
            HarnessEvent::Todos {
                session: SessionId::new("s-idle"),
                todos: Vec::new(),
            },
            HarnessEvent::Error {
                session: None,
                message: "server error".into(),
                retryable: false,
            },
        ] {
            assert!(
                event_counts_as_activity(&event),
                "user/turn/session event {event:?} must reset the idle clock"
            );
        }
    }

    #[tokio::test]
    async fn stale_events_are_dropped_when_untracked_or_closing() {
        let service = scratch_service(HarnessRegistry::new());
        let events = service.subscribe();
        let key = (HarnessId::new("fake"), None);
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionCreated {
                    session: SessionId::new("ghost"),
                    title: Some("Ghost".into()),
                    parent: None,
                    agent: None,
                },
            )
            .await;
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
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionCreated {
                    session: SessionId::new("ghost-2"),
                    title: Some("Ghost 2".into()),
                    parent: None,
                    agent: None,
                },
            )
            .await;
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
        let lifecycle = service.shared.lifecycle.write().await;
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

    fn send_race_state(phase: ServicePhase) -> (RuntimeService, RunId) {
        let service = scratch_service(HarnessRegistry::new());
        let id = RunId::new("run-send-race");
        let record = RunRecord {
            id: id.clone(),
            state: RunState::Running,
            owner: RunOwnership::Runtime,
            harness: HarnessId::new("fake"),
            model: None,
            variant: None,
            agent: None,
            directory: None,
            session: Some(SessionId::new("s-race")),
            session_ownership: Some(SessionOwnership::Runtime),
            new_session: NewSession::default(),
            prompt: Prompt::default(),
            prompt_fingerprint: "fp".into(),
            idempotency_key: None,
            recovery_attempts: 0,
            last_progress: None,
            accepted: false,
            sent: false,
            session_created_by_run: false,
            background: false,
            cancel_requested: false,
            result: None,
            error: None,
            created_ms: 1,
            updated_ms: 1,
        };
        let (watch, _) = watch::channel(record.clone());
        let entry = RunEntry {
            record,
            watch,
            task: None,
            turn: TurnTracker::default(),
            send_abort: Arc::new(AtomicBool::new(false)),
            prompt_sending: true,
            prompt_taken: Arc::new(AtomicBool::new(false)),
            awaiting_turn_start: false,
            interrupt_error: None,
            idle_seen: false,
            interrupt_issued: false,
            suppress_next_busy_interrupt: false,
            settling: false,
            held_waiting: false,
        };
        {
            let mut state = lock_state(&service.shared);
            state.phase = phase;
            state.runs.insert(id.clone(), entry);
        }
        (service, id)
    }

    /// The send commits in a copied state; the flag its worker reads must be
    /// the live run's, or a Stop between the commit and the send is not heard.
    #[tokio::test]
    async fn a_cancel_after_the_send_commit_reaches_the_sender() {
        use crate::harness::test_support::FakeHarness;
        use std::sync::Mutex as StdMutex;

        let (service, id) = send_race_state(ServicePhase::Open);
        let key = (HarnessId::new("fake"), None);
        let handle: HarnessHandle = Arc::new(StdMutex::new(
            Box::new(FakeHarness::new("fake")) as Box<dyn Harness>
        ));
        {
            let mut state = lock_state(&service.shared);
            state.runs.get_mut(&id).expect("run").prompt_sending = false;
            state
                .instances
                .insert(key.clone(), RunningInstance { handle, pump: None });
        }
        let commit = service
            .transact(|state, _updates| Ok(commit_send(state, &id, &key)))
            .await
            .expect("commit");
        assert!(matches!(commit, SendCommit::Send));
        let sender_flag = service.live_send_abort(&id);
        assert!(!sender_flag.load(Ordering::SeqCst));
        service.cancel_run(&id).await.expect("cancel");
        assert!(sender_flag.load(Ordering::SeqCst));
        assert!(
            service
                .live_send_abort(&RunId::new("run-gone"))
                .load(Ordering::SeqCst),
            "a run that is gone sends nothing"
        );
    }

    /// Recovery can leave a run waiting on an ask it could not read back. News
    /// that says nothing about the turn must not turn it into a running one.
    #[tokio::test]
    async fn a_held_waiting_run_resumes_only_when_its_turn_moves() {
        use super::slow_start_tests::{probe_run_state, probe_service};
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_secs(60), Duration::from_millis(200));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        {
            let mut state = lock_state(&service.shared);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.record.state = RunState::Waiting;
            entry.held_waiting = true;
        }
        let key = (HarnessId::new("fake"), None);
        let session = SessionId::new("s-probe");
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionChanged {
                    session: session.clone(),
                    title: Some("Renamed".into()),
                    parent: None,
                    agent: None,
                },
            )
            .await;
        assert_eq!(
            service.get_run(&id).await.expect("run").state,
            RunState::Waiting
        );
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionStatus {
                    session,
                    state: SessionState::Busy,
                },
            )
            .await;
        assert_eq!(
            service.get_run(&id).await.expect("run").state,
            RunState::Running
        );
    }

    /// A stopped turn's question has nobody left to hear the answer.
    #[tokio::test]
    async fn a_cancelled_turn_takes_its_pending_ask_with_it() {
        use super::slow_start_tests::{probe_run_state, probe_service};
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_secs(60), Duration::from_secs(5));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        let key = (HarnessId::new("fake"), None);
        let session = SessionId::new("s-probe");
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::QuestionAsked {
                    request: crate::harness::FormRequest {
                        id: "q1".into(),
                        session: session.clone(),
                        title: "Go on?".into(),
                        fields: Vec::new(),
                    },
                },
            )
            .await;
        assert_eq!(service.pending_asks().await.expect("asks").len(), 1);
        service.cancel_run(&id).await.expect("cancel");
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionStatus {
                    session,
                    state: SessionState::Idle,
                },
            )
            .await;
        let record = tokio::time::timeout(Duration::from_secs(3), service.wait_run(&id))
            .await
            .expect("settles")
            .expect("record");
        assert_eq!(record.state, RunState::Cancelled);
        assert!(service.pending_asks().await.expect("asks").is_empty());
    }

    #[tokio::test]
    async fn closing_preserves_a_run_across_the_send_commit_gate() {
        let (service, id) = send_race_state(ServicePhase::Closing);
        let key = (HarnessId::new("fake"), None);
        let mut state = lock_state(&service.shared);
        assert!(
            matches!(commit_send(&mut state, &id, &key), SendCommit::Shutdown),
            "Closing refuses the send commit without settling the run"
        );
        let outcome = SendOutcome::Skipped;
        let follow = apply_after_send(&mut state, &id, &outcome);
        assert!(
            matches!(follow, SendFollowUp::Skip),
            "a skipped send during Closing is preserved, never Interrupted"
        );
        assert_eq!(state.runs[&id].record.state, RunState::Running);
        assert!(state.runs[&id].record.error.is_none());
        assert!(!state.runs[&id].prompt_sending);
    }

    #[tokio::test]
    async fn closing_preserves_a_run_when_an_in_flight_send_returns_an_error_or_succeeds() {
        for outcome in [
            SendOutcome::Sent(Err(HarnessError::Unavailable("stopped".into()))),
            SendOutcome::Skipped,
        ] {
            let (service, id) = send_race_state(ServicePhase::Closing);
            let mut state = lock_state(&service.shared);
            let follow = apply_after_send(&mut state, &id, &outcome);
            assert!(
                matches!(follow, SendFollowUp::Skip),
                "Closing preserves the run instead of settling an in-flight send result"
            );
            let entry = &state.runs[&id];
            assert_eq!(entry.record.state, RunState::Running);
            assert!(entry.record.error.is_none());
            assert!(!entry.record.is_terminal());
        }
        let (service, id) = send_race_state(ServicePhase::Closing);
        let mut state = lock_state(&service.shared);
        let follow = apply_after_send(&mut state, &id, &SendOutcome::Sent(Ok(())));
        assert!(
            matches!(follow, SendFollowUp::Skip),
            "a successful in-flight send during Closing records progress but no follow-up"
        );
        let entry = &state.runs[&id];
        assert_eq!(entry.record.state, RunState::Running);
        assert!(entry.record.sent, "the sent fact is durable progress");
    }

    #[tokio::test]
    async fn exit_clears_running_rows_without_a_directory_but_keeps_other_workspaces() {
        let service = scratch_service(HarnessRegistry::new());
        let harness = HarnessId::new("workspace-harness");
        let summary = |id: &str, directory: Option<PathBuf>| crate::harness::SessionSummary {
            id: SessionId::new(id),
            title: id.into(),
            parent: None,
            directory,
            updated_ms: 1,
            created_ms: 1,
            running: false,
            origin: None,
        };
        let mut state = lock_state(&service.shared);
        state
            .sessions
            .record_summary(&harness, summary("no-directory", None), None);
        state.sessions.record_summary(
            &harness,
            summary("other-workspace", Some(PathBuf::from("other-workspace"))),
            Some(PathBuf::from("other-workspace")),
        );
        for id in ["no-directory", "other-workspace"] {
            state.sessions.record_event(
                &harness,
                None,
                &HarnessEvent::SessionStatus {
                    session: SessionId::new(id),
                    state: SessionState::Busy,
                },
            );
        }
        let workspace: InstanceKey = (harness.clone(), Some(PathBuf::from("this-workspace")));
        let mut updates = StateUpdates::default();
        clear_running_sessions_for_instance(&mut state, &workspace, &mut updates);
        assert!(
            !state
                .sessions
                .get(&harness, &SessionId::new("no-directory"))
                .expect("no-directory row")
                .running,
            "a running row with no directory belongs to the exited workspace instance"
        );
        assert!(
            state
                .sessions
                .get(&harness, &SessionId::new("other-workspace"))
                .expect("other-workspace row")
                .running,
            "a row naming another workspace is served by another managed child"
        );
        assert!(
            updates.events.iter().any(|event| matches!(
                event,
                RuntimeEvent::Session(SessionEvent::Updated(record))
                    if record.id == SessionId::new("no-directory") && !record.running
            )),
            "the cleared row is published as a Session update"
        );
    }

    #[tokio::test]
    async fn directory_less_running_row_stays_running_while_another_workspace_run_is_active() {
        let (service, _run) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        let other_handle: HarnessHandle = Arc::new(Mutex::new(Box::new(
            crate::harness::test_support::FakeHarness::new("fake"),
        )));
        let mut state = lock_state(&service.shared);
        state.sessions.record_summary(
            &harness,
            crate::harness::SessionSummary {
                id: session.clone(),
                title: "B chat".into(),
                parent: None,
                directory: None,
                updated_ms: 1,
                created_ms: 1,
                running: false,
                origin: None,
            },
            None,
        );
        state.sessions.record_event(
            &harness,
            None,
            &HarnessEvent::SessionStatus {
                session: session.clone(),
                state: SessionState::Busy,
            },
        );
        state.instances.insert(
            (harness.clone(), Some(PathBuf::from("other-workspace"))),
            RunningInstance {
                handle: other_handle,
                pump: None,
            },
        );
        let exited: InstanceKey = (harness.clone(), Some(PathBuf::from("exited-workspace")));
        let mut updates = StateUpdates::default();
        clear_running_sessions_for_instance(&mut state, &exited, &mut updates);
        assert!(
            state
                .sessions
                .get(&harness, &session)
                .expect("session row")
                .running,
            "another tracked instance plus its active run keeps the directory-less row running"
        );
        assert!(updates.events.is_empty());
        // Once no other tracked instance remains (or the run is no longer
        // active), the directory-less row is safe to clear.
        state
            .instances
            .remove(&(harness.clone(), Some(PathBuf::from("other-workspace"))));
        clear_running_sessions_for_instance(&mut state, &exited, &mut updates);
        assert!(
            !state
                .sessions
                .get(&harness, &session)
                .expect("session row")
                .running,
            "with no other instance the directory-less row is cleared"
        );
    }

    fn stale_running_summary(id: &str) -> crate::harness::SessionSummary {
        crate::harness::SessionSummary {
            id: SessionId::new(id),
            title: id.into(),
            parent: None,
            directory: None,
            updated_ms: 1,
            created_ms: 1,
            running: true,
            origin: None,
        }
    }

    #[tokio::test]
    async fn heal_clears_a_running_row_whose_referenced_run_is_terminal() {
        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        {
            let mut state = lock_state(&service.shared);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("s-race"), None);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("harness-busy"), None);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.record.state = RunState::Failed;
            entry.record.error = Some("send timeout".into());
            entry.prompt_sending = false;
        }

        service
            .heal_orphaned_running_sessions()
            .await
            .expect("heal succeeds");

        assert!(
            !service
                .get_session(&harness, &session)
                .await
                .expect("session row")
                .running,
            "a row referenced only by terminal runs must be cleared"
        );
        assert!(
            service
                .get_session(&harness, &SessionId::new("harness-busy"))
                .await
                .expect("no-run session row")
                .running,
            "a no-run row is harness-reported busy state and stays untouched"
        );
    }

    #[tokio::test]
    async fn orphan_cleanup_keeps_an_active_run_and_clears_a_settling_run() {
        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        {
            let mut state = lock_state(&service.shared);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("s-race"), None);
            let mut updates = StateUpdates::default();
            clear_orphaned_running_sessions(&mut state, &mut updates);
            assert!(
                state.sessions.get(&harness, &session).expect("row").running,
                "a nonterminal run keeps the row running"
            );
            assert!(updates.events.is_empty());

            state.runs.get_mut(&id).expect("run").settling = true;
            clear_orphaned_running_sessions(&mut state, &mut updates);
            assert!(
                !state.sessions.get(&harness, &session).expect("row").running,
                "a settling run has already committed to a terminal outcome"
            );
        }
    }

    #[tokio::test]
    async fn settle_run_clears_the_running_session_row() {
        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        {
            let mut state = lock_state(&service.shared);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("s-race"), None);
        }

        let record = service
            .settle_run(&id, RunOutcome::Failed("send timeout".into()), false)
            .await
            .expect("settle succeeds");
        assert_eq!(record.state, RunState::Failed);
        assert!(
            !service
                .get_session(&harness, &session)
                .await
                .expect("session row")
                .running,
            "settling a failed send must clear the stale running row"
        );
    }

    #[tokio::test]
    async fn recover_clears_an_orphaned_running_row_before_reconciling() {
        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        {
            let mut state = lock_state(&service.shared);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("s-race"), None);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.record.state = RunState::Failed;
            entry.record.error = Some("send timeout".into());
            entry.prompt_sending = false;
        }

        service.recover().await.expect("recovery succeeds");
        assert!(
            !service
                .get_session(&harness, &session)
                .await
                .expect("session row")
                .running,
            "recovery must repair a persisted stale row before reconciling runs"
        );
    }

    #[tokio::test]
    async fn settle_active_runs_clears_the_running_session_row() {
        let (service, _id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        let mut state = lock_state(&service.shared);
        state
            .sessions
            .record_summary(&harness, stale_running_summary("s-race"), None);
        let mut updates = StateUpdates::default();
        let tasks = settle_active_runs(
            &mut state,
            &RunOutcome::Failed("send timeout".into()),
            |_| true,
            &mut updates,
        );
        assert!(tasks.is_empty());
        assert!(
            !state.sessions.get(&harness, &session).expect("row").running,
            "settling every active run must clear the session row"
        );
    }

    #[tokio::test]
    async fn reconcile_clears_the_running_row_when_an_idle_run_settles() {
        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        let mut state = lock_state(&service.shared);
        state
            .sessions
            .record_summary(&harness, stale_running_summary("s-race"), None);
        let entry = state.runs.get_mut(&id).expect("run");
        entry.record.state = RunState::Waiting;
        entry.record.sent = true;
        entry.prompt_sending = false;
        entry.idle_seen = true;
        let mut updates = StateUpdates::default();
        let actions = reconcile_run_asks(&mut state, &mut updates);
        assert!(actions.is_empty());
        assert_eq!(state.runs[&id].record.state, RunState::Completed);
        assert!(
            !state.sessions.get(&harness, &session).expect("row").running,
            "reconciling a completed idle run must clear the session row"
        );
    }

    #[tokio::test]
    async fn harness_session_error_settlement_clears_the_running_row() {
        use crate::harness::test_support::FakeHarness;

        let (service, id) = send_race_state(ServicePhase::Open);
        let harness = HarnessId::new("fake");
        let session = SessionId::new("s-race");
        let key = (harness.clone(), None);
        {
            let mut state = lock_state(&service.shared);
            state
                .sessions
                .record_summary(&harness, stale_running_summary("s-race"), None);
            let handle: HarnessHandle = Arc::new(std::sync::Mutex::new(Box::new(FakeHarness::new(
                "fake",
            ))
                as Box<dyn Harness>));
            state
                .instances
                .insert(key.clone(), RunningInstance { handle, pump: None });
            // A session error settles a run whose prompt was already sent;
            // `send_race_state` defaults to `prompt_sending = true, sent =
            // false` (pre-commit window) where session errors are stale-turn
            // noise rather than this run's failure evidence.
            let entry = state.runs.get_mut(&id).expect("run");
            entry.prompt_sending = false;
            entry.record.sent = true;
        }
        let actions = service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::Error {
                    session: Some(session.clone()),
                    message: "send timeout".into(),
                    retryable: false,
                },
            )
            .await;
        assert!(actions.is_empty());
        assert_eq!(
            service.get_run(&id).await.expect("run").state,
            RunState::Failed
        );
        assert!(
            !service
                .get_session(&harness, &session)
                .await
                .expect("row")
                .running,
            "a session-scoped harness error must clear the session row"
        );
    }

    /// Regression for the real GUI reopen race: an idle dead child is retired
    /// by a brand-new follow-up. That unsent run must survive the synthetic
    /// exit settlement, exactly one replacement must spawn, new prompts must
    /// complete on it, and a wedged old-adapter stop/drop must not delay any
    /// of that (the gate below is released only after the run completes).
    mod gated_dead_child_respawn_tests {
        use super::*;
        use crate::harness::test_support::{FakeHarness, FakeStopGate};
        use crate::harness::{
            HarnessCapabilities, HarnessConfig, HarnessDescriptor, HarnessReattach,
            HarnessRegistry, ManagedChildIdentity, SessionSummary,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        static GATED_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn session_summary(directory: Option<PathBuf>) -> SessionSummary {
            SessionSummary {
                id: SessionId::new("ses-idle-followup"),
                title: "Idle chat".into(),
                parent: None,
                directory,
                updated_ms: 1,
                created_ms: 1,
                running: false,
                origin: None,
            }
        }

        fn gated_factory(config: HarnessConfig) -> Box<dyn Harness> {
            GATED_CALLS.fetch_add(1, Ordering::SeqCst);
            let session = SessionId::new("ses-idle-followup");
            let directory = config.directory.clone();
            let mut fake = FakeHarness::new("workspace-harness")
                .seed_session(session_summary(directory.clone()));
            if let Some(directory) = directory {
                fake = fake.scoped(directory);
            }
            Box::new(fake.scripted(vec![
                HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                },
                HarnessEvent::SessionStatus {
                    session,
                    state: SessionState::Idle,
                },
            ]))
        }

        #[tokio::test]
        async fn new_followup_survives_dead_exit_and_spawns_once_while_old_teardown_blocks() {
            GATED_CALLS.store(0, Ordering::SeqCst);
            let harness = HarnessId::new("workspace-harness");
            let directory = PathBuf::from("gated-workspace");
            let key: InstanceKey = (harness.clone(), Some(directory.clone()));
            let mut registry = HarnessRegistry::new();
            registry
                .register(HarnessDescriptor {
                    id: harness.clone(),
                    label: "workspace harness",
                    default_executable: "fake",
                    connection: ConnectionKind::Managed,
                    scope: InstanceScope::Workspace,
                    capabilities: HarnessCapabilities::NONE,
                    launch: None,
                    factory: Some(gated_factory),
                })
                .expect("descriptor registers");
            let root = std::env::temp_dir().join(format!(
                "warp-agent-gated-dead-child-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|time| time.as_nanos())
                    .unwrap_or(0)
            ));
            let service = RuntimeService::with_paths(registry, RuntimePaths::under(root));

            let (entered_tx, entered_rx) = async_channel::bounded::<()>(1);
            let (release_tx, release_rx) = async_channel::bounded::<()>(1);
            let dead_identity = ManagedChildIdentity {
                pid: u32::MAX - 1,
                start_time: 7,
                argv: vec![
                    "workspace-harness".into(),
                    "serve".into(),
                    "--hostname".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "1".into(),
                ],
                executable: None,
                cwd: None,
            };
            let old_fake = FakeHarness::new("workspace-harness")
                .scoped(directory.clone())
                .with_managed_child(HarnessReattach {
                    base_url: "http://127.0.0.1:1".into(),
                    identity: dead_identity,
                })
                .with_stop_gate(FakeStopGate {
                    entered: entered_tx,
                    release: release_rx,
                });
            let old_handle: HarnessHandle =
                Arc::new(Mutex::new(Box::new(old_fake) as Box<dyn Harness>));
            {
                let mut state = lock_state(&service.shared);
                state.sessions.record_summary(
                    &harness,
                    session_summary(Some(directory.clone())),
                    Some(directory.clone()),
                );
                state.instances.insert(
                    key.clone(),
                    RunningInstance {
                        handle: old_handle,
                        pump: None,
                    },
                );
            }
            assert!(
                service
                    .running_harnesses()
                    .await
                    .expect("running")
                    .is_empty(),
                "the dead child is already hidden from status before the follow-up"
            );
            assert_eq!(
                service
                    .health(&harness, Some(&directory))
                    .await
                    .expect("health")
                    .state,
                crate::harness::HealthState::Unavailable
            );

            let submitted = service
                .submit_prompt(RunPromptRequest::follow_up(
                    harness.clone(),
                    Some(directory.clone()),
                    SessionId::new("ses-idle-followup"),
                    Prompt {
                        text: "follow-up after idle child died".into(),
                        ..Prompt::default()
                    },
                ))
                .await
                .expect("brand-new follow-up accepted");
            let finished =
                tokio::time::timeout(Duration::from_secs(5), service.wait_run(&submitted.id))
                    .await
                    .expect("the fresh spawn must not wait for the blocked old-adapter stop")
                    .expect("run settles");
            assert_eq!(finished.state, RunState::Completed);
            assert!(
                finished.error.is_none(),
                "the brand-new follow-up was not settled by the old child's exit: {:?}",
                finished.error
            );
            assert_eq!(
                GATED_CALLS.load(Ordering::SeqCst),
                1,
                "exactly one fresh instance was spawned"
            );
            let running = service.running_harnesses().await.expect("running");
            assert_eq!(running.len(), 1);
            assert_eq!(running[0].health.state, crate::harness::HealthState::Ready);
            // The old adapter's stop was reached on the detached worker and is
            // still blocked on our gate; release it only now.
            tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
                .await
                .expect("old stop started on the detached worker")
                .expect("stop entered signal");
            let _ = release_tx.send(()).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                service
                    .stop_harness(&harness, Some(&directory))
                    .await
                    .is_ok(),
                true,
                "the replacement instance stops normally"
            );
            service.shutdown().await.expect("shutdown");
        }
    }
    fn mcp_server_entry(name: &str, status: McpStatus) -> crate::harness::McpServer {
        crate::harness::McpServer {
            name: name.to_owned(),
            status,
        }
    }

    fn track_surface(
        service: &RuntimeService,
        surface: crate::harness::test_support::SurfaceHarness,
    ) -> Arc<std::sync::Mutex<Vec<String>>> {
        let calls = Arc::clone(&surface.calls);
        let handle: HarnessHandle =
            Arc::new(std::sync::Mutex::new(Box::new(surface) as Box<dyn Harness>));
        let mut state = lock_state(&service.shared);
        if let Some(entry) = state.settings.harnesses.get_mut("opencode-v2") {
            entry.enabled = true;
        }
        state.instances.insert(
            (HarnessId::new("opencode-v2"), None),
            RunningInstance { handle, pump: None },
        );
        calls
    }

    #[tokio::test]
    async fn mcp_set_enables_only_disabled_servers_and_disables_only_enabled_ones() {
        use crate::harness::test_support::SurfaceHarness;
        let service = scratch_service(HarnessRegistry::builtin());

        let enable_calls = track_surface(
            &service,
            SurfaceHarness::new("opencode-v2").with_mcp_servers(vec![
                mcp_server_entry("alpha", McpStatus::Connected),
                mcp_server_entry("beta", McpStatus::Disabled),
            ]),
        );
        let report = service
            .set_mcp_enabled(&HarnessId::new("opencode-v2"), None, true)
            .await
            .expect("enable mcp");
        assert_eq!(report.servers, vec!["alpha", "beta"]);
        assert_eq!(report.changed, vec!["beta"]);
        {
            let calls = enable_calls.lock().expect("calls");
            assert!(calls.iter().any(|c| c == "connect_mcp:beta"), "{calls:?}");
            assert!(!calls.iter().any(|c| c == "connect_mcp:alpha"), "{calls:?}");
        }

        let disable_calls = track_surface(
            &service,
            SurfaceHarness::new("opencode-v2").with_mcp_servers(vec![
                mcp_server_entry("alpha", McpStatus::Connected),
                mcp_server_entry("beta", McpStatus::Disabled),
            ]),
        );
        let report = service
            .set_mcp_enabled(&HarnessId::new("opencode-v2"), None, false)
            .await
            .expect("disable mcp");
        assert_eq!(report.changed, vec!["alpha"]);
        {
            let calls = disable_calls.lock().expect("calls");
            assert!(
                calls.iter().any(|c| c == "disconnect_mcp:alpha"),
                "{calls:?}"
            );
            assert!(
                !calls.iter().any(|c| c == "disconnect_mcp:beta"),
                "{calls:?}"
            );
        }
    }

    /// A server the person switched off alone stays off, also when the adapter
    /// reports the ones the batch took down as configured.
    #[tokio::test]
    async fn mcp_set_brings_back_only_what_it_switched_off() {
        use crate::harness::test_support::SurfaceHarness;
        let service = scratch_service(HarnessRegistry::builtin());
        let id = HarnessId::new("opencode-v2");
        let servers = || {
            vec![
                mcp_server_entry("alpha", McpStatus::Connected),
                mcp_server_entry("by-hand", McpStatus::Disabled),
            ]
        };
        track_surface(
            &service,
            SurfaceHarness::new("opencode-v2").with_mcp_servers(servers()),
        );
        service
            .set_mcp_enabled(&id, None, false)
            .await
            .expect("off");
        // Switched off twice, and alpha is listed by its configuration again.
        service
            .set_mcp_enabled(&id, None, false)
            .await
            .expect("still off");
        track_surface(
            &service,
            SurfaceHarness::new("opencode-v2").with_mcp_servers(servers()),
        );
        let report = service.set_mcp_enabled(&id, None, true).await.expect("on");
        assert_eq!(report.changed, ["alpha"]);
    }

    /// Ten versions of one growing answer cost one event, and what follows
    /// them never overtakes the last one.
    #[tokio::test]
    async fn streamed_text_is_published_in_its_newest_form() {
        let (tx, rx) = async_channel::unbounded();
        let text = |part: &str, text: &str| HarnessEvent::PartSnapshot {
            part: crate::harness::PartSnapshot {
                id: part.into(),
                message_id: "m".into(),
                session: SessionId::new("s"),
                payload: crate::harness::PartPayload::Text(text.into()),
            },
        };
        let idle = HarnessEvent::SessionStatus {
            session: SessionId::new("s"),
            state: SessionState::Idle,
        };
        for event in [
            text("a", "1"),
            text("a", "12"),
            text("b", "x"),
            text("a", "123"),
            idle.clone(),
            text("a", "late"),
        ] {
            tx.try_send(event).expect("queued");
        }
        let first = rx.recv().await.expect("first");
        assert_eq!(
            coalesce_text(first, &rx).await,
            [text("a", "123"), text("b", "x"), idle]
        );
        // A lone block waits no longer than one interval.
        let late = rx.recv().await.expect("late");
        let waited = Instant::now();
        assert_eq!(coalesce_text(late, &rx).await, [text("a", "late")]);
        assert!(waited.elapsed() < TEXT_COALESCE * 10);
    }

    #[tokio::test]
    async fn mcp_set_disable_rolls_back_servers_it_already_disconnected_on_failure() {
        use crate::harness::test_support::SurfaceHarness;
        let service = scratch_service(HarnessRegistry::builtin());
        let calls = track_surface(
            &service,
            SurfaceHarness::new("opencode-v2")
                .with_mcp_servers(vec![
                    mcp_server_entry("alpha", McpStatus::Connected),
                    mcp_server_entry("beta", McpStatus::Connected),
                ])
                .failing_mcp_server("beta"),
        );
        let error = service
            .set_mcp_enabled(&HarnessId::new("opencode-v2"), None, false)
            .await
            .expect_err("a partial failure must fail closed");
        assert!(error.to_string().contains("beta"), "{error}");
        let calls = calls.lock().expect("calls");
        assert!(
            calls.iter().any(|c| c == "disconnect_mcp:alpha"),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|c| c == "connect_mcp:alpha"),
            "rollback: {calls:?}"
        );
    }

    #[tokio::test]
    async fn mcp_set_with_no_configured_servers_is_a_clean_noop() {
        use crate::harness::test_support::FakeHarness;
        let service = scratch_service(HarnessRegistry::builtin());
        let handle: HarnessHandle = Arc::new(std::sync::Mutex::new(Box::new(FakeHarness::new(
            "opencode-v2",
        )) as Box<dyn Harness>));
        {
            let mut state = lock_state(&service.shared);
            if let Some(entry) = state.settings.harnesses.get_mut("opencode-v2") {
                entry.enabled = true;
            }
            state.instances.insert(
                (HarnessId::new("opencode-v2"), None),
                RunningInstance { handle, pump: None },
            );
        }
        let report = service
            .set_mcp_enabled(&HarnessId::new("opencode-v2"), None, false)
            .await
            .expect("no mcp servers is not an error");
        assert!(report.servers.is_empty());
        assert!(report.changed.is_empty());
    }
}

#[cfg(test)]
mod slow_start_tests {
    use super::*;
    use crate::harness::test_support::{FakeHarness, FakeStartGate};
    use crate::harness::{ConnectionKind, HarnessCapabilities, HarnessConfig, HarnessDescriptor};

    struct StartGate {
        entered_tx: Sender<()>,
        entered_rx: Receiver<()>,
        release_tx: Sender<()>,
        release_rx: Receiver<()>,
    }

    static START_GATE: std::sync::OnceLock<StartGate> = std::sync::OnceLock::new();

    fn gate() -> &'static StartGate {
        START_GATE.get_or_init(|| {
            let (entered_tx, entered_rx) = unbounded();
            let (release_tx, release_rx) = unbounded();
            StartGate {
                entered_tx,
                entered_rx,
                release_tx,
                release_rx,
            }
        })
    }

    fn shared_start_factory(config: HarnessConfig) -> Box<dyn Harness> {
        let gate = gate();
        let mut fake = FakeHarness::new("shared-start").with_start_gate(FakeStartGate {
            entered: gate.entered_tx.clone(),
            release: gate.release_rx.clone(),
        });
        if let Some(directory) = config.directory {
            fake = fake.scoped(directory);
        }
        Box::new(fake)
    }

    fn auth_required_factory(config: HarnessConfig) -> Box<dyn Harness> {
        let mut fake = FakeHarness::new("auth-harness").failing_start(HarnessError::AuthRequired(
            "finish the login page in the browser".into(),
        ));
        if let Some(directory) = config.directory {
            fake = fake.scoped(directory);
        }
        Box::new(fake)
    }

    fn descriptor(id: &str, factory: fn(HarnessConfig) -> Box<dyn Harness>) -> HarnessDescriptor {
        HarnessDescriptor {
            id: HarnessId::new(id),
            label: "slow-start harness",
            default_executable: "fake",
            connection: ConnectionKind::Managed,
            scope: InstanceScope::Workspace,
            capabilities: HarnessCapabilities::NONE,
            launch: None,
            factory: Some(factory),
        }
    }

    /// Two callers for one key share a single adapter start, while a second
    /// key starts concurrently (the shared side of the lifecycle lock) and a
    /// stop still waits for both in-flight starts to finish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_key_joins_a_start_while_another_key_starts_concurrently() {
        let gate = gate();
        let mut registry = HarnessRegistry::new();
        registry
            .register(descriptor("shared-start", shared_start_factory))
            .expect("descriptor registers");
        let root = std::env::temp_dir().join(format!(
            "warp-agent-shared-start-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let service = RuntimeService::with_paths(registry, RuntimePaths::under(root.clone()));
        let harness = HarnessId::new("shared-start");
        let dir_a = PathBuf::from("ws-a");
        let dir_b = PathBuf::from("ws-b");

        let first = {
            let service = service.clone();
            let harness = harness.clone();
            let dir = dir_a.clone();
            tokio::spawn(async move { service.start_harness(&harness, Some(&dir)).await })
        };
        tokio::time::timeout(Duration::from_secs(2), gate.entered_rx.recv())
            .await
            .expect("first adapter start entered")
            .expect("entered signal");

        let joined = {
            let service = service.clone();
            let harness = harness.clone();
            let dir = dir_a.clone();
            tokio::spawn(async move { service.start_harness(&harness, Some(&dir)).await })
        };
        let other = {
            let service = service.clone();
            let harness = harness.clone();
            let dir = dir_b.clone();
            tokio::spawn(async move { service.start_harness(&harness, Some(&dir)).await })
        };
        // The other key's cold start must reach its adapter while the first
        // key is still blocked on its own login gate.
        tokio::time::timeout(Duration::from_secs(2), gate.entered_rx.recv())
            .await
            .expect("the other key's adapter start entered concurrently")
            .expect("entered signal");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            gate.entered_rx.try_recv().is_err(),
            "a caller for the same key joins the flight instead of starting a second adapter"
        );
        assert!(!joined.is_finished());

        let stop = {
            let service = service.clone();
            let harness = harness.clone();
            let dir = dir_a.clone();
            tokio::spawn(async move { service.stop_harness(&harness, Some(&dir)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !stop.is_finished(),
            "stop/shutdown waits for in-flight starts before stopping"
        );

        gate.release_tx.send(()).await.expect("release first start");
        gate.release_tx.send(()).await.expect("release other start");
        let m1 = first.await.expect("first joins").expect("first start");
        let m2 = joined
            .await
            .expect("joined joins")
            .expect("joined start reuses the same instance");
        let m3 = other.await.expect("other joins").expect("other key starts");
        assert_eq!(m1.id, harness);
        assert_eq!(m2.directory.as_deref(), Some(dir_a.as_path()));
        assert_eq!(m3.directory.as_deref(), Some(dir_b.as_path()));
        assert_eq!(
            gate.entered_rx.try_recv().is_err(),
            true,
            "only one adapter start per key was created"
        );
        let stopped = tokio::time::timeout(Duration::from_secs(2), stop)
            .await
            .expect("stop finishes after the starts settle")
            .expect("stop joins");
        assert!(stopped.is_ok(), "stop succeeds: {stopped:?}");
        service.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A named login failure survives cleanup: status, the doctor and the
    /// per-harness record all say `auth-required`, and an explicit stop clears
    /// the record again.
    #[tokio::test]
    async fn auth_required_start_is_named_in_status_and_doctor() {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-auth-required-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch root");
        let paths = RuntimePaths::under(root.clone());
        let harness = HarnessId::new("auth-harness");
        let mut registry = HarnessRegistry::new();
        registry
            .register(descriptor("auth-harness", auth_required_factory))
            .expect("descriptor registers");
        let service = RuntimeService::with_paths(registry, paths.clone());
        let dir = root.join("workspace");
        let error = service
            .start_harness(&harness, Some(&dir))
            .await
            .expect_err("the adapter asks for a human login");
        assert!(
            matches!(error, ServiceError::Harness(HarnessError::AuthRequired(_))),
            "named auth error, got: {error:?}"
        );
        assert!(
            crate::doctor::auth_required_file(&root, "auth-harness").exists(),
            "the login record is persisted for the doctor"
        );
        let metadata = service.harnesses().await.expect("metadata");
        let row = metadata
            .iter()
            .find(|metadata| metadata.id == harness)
            .expect("harness row");
        assert_eq!(
            row.health.state,
            crate::harness::HealthState::AuthRequired,
            "status reports auth-required instead of 'not running'"
        );
        let report = crate::doctor::run_at(&root, &paths, &root.join("logs"));
        let check = report.get("harness_auth").expect("harness_auth check");
        assert_eq!(check.level, crate::doctor::DoctorLevel::Warn);
        assert!(
            check.message.contains("auth-harness"),
            "doctor names the waiting harness: {}",
            check.message
        );

        service
            .stop_harness(&harness, Some(&dir))
            .await
            .expect("an explicit stop clears the login state");
        let metadata = service.harnesses().await.expect("metadata");
        let row = metadata
            .iter()
            .find(|metadata| metadata.id == harness)
            .expect("harness row");
        assert_eq!(row.health.state, crate::harness::HealthState::Unavailable);
        let report = crate::doctor::run_at(&root, &paths, &root.join("logs"));
        assert_eq!(
            report.get("harness_auth").expect("check").level,
            crate::doctor::DoctorLevel::Ok
        );
        service.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    pub(super) fn probe_service(interval: Duration, cancel: Duration) -> RuntimeService {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-active-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        RuntimeService::with_config(
            HarnessRegistry::new(),
            RuntimeServiceConfig {
                paths: RuntimePaths::under(root),
                probe_interval: interval,
                cancel_settle_timeout: cancel,
                ..RuntimeServiceConfig::default()
            },
        )
    }

    pub(super) fn probe_run_state(
        service: &RuntimeService,
        harness: crate::harness::test_support::FakeHarness,
    ) -> (RunId, HarnessHandle) {
        use std::sync::Mutex as StdMutex;

        let id = RunId::new("run-active-probe");
        let handle: HarnessHandle = Arc::new(StdMutex::new(Box::new(harness) as Box<dyn Harness>));
        let prompt = Prompt {
            text: "original prompt".into(),
            ..Prompt::default()
        };
        let prompt_fingerprint = prompt_fingerprint(&prompt);
        let record = RunRecord {
            id: id.clone(),
            state: RunState::Running,
            owner: RunOwnership::Runtime,
            harness: HarnessId::new("fake"),
            model: None,
            variant: None,
            agent: None,
            directory: None,
            session: Some(SessionId::new("s-probe")),
            session_ownership: Some(SessionOwnership::Runtime),
            new_session: NewSession::default(),
            prompt,
            prompt_fingerprint,
            idempotency_key: None,
            recovery_attempts: 0,
            last_progress: None,
            accepted: true,
            sent: true,
            session_created_by_run: false,
            background: false,
            cancel_requested: false,
            result: None,
            error: None,
            created_ms: 1,
            updated_ms: 1,
        };
        let (watch, _) = watch::channel(record.clone());
        let entry = RunEntry {
            record,
            watch,
            task: None,
            turn: TurnTracker::default(),
            send_abort: Arc::new(AtomicBool::new(false)),
            prompt_sending: false,
            prompt_taken: Arc::new(AtomicBool::new(false)),
            awaiting_turn_start: false,
            interrupt_error: None,
            idle_seen: false,
            interrupt_issued: false,
            suppress_next_busy_interrupt: false,
            settling: false,
            held_waiting: false,
        };
        {
            let mut state = lock_state(&service.shared);
            state.runs.insert(id.clone(), entry);
            state.instances.insert(
                (HarnessId::new("fake"), None),
                RunningInstance {
                    handle: Arc::clone(&handle),
                    pump: None,
                },
            );
        }
        (id, handle)
    }

    /// A live probe that confirms the same terminal transcript twice settles
    /// the run with its real assistant text even when no Idle event arrives.
    #[tokio::test]
    async fn active_probe_settles_completed_with_transcript_text() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let observation = TurnObservation::Completed {
            result: "the real answer".into(),
            cursor: Some("a1".into()),
        };
        let (id, handle) = probe_run_state(
            &service,
            FakeHarness::new("fake")
                .with_probe_observations(vec![observation.clone(), observation]),
        );
        service.spawn_active_probe(&id, &handle);
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("probe settlement must not hang")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Completed);
        assert_eq!(finished.result.as_deref(), Some("the real answer"));
    }

    /// A recovered active turn that is reattached settles from the transcript
    /// probe with its real text even when the reattached stream never
    /// delivers an Idle event.
    #[tokio::test]
    async fn reattached_recovery_run_settles_with_probe_text_without_idle_event() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let observation = TurnObservation::Completed {
            result: "recovered text".into(),
            cursor: Some("a1".into()),
        };
        let (id, _handle) = probe_run_state(
            &service,
            FakeHarness::new("fake")
                .with_probe_observations(vec![observation.clone(), observation]),
        );
        let outcome = service
            .reattach_recovery_run(&id)
            .await
            .expect("reattach succeeds");
        assert_eq!(outcome, RecoveryOutcome::Reattached { run: id.clone() });
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("reattached run must not hang")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Completed);
        assert_eq!(finished.result.as_deref(), Some("recovered text"));
    }

    /// Cancel settles within its bound when the adapter's terminal Idle event
    /// never arrives, after the interrupt was accepted and probes stay quiet.
    #[tokio::test]
    async fn cancel_settles_within_bound_when_idle_event_is_lost() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(300));
        let fake = FakeHarness::new("fake").with_probe_observations(vec![
            TurnObservation::indeterminate("ask state unknown"),
            TurnObservation::indeterminate("ask state unknown"),
            TurnObservation::indeterminate("ask state unknown"),
            TurnObservation::indeterminate("ask state unknown"),
        ]);
        let interrupts = fake.interrupts.clone();
        let (id, _handle) = probe_run_state(&service, fake);
        let record = service.cancel_run(&id).await.expect("cancel accepted");
        assert!(record.cancel_requested);
        assert!(!record.is_terminal(), "cancel answers immediately");
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("bounded cancel must settle")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            interrupts
                .lock()
                .expect("interrupt log")
                .contains(&SessionId::new("s-probe")),
            "the interrupt was issued before settlement"
        );
    }

    /// A failed interrupt keeps its error and the run still settles at the
    /// bounded deadline instead of waiting forever for a lost Idle event.
    #[tokio::test]
    async fn cancel_timeout_settles_cancelled_with_the_interrupt_error() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(80));
        let observations = (0..80)
            .map(|_| TurnObservation::active())
            .collect::<Vec<_>>();
        let fake = FakeHarness::new("fake")
            .failing_interrupt(HarnessError::Unavailable("abort refused".into()))
            .with_probe_observations(observations);
        let (id, _handle) = probe_run_state(&service, fake);
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("cancel timeout must settle")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            finished
                .error
                .as_deref()
                .is_some_and(|error| error.contains("abort refused")),
            "the adapter interrupt failure is preserved: {:?}",
            finished.error
        );
    }

    /// An accepted interrupt settles at the short confirmation grace instead of
    /// waiting the whole fallback bound even when the adapter keeps reporting
    /// the turn active and never delivers a terminal event.
    #[tokio::test]
    async fn cancel_settles_at_the_confirmation_grace_after_an_accepted_interrupt() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_secs(10));
        let observations = (0..100)
            .map(|_| TurnObservation::active())
            .collect::<Vec<_>>();
        let (id, _handle) = probe_run_state(
            &service,
            FakeHarness::new("fake").with_probe_observations(observations),
        );
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let started = Instant::now();
        let finished = tokio::time::timeout(Duration::from_secs(4), service.wait_run(&id))
            .await
            .expect("an accepted interrupt settles at the grace")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "cancel must not wait the whole 10 s fallback bound"
        );
    }

    /// Cancel wins over a stream disconnect: a dropped event stream is not a
    /// dead child and must not overwrite a latched cancel with Failed.
    #[tokio::test]
    async fn cancel_wins_over_a_stream_disconnect_settlement() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_secs(60), Duration::from_secs(5));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let key = (HarnessId::new("fake"), None);
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::Disconnected {
                    reason: Some("event stream is down".into()),
                },
            )
            .await;
        let finished = tokio::time::timeout(Duration::from_secs(1), service.wait_run(&id))
            .await
            .expect("disconnect settles the cancelled run")
            .expect("run snapshot");
        assert_eq!(
            finished.state,
            RunState::Cancelled,
            "a latched cancel settles cancelled, not failed: {:?}",
            finished.error
        );
    }
    #[tokio::test]
    async fn silent_active_run_is_never_interrupted_for_silence() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let mut observations: Vec<TurnObservation> =
            (0..60).map(|_| TurnObservation::active()).collect();
        let completion = TurnObservation::Completed {
            result: "late but real answer".into(),
            cursor: Some("a1".into()),
        };
        observations.push(completion.clone());
        observations.push(completion);
        let fake = FakeHarness::new("fake").with_probe_observations(observations);
        let interrupts = fake.interrupts.clone();
        let (id, handle) = probe_run_state(&service, fake);
        service.spawn_active_probe(&id, &handle);

        // Well past former short stall windows: a silent Active run stays Running
        // with no automatic interrupt, and still settles once real completion arrives.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mid = service.get_run(&id).await.expect("run snapshot");
        assert!(
            !mid.is_terminal(),
            "silent run must not be settled: {mid:?}"
        );
        assert!(
            interrupts.lock().expect("interrupt log").is_empty(),
            "silence must never trigger an automatic interrupt"
        );

        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("run still settles when real completion arrives")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Completed);
        assert_eq!(finished.result.as_deref(), Some("late but real answer"));
        service.shutdown().await.expect("shutdown");
    }

    /// A probe that observes a pending human ask never causes an interrupt.
    #[tokio::test]
    async fn probe_waiting_observation_never_interrupts_run() {
        use crate::harness::test_support::FakeHarness;

        let service = probe_service(Duration::from_millis(10), Duration::from_millis(60));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::waiting(Vec::new(), Vec::new()));
        let interrupts = fake.interrupts.clone();
        let (id, handle) = probe_run_state(&service, fake);
        service.spawn_active_probe(&id, &handle);

        tokio::time::sleep(Duration::from_millis(160)).await;
        let record = service.get_run(&id).await.expect("run snapshot");
        assert_eq!(
            record.state,
            RunState::Running,
            "a probe-observed ask is never interrupted"
        );
        assert!(interrupts.lock().expect("interrupt log").is_empty());
        service.shutdown().await.expect("shutdown");
    }
}

#[cfg(test)]
mod liveness_tests {
    use super::slow_start_tests::{probe_run_state, probe_service};
    use super::*;
    use crate::harness::test_support::{FakeHarness, FakeInterruptGate};
    use crate::harness::{HarnessDescriptor, SessionSummary};

    fn liveness_service(interval: Duration, cancel: Duration) -> RuntimeService {
        let mut registry = HarnessRegistry::new();
        registry
            .register(HarnessDescriptor {
                id: HarnessId::new("fake"),
                label: "fake",
                default_executable: "fake",
                connection: ConnectionKind::Attached,
                scope: InstanceScope::App,
                capabilities: HarnessCapabilities::NONE,
                launch: None,
                factory: None,
            })
            .expect("fake descriptor registers");
        let root = std::env::temp_dir().join(format!(
            "warp-agent-liveness-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        RuntimeService::with_config(
            registry,
            RuntimeServiceConfig {
                paths: RuntimePaths::under(root),
                probe_interval: interval,
                cancel_settle_timeout: cancel,
                ..RuntimeServiceConfig::default()
            },
        )
    }

    fn seed_session(service: &RuntimeService, session: &SessionId, running: bool) {
        let mut state = lock_state(&service.shared);
        state.sessions.record_created(
            &HarnessId::new("fake"),
            SessionSummary {
                id: session.clone(),
                title: "Session".into(),
                parent: None,
                directory: None,
                updated_ms: 10,
                created_ms: 5,
                running,
                origin: None,
            },
            None,
            SessionOwnership::Runtime,
        );
        if running {
            state.sessions.record_event(
                &HarnessId::new("fake"),
                None,
                &HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                },
            );
        }
    }

    fn follow_up_request(session: &SessionId) -> RunPromptRequest {
        RunPromptRequest::follow_up(
            HarnessId::new("fake"),
            None,
            session.clone(),
            Prompt {
                text: "steered follow-up".into(),
                ..Prompt::default()
            },
        )
    }

    /// Item 1: an interrupt closure that times out while the adapter lock is
    /// held elsewhere must never reach `interrupt` after the lock frees.
    #[tokio::test]
    async fn interrupt_timeout_before_adapter_lock_never_calls_adapter_later() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(50));
        let fake = FakeHarness::new("fake");
        let interrupts = fake.interrupts.clone();
        let handle: HarnessHandle = Arc::new(Mutex::new(Box::new(fake) as Box<dyn Harness>));
        let (locked_tx, locked_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let held = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().expect("adapter lock");
            let _ = locked_tx.send_blocking(());
            let _ = release_rx.recv_blocking();
        });
        locked_rx.recv().await.expect("holder took adapter lock");

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            service.interrupt_session_with_error(
                &RunId::new("run-lock-timeout"),
                &handle,
                &SessionId::new("s-lock-timeout"),
            ),
        )
        .await
        .expect("interrupt wait is bounded");
        assert!(result.is_err(), "interrupt times out behind adapter lock");

        release_tx.send(()).await.expect("release lock holder");
        holder.join().expect("holder joins");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            interrupts.lock().expect("interrupt log").is_empty(),
            "a detached interrupt closure must not fire after its timeout expired"
        );
        service.shutdown().await.expect("shutdown");
    }

    /// Item 1: startup recovery's read-only `observe_turn` must also have a
    /// bounded outer wait instead of hanging forever on a stuck adapter lock.
    #[tokio::test]
    async fn observe_recovered_turn_times_out_behind_stuck_adapter_lock() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let (id, handle) = probe_run_state(&service, FakeHarness::new("fake"));
        let record = service.get_run(&id).await.expect("run record");
        let (locked_tx, locked_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let held = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().expect("adapter lock");
            let _ = locked_tx.send_blocking(());
            let _ = release_rx.recv_blocking();
        });
        locked_rx.recv().await.expect("holder took adapter lock");

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            service.observe_recovered_turn_with_timeout(
                &handle,
                &record,
                Duration::from_millis(60),
            ),
        )
        .await
        .expect("observe_turn must have an outer timeout");
        assert!(
            matches!(result, Err(ServiceError::Unavailable(_))),
            "observe timeout surfaces a conservative unavailable error: {result:?}"
        );

        release_tx.send(()).await.expect("release lock holder");
        holder.join().expect("holder joins");
        service.shutdown().await.expect("shutdown");
    }

    /// Item 2: an in-flight adapter interrupt must not hold `journal_gate`,
    /// so unrelated harness event persistence keeps flowing.
    #[tokio::test]
    async fn journal_gate_is_free_while_interrupt_is_in_flight() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(5));
        let (entered_tx, entered_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let fake = FakeHarness::new("fake").with_interrupt_gate(FakeInterruptGate {
            entered: entered_tx,
            release: release_rx,
        });
        let (id, _handle) = probe_run_state(&service, fake);
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("interrupt worker entered fake adapter")
            .expect("entered signal");

        let key = (HarnessId::new("fake"), None);
        let published = tokio::time::timeout(
            Duration::from_millis(300),
            service.shared.publish_harness_event(
                &key,
                HarnessEvent::SessionStatus {
                    session: SessionId::new("s-other"),
                    state: SessionState::Busy,
                },
            ),
        )
        .await;
        assert!(
            published.is_ok(),
            "publishing a harness event (journal_gate transact) must not wait on adapter interrupt"
        );

        release_tx.send(()).await.expect("release interrupt gate");
        let _ = tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await;
    }

    /// Item 3: repeated Busy/Retry frames for a run whose cancel interrupt was
    /// already issued must not spawn more interrupt workers.
    #[tokio::test]
    async fn busy_and_retry_statuses_do_not_duplicate_cancel_interrupts() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(2));
        let (entered_tx, entered_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::active())
            .with_interrupt_gate(FakeInterruptGate {
                entered: entered_tx,
                release: release_rx,
            });
        let interrupts = fake.interrupts.clone();
        let (id, _handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("first interrupt entered adapter")
            .expect("entered signal");

        let key = (HarnessId::new("fake"), None);
        let mut extra_interrupts = 0usize;
        for state in [
            SessionState::Busy,
            SessionState::Retry,
            SessionState::Busy,
            SessionState::Retry,
            SessionState::Busy,
        ] {
            let actions = service
                .shared
                .publish_harness_event(
                    &key,
                    HarnessEvent::SessionStatus {
                        session: session.clone(),
                        state,
                    },
                )
                .await;
            extra_interrupts += actions
                .iter()
                .filter(|action| matches!(action, RunAction::Interrupt { .. }))
                .count();
            service.handle_run_actions(actions).await;
        }
        assert_eq!(
            extra_interrupts, 0,
            "Busy/Retry frames after cancel interrupt was issued must not re-interrupt"
        );

        release_tx.send(()).await.expect("release interrupt gate");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            interrupts.lock().expect("interrupt log").len(),
            1,
            "adapter saw one interrupt for the cancel intent"
        );
        let _ = service.shutdown().await;
    }

    /// Item 4: `IdleWithPrompt` alone (especially after a failed abort) is not
    /// proof that the cancelled turn stopped; wait for the bounded timeout.
    #[tokio::test]
    async fn idle_with_prompt_does_not_confirm_failed_cancel_immediately() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::idle_with_prompt())
            .failing_interrupt(HarnessError::Unavailable("abort timed out".into()));
        let (id, _handle) = probe_run_state(&service, fake);
        let started = Instant::now();
        let _ = service.cancel_run(&id).await.expect("cancel accepted");

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !service.get_run(&id).await.expect("run").is_terminal(),
            "IdleWithPrompt must not instantly confirm a failed cancel interrupt"
        );
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("failed cancel settles at the bounded timeout")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            started.elapsed() >= Duration::from_millis(170),
            "cancel should wait the bounded timeout when only idle_with_prompt is seen: {:?}",
            started.elapsed()
        );
        assert!(
            finished
                .error
                .as_deref()
                .is_some_and(|error| error.contains("abort timed out")),
            "interrupt failure is carried on the cancelled run: {:?}",
            finished.error
        );
        service.shutdown().await.expect("shutdown");
    }

    /// Item 5: failed cancel interrupt + unconfirmed timeout quarantines the
    /// session until a real harness `Idle` arrives.
    #[tokio::test]
    async fn failed_cancel_quarantines_session_until_idle_event() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_millis(120));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::active())
            .failing_interrupt(HarnessError::Unavailable("abort timed out".into()));
        let (id, _handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);

        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("failed cancel settles")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(finished.error.is_some(), "interrupt error preserved");

        let busy_error = service
            .submit_prompt(follow_up_request(&session))
            .await
            .expect_err("quarantined session rejects follow-up while server turn may still run");
        assert!(matches!(busy_error, ServiceError::SessionBusy { .. }));
        assert_eq!(
            busy_error.to_string(),
            format!("unavailable: session {session} in harness fake is already running")
        );
        assert!(
            lock_state(&service.shared)
                .sessions
                .get(&HarnessId::new("fake"), &session)
                .expect("session row")
                .running,
            "quarantined session keeps running=true"
        );

        service
            .heal_orphaned_running_sessions()
            .await
            .expect("heal succeeds");
        assert!(
            lock_state(&service.shared)
                .sessions
                .get(&HarnessId::new("fake"), &session)
                .expect("session row")
                .running,
            "clear_orphaned_running_sessions must not clear a quarantined session"
        );

        let key = (HarnessId::new("fake"), None);
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Idle,
                },
            )
            .await;
        assert!(
            !lock_state(&service.shared)
                .sessions
                .get(&HarnessId::new("fake"), &session)
                .expect("session row")
                .running,
            "harness Idle clears running flag"
        );
        service
            .submit_prompt(follow_up_request(&session))
            .await
            .expect("follow-up admitted after harness confirmed Idle");
        service.shutdown().await.expect("shutdown");
    }

    /// Item 5: an accepted cancel never quarantines the session (Stop/Steer).
    #[tokio::test]
    async fn accepted_cancel_does_not_quarantine_session() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(2));
        let fake =
            FakeHarness::new("fake").with_probe_fallback_observation(TurnObservation::active());
        let (id, _handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);

        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("accepted cancel settles")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            !lock_state(&service.shared)
                .sessions
                .get(&HarnessId::new("fake"), &session)
                .expect("session row")
                .running,
            "accepted cancel without quarantine clears session.running"
        );
        service
            .submit_prompt(follow_up_request(&session))
            .await
            .expect("steered follow-up after accepted cancel is not quarantined");
        service.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn repeated_stop_after_failed_abort_retries_interrupt() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_millis(400));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::active())
            .failing_next_interrupts(
                1,
                HarnessError::Unavailable("abort operation timed out".into()),
            );
        let interrupts = fake.interrupts.clone();
        let (id, _handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);

        let _ = service
            .cancel_run(&id)
            .await
            .expect("first cancel accepted");
        tokio::time::timeout(Duration::from_secs(2), async {
            while interrupts.lock().expect("interrupt log").len() < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first interrupt attempted");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let failed = lock_state(&service.shared)
                    .runs
                    .get(&id)
                    .is_some_and(|entry| entry.interrupt_error.is_some());
                if failed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first interrupt failure recorded");

        let record = service
            .cancel_run(&id)
            .await
            .expect("repeated stop accepted");
        assert!(
            !record.is_terminal() || record.state == RunState::Cancelled,
            "a repeated stop on a still nonterminal run must not be a no-op"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while interrupts.lock().expect("interrupt log").len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("repeated explicit Stop must retry the failed abort");
        service.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn raw_interrupt_releases_quarantine_and_stopped_harness_clears_it() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_millis(80));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::active())
            .failing_next_interrupts(
                1,
                HarnessError::Unavailable("abort operation timed out".into()),
            );
        let (id, _handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);

        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("failed cancel settles")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Cancelled);
        assert!(
            service
                .get_session(&HarnessId::new("fake"), &session)
                .await
                .unwrap()
                .running
        );

        service
            .call(
                &HarnessId::new("fake"),
                None,
                "interrupt",
                &json!({"session": session.as_str()}),
            )
            .await
            .expect("raw interrupt succeeds");
        assert!(
            !service
                .get_session(&HarnessId::new("fake"), &session)
                .await
                .unwrap()
                .running,
            "a successful raw interrupt clears the session running row"
        );
        assert!(
            !lock_state(&service.shared)
                .unconfirmed_busy_sessions
                .contains(&(HarnessId::new("fake"), session.clone())),
            "a successful raw interrupt releases the quarantine"
        );
        service.shutdown().await.expect("shutdown");

        let service = liveness_service(Duration::from_millis(10), Duration::from_millis(60));
        let fake = FakeHarness::new("fake")
            .with_probe_fallback_observation(TurnObservation::active())
            .failing_interrupt(HarnessError::Unavailable("abort timed out".into()));
        let (id, _handle) = probe_run_state(&service, fake);
        seed_session(&service, &session, true);
        let _ = service.cancel_run(&id).await.expect("cancel accepted");
        let _ = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("quarantine run settles");
        service
            .stop_harness(&HarnessId::new("fake"), None)
            .await
            .expect("stop harness succeeds");
        assert!(
            !service
                .get_session(&HarnessId::new("fake"), &session)
                .await
                .unwrap()
                .running,
            "stopping the harness server must not leave a quarantined session running forever"
        );
        assert!(
            !lock_state(&service.shared)
                .unconfirmed_busy_sessions
                .contains(&(HarnessId::new("fake"), session.clone())),
            "quarantine is cleared when its harness server stops"
        );

        // Interrupting a session on an already stopped instance is a safe
        // no-op on state, never a cold start of a brand-new server or an error.
        seed_session(&service, &session, true);
        service
            .call(
                &HarnessId::new("fake"),
                None,
                "interrupt",
                &json!({"session": session.as_str()}),
            )
            .await
            .expect("interrupt on a stopped instance is a no-op");
        assert!(
            !service
                .get_session(&HarnessId::new("fake"), &session)
                .await
                .unwrap()
                .running
        );
        assert!(
            !lock_state(&service.shared)
                .instances
                .contains_key(&(HarnessId::new("fake"), None)),
            "interrupt must not cold-start a new harness instance"
        );
        service.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn probe_completed_clears_existing_quarantine_and_running_row() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let observation = TurnObservation::Completed {
            result: "late completion after failed abort".into(),
            cursor: Some("a1".into()),
        };
        let (id, handle) = probe_run_state(
            &service,
            FakeHarness::new("fake")
                .with_probe_observations(vec![observation.clone(), observation]),
        );
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);
        {
            let mut state = lock_state(&service.shared);
            state
                .unconfirmed_busy_sessions
                .insert((HarnessId::new("fake"), session.clone()));
        }
        service.spawn_active_probe(&id, &handle);
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("probe settles")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Completed);
        assert!(
            !lock_state(&service.shared)
                .unconfirmed_busy_sessions
                .contains(&(HarnessId::new("fake"), session.clone())),
            "probe-confirmed completion clears quarantine"
        );
        assert!(
            !service
                .get_session(&HarnessId::new("fake"), &session)
                .await
                .unwrap()
                .running,
            "session running row is cleared alongside quarantine"
        );
        service.shutdown().await.expect("shutdown");
    }
    /// Item 6: a session-scoped Error while our POST send is in flight but not
    /// yet committed belongs to an older turn, not this run.
    #[tokio::test]
    async fn session_error_during_prompt_send_before_commit_is_ignored_for_run() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        {
            let mut state = lock_state(&service.shared);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.prompt_sending = true;
            entry.record.sent = false;
            entry.record.accepted = false;
        }
        let key = (HarnessId::new("fake"), None);
        let session = SessionId::new("s-probe");
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::Error {
                    session: Some(session.clone()),
                    message: "stale error from previous turn".into(),
                    retryable: false,
                },
            )
            .await;
        assert!(
            !service.get_run(&id).await.expect("run").is_terminal(),
            "pre-commit prompt send must ignore stale session Error for settlement"
        );

        // Once apply_after_send marks the prompt sent, epoch errors fail it.
        {
            let mut state = lock_state(&service.shared);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.prompt_sending = false;
            entry.record.sent = true;
        }
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::Error {
                    session: Some(session),
                    message: "current turn send failed".into(),
                    retryable: false,
                },
            )
            .await;
        let record = service.get_run(&id).await.expect("run");
        assert_eq!(record.state, RunState::Failed);
        assert_eq!(record.error.as_deref(), Some("current turn send failed"));
        service.shutdown().await.expect("shutdown");
    }

    /// A send that fails at once reports the error before the runtime has
    /// journalled `sent`; dropping it left the run "running" forever.
    #[tokio::test]
    async fn an_error_after_the_adapter_took_the_prompt_fails_the_run() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        for taken in [true, false] {
            let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
            {
                let mut state = lock_state(&service.shared);
                let entry = state.runs.get_mut(&id).expect("run");
                entry.prompt_sending = true;
                entry.record.sent = false;
                // Either the adapter's answer or the turn itself is proof.
                entry.record.accepted = !taken;
                entry.prompt_taken.store(taken, Ordering::SeqCst);
            }
            service
                .shared
                .publish_harness_event(
                    &(HarnessId::new("fake"), None),
                    HarnessEvent::Error {
                        session: Some(SessionId::new("s-probe")),
                        message: "model not found".into(),
                        retryable: false,
                    },
                )
                .await;
            let record = service.get_run(&id).await.expect("run");
            assert_eq!(record.state, RunState::Failed, "taken={taken}");
            assert_eq!(record.error.as_deref(), Some("model not found"));
            let mut state = lock_state(&service.shared);
            apply_after_send(&mut state, &id, &SendOutcome::Sent(Ok(())));
            assert_eq!(state.runs[&id].record.state, RunState::Failed);
        }
        service.shutdown().await.expect("shutdown");
    }

    /// Item 7: one MissingSession probe is not enough to settle Interrupted.
    #[tokio::test]
    async fn single_missing_session_probe_does_not_settle_run() {
        let service = probe_service(Duration::from_millis(30), Duration::from_millis(200));
        let fake = FakeHarness::new("fake")
            .with_probe_observation(TurnObservation::MissingSession)
            .with_probe_fallback_observation(TurnObservation::active());
        let (id, handle) = probe_run_state(&service, fake);
        service.spawn_active_probe(&id, &handle);

        tokio::time::sleep(Duration::from_millis(95)).await;
        let record = service.get_run(&id).await.expect("run");
        assert!(
            !record.is_terminal(),
            "a single MissingSession probe must not interrupt the run: {record:?}"
        );
        service.shutdown().await.expect("shutdown");
    }

    /// Item 7: two consecutive MissingSession probes (a full interval apart)
    /// settle the run Interrupted with the missing-session reason.
    #[tokio::test]
    async fn two_consecutive_missing_session_probes_settle_run() {
        let service = probe_service(Duration::from_millis(30), Duration::from_millis(200));
        let fake = FakeHarness::new("fake").with_probe_observations(vec![
            TurnObservation::MissingSession,
            TurnObservation::MissingSession,
        ]);
        let (id, handle) = probe_run_state(&service, fake);
        let started = Instant::now();
        service.spawn_active_probe(&id, &handle);
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("two missing probes settle")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Interrupted);
        assert!(
            finished
                .error
                .as_deref()
                .is_some_and(|error| error.contains("is missing from harness")),
            "missing session reason: {:?}",
            finished.error
        );
        assert!(
            started.elapsed() >= Duration::from_millis(45),
            "second probe must be separated from the first by an interval: {:?}",
            started.elapsed()
        );
        service.shutdown().await.expect("shutdown");
    }

    /// Item 7: a non-MissingSession observation resets the confirmation count.
    #[tokio::test]
    async fn missing_session_confirmation_resets_on_other_observation() {
        let service = probe_service(Duration::from_millis(40), Duration::from_millis(200));
        let fake = FakeHarness::new("fake").with_probe_observations(vec![
            TurnObservation::MissingSession,
            TurnObservation::active(),
            TurnObservation::MissingSession,
            TurnObservation::MissingSession,
        ]);
        let (id, handle) = probe_run_state(&service, fake);
        let started = Instant::now();
        service.spawn_active_probe(&id, &handle);
        let finished = tokio::time::timeout(Duration::from_secs(2), service.wait_run(&id))
            .await
            .expect("run settles after reset confirmations")
            .expect("run snapshot");
        assert_eq!(finished.state, RunState::Interrupted);
        assert!(
            started.elapsed() >= Duration::from_millis(135),
            "confirmation must reset on non-Missing observation (needs 4 ticks, not 3): {:?}",
            started.elapsed()
        );
        service.shutdown().await.expect("shutdown");
    }

    /// Item 8: bounded `delete_session` timeout returns a diagnostic and a
    /// queued late closure never reaches the adapter after timeout.
    #[tokio::test]
    async fn retire_delete_timeout_is_bounded_and_prevents_late_delete() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(2));
        let fake = FakeHarness::new("fake");
        let deleted = fake.deleted_sessions.clone();
        let (id, handle) = probe_run_state(&service, fake);
        let session = SessionId::new("s-probe");
        let (locked_tx, locked_rx) = async_channel::bounded::<()>(1);
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let held = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().expect("adapter lock");
            let _ = locked_tx.send_blocking(());
            let _ = release_rx.recv_blocking();
        });
        locked_rx.recv().await.expect("holder took adapter lock");

        let retired = tokio::time::timeout(
            Duration::from_millis(500),
            service.retire_session_with_timeout(
                &HarnessId::new("fake"),
                None,
                &session,
                Duration::from_millis(60),
            ),
        )
        .await;
        release_tx.send(()).await.expect("release lock holder");
        holder.join().expect("holder joins");
        let retired = retired.expect("retire delete must time out on budget");
        assert!(
            retired
                .as_deref()
                .is_some_and(|msg| msg.contains("timed out")),
            "timeout returns a named retirement diagnostic: {retired:?}"
        );

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            deleted.lock().expect("deleted sessions").is_empty(),
            "superseded delete_session closure must not run after timeout"
        );
        let _ = id;
        service.shutdown().await.expect("shutdown");
    }

    /// Item 8: once a background session is tombstoned, a journal write failure
    /// on the final settlement still settles the run in memory and clears
    /// `settling` instead of stranding a nonterminal run on a deleted session.
    #[tokio::test]
    async fn retiring_settlement_journal_failure_still_clears_settling_and_settles() {
        let service = probe_service(Duration::from_millis(10), Duration::from_millis(200));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        {
            let mut state = lock_state(&service.shared);
            let entry = state.runs.get_mut(&id).expect("run");
            entry.record.background = true;
            entry.record.session_created_by_run = true;
            entry.settling = true;
        }
        service
            .shared
            .config
            .journal_faults
            .fail_next_run_write_for(&id, Some(RunState::Completed));

        service
            .finish_retiring_settlement(RunSettlement {
                run: id.clone(),
                outcome: RunOutcome::Completed("background answer".into()),
            })
            .await;
        let record = service.get_run(&id).await.expect("run");
        assert_eq!(
            record.state,
            RunState::Completed,
            "tombstoned session's run must still settle terminal on journal failure: {record:?}"
        );
        assert!(!lock_state(&service.shared).runs[&id].settling);
        service.shutdown().await.expect("shutdown");
    }

    /// Item 8: `settling` runs do not block `active_run` in `submit_prompt` nor
    /// keep a settled session's `running` flag pinned.
    #[tokio::test]
    async fn settling_run_does_not_block_follow_up_or_running_clear() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(2));
        let (id, handle) = probe_run_state(&service, FakeHarness::new("fake"));
        let session = SessionId::new("s-probe");
        seed_session(&service, &session, true);
        {
            // A second nonterminal run on the same session that is already
            // committed to settlement (`settling == true`).
            let mut state = lock_state(&service.shared);
            let mut other_entry = state
                .runs
                .get(&id)
                .map(|entry| RunEntry {
                    record: entry.record.clone(),
                    watch: watch::channel(entry.record.clone()).0,
                    task: None,
                    turn: entry.turn.clone(),
                    send_abort: Arc::clone(&entry.send_abort),
                    prompt_sending: false,
                    prompt_taken: Arc::new(AtomicBool::new(false)),
                    awaiting_turn_start: false,
                    interrupt_error: None,
                    idle_seen: false,
                    interrupt_issued: false,
                    suppress_next_busy_interrupt: false,
                    settling: true,
                    held_waiting: false,
                })
                .expect("run entry");
            other_entry.record.id = RunId::new("run-other-settling");
            state
                .runs
                .insert(other_entry.record.id.clone(), other_entry);

            // First run settles terminal; the other run is only settling.
            let first = state.runs.get_mut(&id).expect("first run");
            let settled = settled_record(&first.record, &RunOutcome::Completed("ok".into()));
            first.record = settled.clone();
            first.settling = false;
            let mut updates = StateUpdates::default();
            clear_session_running_after_settle(&mut state, &settled, &mut updates);
        }
        assert!(
            !lock_state(&service.shared)
                .sessions
                .get(&HarnessId::new("fake"), &session)
                .expect("session row")
                .running,
            "settling runs do not count as another active run for running flag"
        );

        // submit_prompt's active_run must likewise ignore a settling run.
        {
            let mut state = lock_state(&service.shared);
            state.sessions.record_event(
                &HarnessId::new("fake"),
                None,
                &HarnessEvent::SessionStatus {
                    session: session.clone(),
                    state: SessionState::Busy,
                },
            );
            let first = state.runs.get_mut(&id).expect("first run");
            first.record.state = RunState::Running;
            first.settling = true;
        }
        {
            let mut state = lock_state(&service.shared);
            state.sessions.record_summary(
                &HarnessId::new("fake"),
                SessionSummary {
                    id: session.clone(),
                    title: "Session".into(),
                    parent: None,
                    directory: None,
                    updated_ms: 10,
                    created_ms: 5,
                    running: false,
                    origin: None,
                },
                None,
            );
        }
        service
            .submit_prompt(follow_up_request(&session))
            .await
            .expect("submit_prompt active_run excludes settling runs");
        let _ = handle;
        service.shutdown().await.expect("shutdown");
    }

    /// Item 9: `run_activity` entries are pruned on SessionDeleted, retire and
    /// instance stop instead of accumulating forever.
    #[tokio::test]
    async fn run_activity_prunes_deleted_retired_and_stopped_sessions() {
        let service = liveness_service(Duration::from_millis(10), Duration::from_secs(2));
        let (id, _handle) = probe_run_state(&service, FakeHarness::new("fake"));
        let _ = id;
        let key: InstanceKey = (HarnessId::new("fake"), None);
        let session = SessionId::new("s-probe");
        let has_activity = |key: &InstanceKey, session: &SessionId| {
            service
                .shared
                .run_activity
                .lock()
                .expect("run activity")
                .contains_key(&(key.clone(), session.clone()))
        };

        service.shared.note_run_activity(&key, &session);
        assert!(has_activity(&key, &session));
        service
            .shared
            .publish_harness_event(
                &key,
                HarnessEvent::SessionDeleted {
                    session: session.clone(),
                },
            )
            .await;
        assert!(
            !has_activity(&key, &session),
            "SessionDeleted must remove the session's run_activity entry"
        );

        service.shared.note_run_activity(&key, &session);
        service
            .retire_session(&HarnessId::new("fake"), None, &session)
            .await;
        assert!(
            !has_activity(&key, &session),
            "retire_session must remove the session's run_activity entry"
        );

        service.shared.note_run_activity(&key, &session);
        service.forget_instance_activity(&key);
        assert!(
            !has_activity(&key, &session),
            "forget_instance_activity must drop run_activity for the stopped instance"
        );
        service.shutdown().await.expect("shutdown");
    }
}
