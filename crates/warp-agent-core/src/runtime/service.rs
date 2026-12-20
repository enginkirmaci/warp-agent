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

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_channel::{Receiver, Sender, unbounded};
use serde_json::Value;
use tokio::task::JoinHandle;

use super::sessions::{SessionEvent, SessionIndex, SessionOwnership, SessionRecord};
use crate::harness::call::Call;
use crate::harness::{
    ConnectionKind, Harness, HarnessCapabilities, HarnessError, HarnessEvent, HarnessHandle,
    HarnessHealth, HarnessHost, HarnessId, HarnessRegistry, InstanceScope, Model, NewSession,
    SessionId,
};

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
#[derive(Clone, Debug, Default)]
pub struct RuntimeServiceConfig {
    pub disabled_harnesses: BTreeSet<HarnessId>,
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
    phase: ServicePhase,
}

struct ServiceShared {
    registry: HarnessRegistry,
    config: RuntimeServiceConfig,
    host: Mutex<HarnessHost>,
    lifecycle: tokio::sync::Mutex<()>,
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
            shared.publish_harness_event(&key, event);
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

impl ServiceShared {
    fn emit(&self, event: RuntimeEvent) {
        let mut state = lock_state(self);
        publish_events(&mut state, std::slice::from_ref(&event));
    }

    fn emit_lifecycle(&self, event: LifecycleEvent) {
        self.emit(RuntimeEvent::Lifecycle(event));
    }

    /// Apply one adapter event to the session index and forward it, together
    /// with any session change, in one ordered publish. A pump that woke after
    /// its instance was removed or its service started closing drops the event
    /// here instead of resurrecting a cleared record.
    fn publish_harness_event(&self, key: &InstanceKey, event: HarnessEvent) {
        let mut state = lock_state(self);
        if state.phase != ServicePhase::Open || !state.instances.contains_key(key) {
            return;
        }
        let session_event = state
            .sessions
            .record_event(&key.0, key.1.as_deref(), &event);
        let mut events = Vec::with_capacity(2);
        events.push(RuntimeEvent::Harness {
            harness: key.0.clone(),
            directory: key.1.clone(),
            event,
        });
        if let Some(session_event) = session_event {
            events.push(RuntimeEvent::Session(session_event));
        }
        publish_events(&mut state, &events);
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
        let host = HarnessHost::new(registry.clone());
        Self {
            shared: Arc::new(ServiceShared {
                registry,
                config,
                host: Mutex::new(host),
                lifecycle: tokio::sync::Mutex::new(()),
                state: Mutex::new(ServiceState {
                    sessions: SessionIndex::new(),
                    subscribers: Vec::new(),
                    instances: BTreeMap::new(),
                    pending: BTreeSet::new(),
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
        let entry = {
            let mut state = lock_state(&self.shared);
            state.instances.remove(&key)
        };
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
        let session_ids: Vec<SessionId> =
            summaries.iter().map(|summary| summary.id.clone()).collect();
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            return Err(ServiceError::Shutdown);
        }
        let mut events = Vec::new();
        for summary in summaries {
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
        let (entries, pending) = {
            let mut state = lock_state(&self.shared);
            if state.phase == ServicePhase::Closed {
                return Ok(());
            }
            state.phase = ServicePhase::Closing;
            let entries: Vec<(InstanceKey, RunningInstance)> =
                std::mem::take(&mut state.instances).into_iter().collect();
            let pending: Vec<InstanceKey> = state.pending.iter().cloned().collect();
            (entries, pending)
        };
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
        if check_disabled && self.shared.config.is_disabled(harness) {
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
        if self.shared.config.is_disabled(harness) {
            return HarnessAvailability::Disabled;
        }
        if descriptor.factory.is_some() || registered {
            HarnessAvailability::Available
        } else {
            HarnessAvailability::Unavailable(format!("harness {harness} has no adapter"))
        }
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
        {
            let state = lock_state(&self.shared);
            if state.phase != ServicePhase::Open {
                return Err(ServiceError::Shutdown);
            }
            if state.instances.contains_key(&key) {
                drop(state);
                return self.metadata_for_key(&key).await;
            }
        }
        let executable = self
            .shared
            .registry
            .get(&key.0)
            .map(|descriptor| descriptor.default_executable.to_string())
            .ok_or_else(|| ServiceError::from(HarnessError::UnknownHarness(key.0.to_string())))?;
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
        let mut state = lock_state(&self.shared);
        if state.phase != ServicePhase::Open {
            drop(state);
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
        drop(state);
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessRegistry;
    use async_channel::TryRecvError;

    #[tokio::test]
    async fn stale_events_are_dropped_when_untracked_or_closing() {
        let service = RuntimeService::new(HarnessRegistry::new());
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
        let service = RuntimeService::new(HarnessRegistry::new());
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
}
