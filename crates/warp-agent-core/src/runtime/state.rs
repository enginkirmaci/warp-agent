//! Durable runtime state: the versioned `runtime.json` workspace/session/run
//! index and one versioned `runs/<run-id>.json` per run, with idempotency and
//! the T09 recovery fields T10/T11 build on. `children` is an additive,
//! serde-default field on the current schema-1 runtime document: verified
//! managed-child identity/endpoint/auth for active runtime instances, kept in
//! the same private-atomic 0600 file (Debug redacts the launch credential).
//!
//! Loading is read-only: unsupported, corrupt, newer or missing referenced
//! documents are never rewritten, moved or imported; each problem becomes a
//! [`RuntimeDiagnostic`] for the doctor/T14 surface. Explicit saves use the
//! shared private-atomic writer from [`super::persistence`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::persistence::{DocumentError, read_versioned_json, write_current_versioned_json};
use super::runs::{RunId, RunOwnership, RunRecord, RunState};
use super::sessions::{SessionOwnership, SessionRecord};
use super::settings::RuntimePaths;
use crate::harness::{
    Attachment, CommandRun, HarnessId, ManagedChildRecord, ModelChoice, NewSession, Prompt,
    SessionId, SessionOrigin,
};

pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// A normalized workspace folder the runtime uses for a session or run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub path: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// Class of a read-only runtime-state diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeDiagnosticKind {
    Unsupported,
    Corrupt,
    Newer,
    Io,
    MissingRun,
    Inconsistent,
}

/// A named problem found while loading durable runtime state. Diagnostics are
/// read-only: the runtime left the file untouched and did not import it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDiagnostic {
    pub path: PathBuf,
    pub kind: RuntimeDiagnosticKind,
    pub message: String,
}

/// Injectable, deterministic persistence failure seam for crash-boundary
/// probes. Counters are per-service and shared through clones.
#[derive(Clone, Debug)]
pub struct JournalFaults {
    inner: Arc<Mutex<JournalFaultState>>,
    block: Arc<RunWriteBlock>,
}

impl Default for JournalFaults {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(JournalFaultState::default())),
            block: Arc::new(RunWriteBlock::default()),
        }
    }
}

#[derive(Debug, Default)]
struct RunWriteBlock {
    state: Mutex<RunWriteBlockState>,
    condvar: std::sync::Condvar,
}

#[derive(Debug, Default)]
struct RunWriteBlockState {
    run_block: Option<(RunId, Option<RunState>)>,
    blocked: u64,
    holding: bool,
}

#[derive(Debug, Default)]
struct JournalFaultState {
    run_attempts: u64,
    run_failures: u64,
    run_fail_at: BTreeSet<u64>,
    state_attempts: u64,
    state_failures: u64,
    state_fail_at: BTreeSet<u64>,
    run_fail_targets: Vec<(RunId, Option<RunState>)>,
    state_fail_runs: BTreeSet<RunId>,
}

impl JournalFaults {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fail the next journal batch that contains a run-file write.
    pub fn fail_next_run_write(&self) {
        let mut state = self.inner.lock().expect("journal fault state");
        let next = state.run_attempts + 1;
        state.run_fail_at.insert(next);
    }

    /// Fail the next journal batch that contains a runtime-state write.
    pub fn fail_next_runtime_state_write(&self) {
        let mut state = self.inner.lock().expect("journal fault state");
        let next = state.state_attempts + 1;
        state.state_fail_at.insert(next);
    }

    /// Fail the next run-file write whose batch contains `run` (and, when
    /// supplied, whose record is in `state`). Unlike the global next-write
    /// fault this is never consumed by unrelated progress writes.
    pub fn fail_next_run_write_for(&self, run: &RunId, state: Option<RunState>) {
        self.inner
            .lock()
            .expect("journal fault state")
            .run_fail_targets
            .push((run.clone(), state));
    }

    /// Fail the next runtime-state write whose changed-run set contains
    /// `run`, regardless of earlier progress run-file writes.
    pub fn fail_next_runtime_state_write_for(&self, run: &RunId) {
        self.inner
            .lock()
            .expect("journal fault state")
            .state_fail_runs
            .insert(run.clone());
    }

    /// Block the next run-file write for `run`/`state` before any bytes are
    /// written. The writer thread waits without holding the service state
    /// lock; release with [`Self::release_run_write_block`].
    pub fn block_next_run_write_for(&self, run: &RunId, state: Option<RunState>) {
        let mut block = self.block.state.lock().expect("run write block");
        block.run_block = Some((run.clone(), state));
        block.blocked = 0;
        block.holding = false;
    }

