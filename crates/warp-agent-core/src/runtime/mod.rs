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
pub use settings::{RuntimeDefaults, RuntimePaths, validate_settings_value};
pub use state::{
    JournalFaults, MAX_IDEMPOTENCY_KEY_LEN, RuntimeDiagnostic, RuntimeDiagnosticKind,
    WorkspaceRecord, normalize_workspace_path,
};
pub use turns::RunPromptRequest;

/// Read-only runtime document inspection for the CLI doctor. Never writes,
/// repairs, starts harnesses or imports a corrupt document.
#[derive(Clone, Debug, Default)]
pub struct RuntimeInspection {
    pub diagnostics: Vec<RuntimeDiagnostic>,
    pub managed_children: usize,
}

/// Read runtime.json and run files through the same read-only loader the host
/// uses, returning diagnostics plus the count of recorded managed children.
pub fn inspect_runtime_state(paths: &RuntimePaths) -> RuntimeInspection {
    let loaded = state::load_journal(paths);
    RuntimeInspection {
        diagnostics: loaded.diagnostics,
        managed_children: loaded.state.children.len(),
    }
}
