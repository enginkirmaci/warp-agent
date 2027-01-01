//! T10 recovery reconciliation: a pure policy over durable run facts and
//! adapter-neutral turn observation, plus the host-facing report types.
//!
//! The runtime service performs the I/O (ensure the harness, observe the
//! session, journal the attempt, send the bounded prompt) and applies the
//! decision transactionally. No adapter id or protocol branch lives here.

mod adopt;
mod reconcile;

pub use adopt::{
    AdoptFailure, AdoptedChild, AdoptionReport, managed_child_is_current,
    reap_stale_children_after_adoption, stop_recorded_children, verify_record,
};
pub use reconcile::{
    MAX_RECOVERY_ATTEMPTS, RecoveryDecision, decide_missing_session, decide_recovery,
};

use crate::harness::{Prompt, TurnObservationRequest};
use crate::runtime::{RunId, RunRecord, RunState};

/// The continuation prompt text for a run. It is deliberately distinct from
/// the original prompt and stable across restarts, so adapters can match it in
/// the recorded transcript without knowing recovery semantics.
pub fn recovery_continuation_text(run: &RunId) -> String {
    format!(
        "The host restarted while this turn was in progress. Continue from the recorded \
         transcript without repeating completed actions. (recovered run {})",
        run.as_str()
    )
}

/// The prompt the runtime sends for an idle-with-recorded-prompt recovery.
pub fn recovery_continuation_prompt(record: &RunRecord) -> Prompt {
    Prompt {
        text: recovery_continuation_text(&record.id),
        choice: record.prompt.choice.clone(),
        background: record.prompt.background,
        attachments: Vec::new(),
        command: None,
        skill: None,
    }
}

/// Prompt texts an adapter should look for in the session transcript: the
/// original prompt (or command) and the stable recovery continuation prompt.
pub fn recovery_prompt_texts(record: &RunRecord) -> Vec<String> {
    let mut texts = Vec::new();
    let mut push = |text: &str| {
        if !text.trim().is_empty() && !texts.iter().any(|existing: &String| existing == text) {
            texts.push(text.to_string());
        }
    };
    push(&record.prompt.text);
    if let Some(command) = &record.prompt.command {
        push(&command.text);
    }
    push(&recovery_continuation_text(&record.id));
    texts
}

/// Build the adapter observation request for a recovered run.
pub fn recovery_observation_request(record: &RunRecord) -> TurnObservationRequest {
    TurnObservationRequest::new(recovery_prompt_texts(record)).with_since_ms(record.created_ms)
}

/// One per-run outcome of an explicit recovery pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryOutcome {
    Completed { run: RunId, result: Option<String> },
    Reattached { run: RunId },
    Waiting { run: RunId, reason: Option<String> },
    Continuation { run: RunId, attempt: u32 },
    Resubmitted { run: RunId, attempt: u32 },
    Cancelled { run: RunId },
    Interrupted { run: RunId, reason: String },
    Failed { run: RunId, reason: String },
    Skipped { run: RunId, reason: String },
    Blocked { run: RunId, reason: String },
}

impl RecoveryOutcome {
    pub fn run(&self) -> &RunId {
        match self {
            Self::Completed { run, .. }
            | Self::Reattached { run }
            | Self::Waiting { run, .. }
            | Self::Continuation { run, .. }
            | Self::Resubmitted { run, .. }
            | Self::Cancelled { run }
            | Self::Interrupted { run, .. }
            | Self::Failed { run, .. }
            | Self::Skipped { run, .. }
            | Self::Blocked { run, .. } => run,
        }
    }

    pub fn state(&self) -> Option<RunState> {
        match self {
            Self::Completed { .. } => Some(RunState::Completed),
            Self::Reattached { .. } | Self::Continuation { .. } | Self::Resubmitted { .. } => {
                Some(RunState::Running)
            }
            Self::Waiting { .. } => Some(RunState::Waiting),
            Self::Cancelled { .. } => Some(RunState::Cancelled),
            Self::Interrupted { .. } => Some(RunState::Interrupted),
            Self::Failed { .. } => Some(RunState::Failed),
            Self::Skipped { .. } | Self::Blocked { .. } => None,
        }
    }
}

/// The report from one explicit [`crate::runtime::RuntimeService::recover`]
/// call, one entry per durable nonterminal run considered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub runs: Vec<RecoveryOutcome>,
}

impl RecoveryReport {
    pub fn outcome(&self, run: &RunId) -> Option<&RecoveryOutcome> {
        self.runs.iter().find(|outcome| outcome.run() == run)
    }
}
