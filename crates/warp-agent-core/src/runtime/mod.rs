//! Headless runtime: one service owns a harness registry, the live harness
//! host, the session index and the typed event stream.
//!
//! The modules are deliberately independent of any window, wire server or
//! command-line parser. [`RuntimeService`] is the handle a host program drives;
//! [`SessionIndex`] is the pure state behind its session view, ready for the
//! prompt/ownership and durable-state work that builds on it.

mod journal;
mod permissions;
mod persistence;
mod runs;
mod service;
mod sessions;
mod settings;
mod state;
mod turns;

pub use crate::settings::ModelInfo;
pub use permissions::{
    AskEvent, AskFailure, AskKind, AskOutcome, AskRecord, AskRequest, AskResolution, AskResolvedBy,
    AutoAllowClock, AutoAllowPolicy, AutoAllowTick, SystemAutoAllowClock,
};
pub use runs::{RunEvent, RunId, RunOwnership, RunRecord, RunState};
pub use service::{
    HarnessAvailability, HarnessMetadata, LifecycleEvent, RuntimeEvent, RuntimeService,
    RuntimeServiceConfig, ServiceError,
};
pub use sessions::{SessionEvent, SessionIndex, SessionOwnership, SessionRecord};
pub use settings::{RuntimeDefaults, RuntimePaths};
pub use state::{
    JournalFaults, MAX_IDEMPOTENCY_KEY_LEN, RuntimeDiagnostic, RuntimeDiagnosticKind,
    WorkspaceRecord, normalize_workspace_path,
};
pub use turns::RunPromptRequest;