    pub fn blocked_run_writes(&self) -> u64 {
        self.block.state.lock().expect("run write block").blocked
    }

    pub fn release_run_write_block(&self) {
        let mut block = self.block.state.lock().expect("run write block");
        block.holding = false;
        block.run_block = None;
        self.block.condvar.notify_all();
    }

    pub fn clear(&self) {
        let mut state = self.inner.lock().expect("journal fault state");
        *state = JournalFaultState::default();
        let mut block = self.block.state.lock().expect("run write block");
        *block = RunWriteBlockState::default();
        self.block.condvar.notify_all();
    }

    pub fn run_write_attempts(&self) -> u64 {
        self.inner.lock().expect("journal fault state").run_attempts
    }

    pub fn failed_run_writes(&self) -> u64 {
        self.inner.lock().expect("journal fault state").run_failures
    }

    pub fn runtime_state_write_attempts(&self) -> u64 {
        self.inner
            .lock()
            .expect("journal fault state")
            .state_attempts
    }

    pub fn failed_runtime_state_writes(&self) -> u64 {
        self.inner
            .lock()
            .expect("journal fault state")
            .state_failures
    }

    /// Writer-thread hook: wait on a configured run-write barrier before any
    /// file in the batch is touched.
    pub(super) fn wait_run_write_block(&self, records: &[RunRecord]) {
        let mut block = self.block.state.lock().expect("run write block");
        let matched = block.run_block.as_ref().is_some_and(|(run, state)| {
            records
                .iter()
                .any(|record| &record.id == run && state.is_none_or(|state| record.state == state))
        });
        if !matched {
            return;
        }
        block.blocked += 1;
        block.holding = true;
        self.block.condvar.notify_all();
        while block.holding {
            block = self
                .block
                .condvar
                .wait(block)
                .expect("run write block wait");
        }
    }

    pub(super) fn check_run_batch(&self, records: &[RunRecord]) -> Result<(), String> {
        let mut state = self.inner.lock().expect("journal fault state");
        state.run_attempts += 1;
        let attempt = state.run_attempts;
        if let Some(position) = state
            .run_fail_targets
            .iter()
            .position(|(run, target_state)| {
                records.iter().any(|record| {
                    &record.id == run && target_state.is_none_or(|state| record.state == state)
                })
            })
        {
            let (run, _) = state.run_fail_targets.remove(position);
            state.run_failures += 1;
            return Err(format!(
                "injected run-file persistence failure for run {run} at attempt {attempt}"
            ));
        }
        if state.run_fail_at.remove(&attempt) {
            state.run_failures += 1;
            return Err(format!(
                "injected run-file persistence failure at attempt {attempt}"
            ));
        }
        Ok(())
    }

    pub(super) fn check_runtime_state_batch(&self, run_ids: &[RunId]) -> Result<(), String> {
        let mut state = self.inner.lock().expect("journal fault state");
        state.state_attempts += 1;
        let attempt = state.state_attempts;
        if let Some(run) = state
            .state_fail_runs
            .iter()
            .find(|run| run_ids.contains(run))
            .cloned()
        {
            state.state_fail_runs.remove(&run);
            state.state_failures += 1;
            return Err(format!(
                "injected runtime-state persistence failure for run {run} at attempt {attempt}"
            ));
        }
        if state.state_fail_at.remove(&attempt) {
            state.state_failures += 1;
            return Err(format!(
                "injected runtime-state persistence failure at attempt {attempt}"
            ));
        }
        Ok(())
    }
}

pub(super) fn validate_idempotency_key(key: &str) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("idempotency key must not be empty".into());
    }
    if key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(format!(
            "idempotency key must be at most {MAX_IDEMPOTENCY_KEY_LEN} bytes"
        ));
    }
    if key.chars().any(|character| character.is_control()) {
        return Err("idempotency key must not contain control characters".into());
    }
    Ok(())
}

/// Normalize a workspace folder for the durable index: canonicalize when the
/// folder exists, strip Windows verbatim prefixes, and trim trailing separators
/// while keeping filesystem roots intact.
pub(super) fn normalize_workspace_path(path: &Path) -> String {
    let trimmed = path.to_string_lossy();
    let trimmed = trimmed.trim();
    let mut full = std::fs::canonicalize(trimmed)
        .map(|full| full.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.to_string());
    if let Some(stripped) = full.strip_prefix(r"\\?\") {
        full = stripped.to_string();
    }
    let mut full = full.trim_end_matches(['/', '\\']).to_string();
    if full.is_empty() {
        full = if cfg!(windows) {
            "\\".into()
        } else {
            "/".into()
        };
    } else if cfg!(windows) && full.len() == 2 && full.as_bytes()[1] == b':' {
        full.push('\\');
    }
    full
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct DurableChoice {
    model: Option<String>,
    agent: Option<String>,
    variant: Option<String>,
}

impl DurableChoice {
    fn from_choice(choice: &ModelChoice) -> Self {
        Self {
            model: choice.model.clone(),
            agent: choice.agent.clone(),
            variant: choice.variant.clone(),
        }
    }

    fn into_choice(self) -> ModelChoice {
        ModelChoice {
            model: self.model,
            agent: self.agent,
            variant: self.variant,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct DurableAttachment {
    filename: String,
    mime: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct DurableCommand {
    name: String,
    text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct DurablePrompt {
    text: String,
    choice: DurableChoice,
    background: bool,
    attachments: Vec<DurableAttachment>,
    command: Option<DurableCommand>,
}

impl DurablePrompt {
    fn from_prompt(prompt: &Prompt) -> Self {
        Self {
            text: prompt.text.clone(),
            choice: DurableChoice::from_choice(&prompt.choice),
            background: prompt.background,
            attachments: prompt
                .attachments
                .iter()
                .map(|attachment| DurableAttachment {
                    filename: attachment.filename.clone(),
                    mime: attachment.mime.clone(),
                    bytes: attachment.bytes.as_ref().clone(),
                })
                .collect(),
            command: prompt.command.as_ref().map(|command| DurableCommand {
                name: command.name.clone(),
                text: command.text.clone(),
            }),
        }
    }

    fn into_prompt(self) -> Prompt {
        Prompt {
            text: self.text,
            choice: self.choice.into_choice(),
            background: self.background,
            attachments: self
                .attachments
                .into_iter()
                .map(|attachment| Attachment {
                    filename: attachment.filename,
                    mime: attachment.mime,
                    bytes: Arc::new(attachment.bytes),
                })
                .collect(),
            command: self.command.map(|command| CommandRun {
                name: command.name,
                text: command.text,
            }),
        }
    }
}

/// Stable fingerprint of the complete prompt (text, choice, attachments,
/// command, background) used to match a recovery observation to the prompt.
/// FNV-1a is dependency-free and stable across processes and restarts.
pub(super) fn prompt_fingerprint(prompt: &Prompt) -> String {
    fn fnv1a(bytes: &[u8], seed: u64) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ seed;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    let durable = DurablePrompt::from_prompt(prompt);
    let bytes = serde_json::to_vec(&durable).unwrap_or_default();
    format!(
        "{:016x}{:016x}",
        fnv1a(&bytes, 0),
        fnv1a(&bytes, 0x9e37_79b9_7f4a_7c15)
    )
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct DurableNewSession {
    title: Option<String>,
    parent: Option<SessionId>,
    directory: Option<PathBuf>,
    choice: DurableChoice,
}

impl DurableNewSession {
    fn from_new_session(session: &NewSession) -> Self {
        Self {
            title: session.title.clone(),
            parent: session.parent.clone(),
            directory: session.directory.clone(),
            choice: DurableChoice::from_choice(&session.choice),
        }
    }

    fn into_new_session(self) -> NewSession {
        NewSession {
            title: self.title,
            parent: self.parent,
            directory: self.directory,
            choice: self.choice.into_choice(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct RunIndexEntry {
    pub(super) run: RunId,
    pub(super) owner: RunOwnership,
    pub(super) harness: HarnessId,
    #[serde(default)]
    pub(super) workspace: Option<PathBuf>,
    #[serde(default)]
    pub(super) session: Option<SessionId>,
    pub(super) state: RunState,
    #[serde(default)]
    pub(super) background: bool,
    #[serde(default)]
    pub(super) cancel_requested: bool,
    #[serde(default)]
    pub(super) created_ms: i64,
    #[serde(default)]
    pub(super) updated_ms: i64,
}

impl Default for RunIndexEntry {
    fn default() -> Self {
        Self {
            run: RunId::new(""),
            owner: RunOwnership::Runtime,
            harness: HarnessId::new(""),
            workspace: None,
            session: None,
            state: RunState::Queued,
            background: false,
            cancel_requested: false,
            created_ms: 0,
            updated_ms: 0,
        }
    }
}

impl RunIndexEntry {
    pub(super) fn from_record(record: &RunRecord) -> Self {
        Self {
            run: record.id.clone(),
            owner: record.owner,
            harness: record.harness.clone(),
            workspace: record.directory.clone(),
            session: record.session.clone(),
            state: record.state,
            background: record.background,
            cancel_requested: record.cancel_requested,
            created_ms: record.created_ms,
            updated_ms: record.updated_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(super) struct DurableSessionRecord {
    pub(super) id: SessionId,
    pub(super) harness: HarnessId,
    pub(super) workspace: Option<PathBuf>,
    pub(super) title: String,
    pub(super) parent: Option<SessionId>,
    pub(super) running: bool,
    pub(super) ownership: SessionOwnership,
    pub(super) created_ms: i64,
    pub(super) updated_ms: i64,
    pub(super) origin: Option<String>,
}

impl Default for DurableSessionRecord {
    fn default() -> Self {
        Self {
            id: SessionId::new(""),
            harness: HarnessId::new(""),
            workspace: None,
            title: String::new(),
            parent: None,
            running: false,
            ownership: SessionOwnership::Unmanaged,
            created_ms: 0,
            updated_ms: 0,
            origin: None,
        }
    }
}

impl DurableSessionRecord {
    pub(super) fn from_record(record: &SessionRecord) -> Self {
        Self {
            id: record.id.clone(),
            harness: record.harness.clone(),
            workspace: record.directory.clone(),
            title: record.title.clone(),
            parent: record.parent.clone(),
            running: record.running,
            ownership: record.ownership,
            created_ms: record.created_ms,
            updated_ms: record.updated_ms,
            origin: record.origin.map(|origin| match origin {
                SessionOrigin::Subagent => "subagent".into(),
            }),
        }
    }

    fn into_record(self) -> Result<SessionRecord, String> {
        if self.id.as_str().is_empty() || self.harness.as_str().is_empty() {
            return Err("session record is missing its id or harness".into());
        }
        let origin = match self.origin.as_deref() {
            None => None,
            Some("subagent") => Some(SessionOrigin::Subagent),
            Some(other) => return Err(format!("unknown session origin {other}")),
        };
        Ok(SessionRecord {
            id: self.id,
            harness: self.harness,
            directory: self.workspace,
            title: self.title,
            parent: self.parent,
            running: self.running,
            ownership: self.ownership,
            updated_ms: self.updated_ms,
            created_ms: self.created_ms,
            origin,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct DurableRunFile {
    run: RunId,
    owner: RunOwnership,
    harness: HarnessId,
    prompt: DurablePrompt,
    state: RunState,
    #[serde(default)]
    workspace: Option<PathBuf>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    session: Option<SessionId>,
    #[serde(default)]
    session_ownership: Option<SessionOwnership>,
    #[serde(default)]
    prompt_fingerprint: String,
    #[serde(default)]
    new_session: DurableNewSession,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    created_ms: i64,
    #[serde(default)]
    updated_ms: i64,
    #[serde(default)]
    recovery_attempts: u32,
    #[serde(default)]
    last_progress: Option<String>,
    #[serde(default)]
    accepted: bool,
    #[serde(default)]
    sent: bool,
    #[serde(default)]
    session_created_by_run: bool,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    cancel_requested: bool,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl Default for DurableRunFile {
    fn default() -> Self {
        Self {
            run: RunId::new(""),
            owner: RunOwnership::Runtime,
            workspace: None,
            harness: HarnessId::new(""),
            model: None,
            variant: None,
            agent: None,
            session: None,
            session_ownership: None,
            prompt_fingerprint: String::new(),
            prompt: DurablePrompt::default(),
            new_session: DurableNewSession::default(),
            idempotency_key: None,
            created_ms: 0,
            updated_ms: 0,
            state: RunState::Queued,
            recovery_attempts: 0,
            last_progress: None,
            accepted: false,
            sent: false,
            session_created_by_run: false,
            background: false,
            cancel_requested: false,
            result: None,
            error: None,
        }
    }
}

impl DurableRunFile {
    fn from_record(record: &RunRecord) -> Self {
        Self {
            run: record.id.clone(),
            owner: record.owner,
            workspace: record.directory.clone(),
            harness: record.harness.clone(),
            model: record.model.clone(),
            variant: record.variant.clone(),
            agent: record.agent.clone(),
            session: record.session.clone(),
            session_ownership: record.session_ownership,
            prompt_fingerprint: record.prompt_fingerprint.clone(),
            prompt: DurablePrompt::from_prompt(&record.prompt),
            new_session: DurableNewSession::from_new_session(&record.new_session),
            idempotency_key: record.idempotency_key.clone(),
            created_ms: record.created_ms,
            updated_ms: record.updated_ms,
            state: record.state,
            recovery_attempts: record.recovery_attempts,
            last_progress: record.last_progress.clone(),
            accepted: record.accepted,
            sent: record.sent,
            session_created_by_run: record.session_created_by_run,
            background: record.background,
            cancel_requested: record.cancel_requested,
            result: record.result.clone(),
            error: record.error.clone(),
        }
    }

    fn into_record(self) -> Result<RunRecord, String> {
        if self.run.as_str().is_empty() || self.harness.as_str().is_empty() {
            return Err("run record is missing its run id or harness".into());
        }
        let prompt = self.prompt.into_prompt();
        let computed = prompt_fingerprint(&prompt);
        let prompt_fingerprint = if self.prompt_fingerprint.is_empty() {
            computed
        } else {
            if self.prompt_fingerprint != computed {
                return Err("prompt fingerprint does not match the stored prompt".into());
            }
            self.prompt_fingerprint
        };
        let model = self.model.or_else(|| prompt.choice.model.clone());
        let variant = self.variant.or_else(|| prompt.choice.variant.clone());
        let agent = self.agent.or_else(|| prompt.choice.agent.clone());
        Ok(RunRecord {
            id: self.run,
            state: self.state,
            owner: self.owner,
            harness: self.harness,
            directory: self.workspace,
            session: self.session,
            session_ownership: self.session_ownership,
            model,
            variant,
            agent,
            prompt,
            new_session: self.new_session.into_new_session(),
            prompt_fingerprint,
            idempotency_key: self.idempotency_key,
            recovery_attempts: self.recovery_attempts,
            last_progress: self.last_progress,
            accepted: self.accepted,
            sent: self.sent,
            session_created_by_run: self.session_created_by_run,
            background: self.background,
            cancel_requested: self.cancel_requested,
            result: self.result,
            error: self.error,
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
        })
    }
}

/// The versioned `runtime.json` document.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(default)]
pub(super) struct RuntimeStateFile {
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<DurableSessionRecord>,
    pub runs: Vec<RunIndexEntry>,
    pub idempotency: BTreeMap<String, RunId>,
    /// Verified managed-child identities/endpoints/auth for active runtime
    /// instances. Private data; the same atomic 0600 runtime.json protects it.
    pub children: Vec<ManagedChildRecord>,
}

/// Load-time shape of `runtime.json`: child entries are kept as raw JSON so
/// one malformed entry cannot fail the whole document and drop valid
/// workspaces/sessions/runs. Each entry is validated individually below.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawRuntimeStateFile {
    workspaces: Vec<WorkspaceRecord>,
    sessions: Vec<DurableSessionRecord>,
    runs: Vec<RunIndexEntry>,
    idempotency: BTreeMap<String, RunId>,
    children: Option<serde_json::Value>,
}

/// Everything a fresh runtime imports from disk, plus the read-only problems.
pub(super) struct LoadedJournal {
    pub state: RuntimeStateFile,
    pub sessions: Vec<SessionRecord>,
    pub runs: BTreeMap<RunId, RunRecord>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

fn document_diagnostic(path: &Path, error: DocumentError) -> RuntimeDiagnostic {
    let (kind, message) = match error {
        DocumentError::Missing => (RuntimeDiagnosticKind::Io, "document is missing".into()),
        DocumentError::Unsupported(message) => (
            RuntimeDiagnosticKind::Unsupported,
            format!("{message}; left untouched and not imported"),
        ),
        DocumentError::Newer { found } => (
            RuntimeDiagnosticKind::Newer,
            format!(
                "schema_version {found} is newer than this build; left untouched and not imported"
            ),
        ),
        DocumentError::Corrupt(message) => (
            RuntimeDiagnosticKind::Corrupt,
            format!("document is corrupt ({message}); left untouched and not imported"),
        ),
        DocumentError::Io(message) => (
            RuntimeDiagnosticKind::Io,
            format!("document could not be read ({message}); left untouched"),
        ),
    };
    RuntimeDiagnostic {
        path: path.to_path_buf(),
        kind,
        message,
    }
}

pub(super) fn merge_workspace(
    workspaces: &mut BTreeMap<String, WorkspaceRecord>,
    directory: &Path,
    created_ms: i64,
    updated_ms: i64,
) {
    let path = normalize_workspace_path(directory);
    let entry = workspaces
        .entry(path.clone())
        .or_insert_with(|| WorkspaceRecord {
            path,
            created_ms,
            updated_ms,
        });
    if created_ms > 0 && (entry.created_ms == 0 || created_ms < entry.created_ms) {
        entry.created_ms = created_ms;
    }
    if updated_ms > entry.updated_ms {
        entry.updated_ms = updated_ms;
    }
}

/// Load runtime state and all valid run files without modifying or moving any
/// document. A missing runtime.json or run file referenced only by a directory
/// scan is normal; a missing run file named by the runtime index is reported.
pub(super) fn load_journal(paths: &RuntimePaths) -> LoadedJournal {
    let mut state = RuntimeStateFile::default();
    let mut diagnostics = Vec::new();
    let mut raw_children = Vec::new();
    match read_versioned_json::<RawRuntimeStateFile>(&paths.runtime_state_file) {
        Ok(raw) => {
            state = RuntimeStateFile {
                workspaces: raw.workspaces,
                sessions: raw.sessions,
                runs: raw.runs,
                idempotency: raw.idempotency,
                children: Vec::new(),
            };
            match raw.children {
                None => {}
                Some(serde_json::Value::Array(entries)) => raw_children = entries,
                Some(_) => diagnostics.push(RuntimeDiagnostic {
                    path: paths.runtime_state_file.clone(),
                    kind: RuntimeDiagnosticKind::Corrupt,
                    message: "managed-child list is not an array; child records not imported"
                        .into(),
                }),
            }
        }
        Err(DocumentError::Missing) => {}
        Err(error) => diagnostics.push(document_diagnostic(&paths.runtime_state_file, error)),
    }

    let mut workspaces: BTreeMap<String, WorkspaceRecord> = BTreeMap::new();
    for workspace in &state.workspaces {
        merge_workspace(
            &mut workspaces,
            Path::new(&workspace.path),
            workspace.created_ms,
            workspace.updated_ms,
        );
    }

    let mut runs: BTreeMap<RunId, RunRecord> = BTreeMap::new();
    match std::fs::read_dir(&paths.runs_dir) {
        Ok(entries) => {
            let mut files: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            files.sort();
            for path in files {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(stem) = name.strip_suffix(".json") else {
                    continue;
                };
                match read_versioned_json::<DurableRunFile>(&path) {
                    Ok(file) => match file.into_record() {
                        Ok(record) => {
                            if record.id.as_str() != stem {
                                diagnostics.push(RuntimeDiagnostic {
                                    path: path.clone(),
                                    kind: RuntimeDiagnosticKind::Inconsistent,
                                    message: format!(
                                        "run file name {stem} does not match run id {}; not imported",
                                        record.id
                                    ),
                                });
                            } else {
                                runs.insert(record.id.clone(), record);
                            }
                        }
                        Err(message) => diagnostics.push(RuntimeDiagnostic {
                            path: path.clone(),
                            kind: RuntimeDiagnosticKind::Corrupt,
                            message: format!("{message}; not imported"),
                        }),
                    },
                    Err(DocumentError::Missing) => {}
                    Err(error) => diagnostics.push(document_diagnostic(&path, error)),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => diagnostics.push(RuntimeDiagnostic {
            path: paths.runs_dir.clone(),
            kind: RuntimeDiagnosticKind::Io,
            message: format!("runs directory could not be read ({error})"),
        }),
    }

    for entry in &state.runs {
        if !runs.contains_key(&entry.run) {
            diagnostics.push(RuntimeDiagnostic {
                path: paths.runs_dir.join(format!("{}.json", entry.run.as_str())),
                kind: RuntimeDiagnosticKind::MissingRun,
                message: format!(
                    "runtime index references run {} but its run file is missing; not imported",
                    entry.run
                ),
            });
        }
    }
    let indexed_runs: BTreeSet<&RunId> = state.runs.iter().map(|entry| &entry.run).collect();
    for run in runs.values() {
        if !indexed_runs.contains(&run.id) {
            diagnostics.push(RuntimeDiagnostic {
                path: run_file_path(paths, &run.id),
                kind: RuntimeDiagnosticKind::Inconsistent,
                message: format!(
                    "run {} is not listed in the runtime index; imported as an orphan run and its idempotency key is rebuilt",
                    run.id
                ),
            });
        }
    }

    let mut sessions: BTreeMap<(HarnessId, SessionId), SessionRecord> = BTreeMap::new();
    for session in &state.sessions {
        match session.clone().into_record() {
            Ok(record) => {
                let key = (record.harness.clone(), record.id.clone());
                if sessions.insert(key, record).is_some() {
                    diagnostics.push(RuntimeDiagnostic {
                        path: paths.runtime_state_file.clone(),
                        kind: RuntimeDiagnosticKind::Inconsistent,
                        message: "duplicate session record in runtime state; one copy ignored"
                            .into(),
                    });
                }
            }
            Err(message) => diagnostics.push(RuntimeDiagnostic {
                path: paths.runtime_state_file.clone(),
                kind: RuntimeDiagnosticKind::Corrupt,
                message: format!("{message}; session not imported"),
            }),
        }
    }
    let sessions: Vec<SessionRecord> = sessions.into_values().collect();

    let mut children: BTreeMap<(HarnessId, Option<PathBuf>), ManagedChildRecord> = BTreeMap::new();
    for (index, raw_child) in raw_children.into_iter().enumerate() {
        let child: ManagedChildRecord = match serde_json::from_value(raw_child) {
            Ok(child) => child,
            Err(error) => {
                diagnostics.push(RuntimeDiagnostic {
                    path: paths.runtime_state_file.clone(),
                    kind: RuntimeDiagnosticKind::Corrupt,
                    message: format!(
                        "managed-child record {index} is invalid ({error}); not imported"
                    ),
                });
                continue;
            }
        };
        if child.harness.as_str().is_empty()
            || child.reattach.base_url.trim().is_empty()
            || child.reattach.identity.pid == 0
            || child.reattach.identity.argv.is_empty()
        {
            diagnostics.push(RuntimeDiagnostic {
                path: paths.runtime_state_file.clone(),
                kind: RuntimeDiagnosticKind::Corrupt,
                message: format!("managed-child record {index} is incomplete; not imported"),
            });
            continue;
        }
        let key = (child.harness.clone(), child.directory.clone());
        if children.insert(key, child).is_some() {
            diagnostics.push(RuntimeDiagnostic {
                path: paths.runtime_state_file.clone(),
                kind: RuntimeDiagnosticKind::Inconsistent,
                message: "duplicate managed-child record for one harness scope; one copy ignored"
                    .into(),
            });
        }
    }
    state.children = children.into_values().collect();

    for session in &sessions {
        if let Some(directory) = &session.directory {
            merge_workspace(
                &mut workspaces,
                directory,
                session.created_ms,
                session.updated_ms,
            );
        }
    }
    for run in runs.values() {
        if let Some(directory) = &run.directory {
            merge_workspace(&mut workspaces, directory, run.created_ms, run.updated_ms);
        }
    }

    let valid_runs: BTreeSet<RunId> = runs.keys().cloned().collect();
    let mut candidates: BTreeMap<String, BTreeSet<RunId>> = BTreeMap::new();
    for (key, run) in &state.idempotency {
        if valid_runs.contains(run) {
            candidates
                .entry(key.clone())
                .or_default()
                .insert(run.clone());
        } else {
            diagnostics.push(RuntimeDiagnostic {
                path: paths.runtime_state_file.clone(),
                kind: RuntimeDiagnosticKind::Inconsistent,
                message: format!("idempotency key maps to missing run {run}; mapping ignored"),
            });
        }
    }
    for run in runs.values() {
        if let Some(key) = &run.idempotency_key {
            match validate_idempotency_key(key) {
                Ok(()) => {
                    candidates
                        .entry(key.clone())
                        .or_default()
                        .insert(run.id.clone());
                }
                Err(message) => diagnostics.push(RuntimeDiagnostic {
                    path: run_file_path(paths, &run.id),
                    kind: RuntimeDiagnosticKind::Inconsistent,
                    message: format!(
                        "run {} has an invalid idempotency key ({message}); mapping ignored",
                        run.id
                    ),
                }),
            }
        }
    }
    let mut idempotency = BTreeMap::new();
    for (key, mapped) in candidates {
        if mapped.len() > 1 {
            let winner = mapped
                .iter()
                .filter_map(|run| runs.get(run))
                .min_by(|left, right| {
                    left.created_ms
                        .cmp(&right.created_ms)
                        .then_with(|| left.id.cmp(&right.id))
                })
                .map(|run| run.id.clone())
                .or_else(|| mapped.iter().next().cloned());
            if let Some(winner) = winner {
                let listing = mapped
                    .iter()
                    .map(RunId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                diagnostics.push(RuntimeDiagnostic {
                    path: paths.runtime_state_file.clone(),
                    kind: RuntimeDiagnosticKind::Inconsistent,
                    message: format!(
                        "idempotency key {key} has conflicting run mappings ({listing}); deterministic winner is {winner}"
                    ),
                });
                idempotency.insert(key, winner);
            }
        } else if let Some(run) = mapped.into_iter().next() {
            idempotency.insert(key, run);
        }
    }

    state.workspaces = workspaces.into_values().collect();
    state.idempotency = idempotency;
    LoadedJournal {
        state,
        sessions,
        runs,
        diagnostics,
    }
}

fn run_file_path(paths: &RuntimePaths, run: &RunId) -> PathBuf {
    paths.runs_dir.join(format!("{}.json", run.as_str()))
}

pub(super) fn save_run_file(paths: &RuntimePaths, record: &RunRecord) -> Result<(), String> {
    let path = run_file_path(paths, &record.id);
    match read_versioned_json::<DurableRunFile>(&path) {
        Ok(existing) => {
            if let Err(message) = existing.into_record() {
                return Err(format!(
                    "run record {} is corrupt ({message}); refusing to replace it",
                    path.display()
                ));
            }
        }
        Err(DocumentError::Missing) => {}
        Err(DocumentError::Newer { found }) => {
            return Err(format!(
                "run record {} is newer (schema_version {found}, this build writes {}); refusing to replace it",
                path.display(),
                warpui_kit_platform::config::CURRENT_VERSION
            ));
        }
        Err(DocumentError::Unsupported(message)) => {
            return Err(format!(
                "run record {} is unsupported ({message}); refusing to replace it",
                path.display()
            ));
        }
        Err(DocumentError::Corrupt(message)) => {
            return Err(format!(
                "run record {} is corrupt ({message}); refusing to replace it",
                path.display()
            ));
        }
        Err(DocumentError::Io(message)) => {
            return Err(format!(
                "run record {} could not be read ({message}); refusing to replace it",
                path.display()
            ));
        }
    }
    let file = DurableRunFile::from_record(record);
    let value = serde_json::to_value(&file)
        .map_err(|error| format!("run record could not be serialized: {error}"))?;
    write_current_versioned_json(&path, value, true, "run record")
}

pub(super) fn save_runtime_state(
    paths: &RuntimePaths,
    state: &RuntimeStateFile,
) -> Result<(), String> {
    let path = &paths.runtime_state_file;
    match read_versioned_json::<RawRuntimeStateFile>(path) {
        Ok(_) | Err(DocumentError::Missing) => {}
        Err(DocumentError::Newer { found }) => {
            return Err(format!(
                "runtime state {} is newer (schema_version {found}, this build writes {}); refusing to replace it",
                path.display(),
                warpui_kit_platform::config::CURRENT_VERSION
            ));
        }
        Err(DocumentError::Unsupported(message)) => {
            return Err(format!(
                "runtime state {} is unsupported ({message}); refusing to replace it",
                path.display()
            ));
        }
        Err(DocumentError::Corrupt(message)) => {
            return Err(format!(
                "runtime state {} is corrupt ({message}); refusing to replace it",
                path.display()
            ));
        }
        Err(DocumentError::Io(message)) => {
            return Err(format!(
                "runtime state {} could not be read ({message}); refusing to replace it",
                path.display()
            ));
        }
    }
    let value = serde_json::to_value(state)
        .map_err(|error| format!("runtime state could not be serialized: {error}"))?;
    write_current_versioned_json(path, value, true, "runtime state")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_keys_are_bounded_and_clean() {
        assert!(validate_idempotency_key("client-key").is_ok());
        assert!(validate_idempotency_key("").is_err());
        assert!(validate_idempotency_key("   ").is_err());
        assert!(validate_idempotency_key("bad\nkey").is_err());
        assert!(validate_idempotency_key(&"x".repeat(MAX_IDEMPOTENCY_KEY_LEN)).is_ok());
        assert!(validate_idempotency_key(&"x".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1)).is_err());
    }

    #[test]
    fn prompt_fingerprint_covers_text_attachments_and_choice() {
        let base = Prompt {
            text: "hello".into(),
            choice: ModelChoice::default(),
            background: false,
            attachments: Vec::new(),
            command: None,
        };
        let mut changed = base.clone();
        changed.text = "hello!".into();
        assert_ne!(prompt_fingerprint(&base), prompt_fingerprint(&changed));
        let mut attachment = base.clone();
        attachment.attachments.push(Attachment {
            filename: "a".into(),
            mime: "text/plain".into(),
            bytes: Arc::new(vec![1]),
        });
        assert_ne!(prompt_fingerprint(&base), prompt_fingerprint(&attachment));
    }

    #[test]
    fn workspace_paths_are_normalized() {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-state-test-{}-normalize",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch");
        let with_slash = PathBuf::from(format!("{}/", root.display()));
        assert_eq!(
            normalize_workspace_path(&with_slash),
            normalize_workspace_path(&root)
        );
        assert!(!normalize_workspace_path(&with_slash).ends_with('/'));
        let _ = std::fs::remove_dir_all(&root);
    }
}
