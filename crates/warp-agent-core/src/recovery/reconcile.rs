//! The pure T10 recovery decision policy. It reads only durable run facts and
//! an adapter-neutral [`TurnObservation`]; the runtime service owns all I/O
//! and journaling around it.

use crate::harness::{FormRequest, PermissionRequest, TurnObservation};
use crate::runtime::{RunRecord, RunState};

/// Maximum automatic recovery attempts for one run without observed new
/// assistant/tool progress.
pub const MAX_RECOVERY_ATTEMPTS: u32 = 3;

/// What the runtime should do for one eligible durable run.
#[derive(Clone, Debug, PartialEq)]
pub enum RecoveryDecision {
    /// Persist a completed result without prompting.
    Completed { result: String },
    /// Follow the still-active turn without prompting.
    Reattach,
    /// Restore the pending harness asks and keep the run Waiting.
    RestoreWaiting {
        permissions: Vec<PermissionRequest>,
        questions: Vec<FormRequest>,
    },
    /// Keep the run Waiting and persist an explicit unresolved-ask reason.
    KeepWaiting { reason: String },
    /// Send one recovery continuation prompt to the recorded session.
    Continue { prompt_text: String },
    /// Re-submit the original prompt once to the same (or newly created)
    /// session.
    ResubmitOriginal,
    /// Persist an interrupted outcome with a visible reason.
    Interrupt { reason: String },
}

fn wait_unresolved_reason(record: &RunRecord) -> String {
    format!(
        "waiting: backend no longer exposes the pending permission or question for run {}; keeping it waiting",
        record.id
    )
}

fn attempt_limit_reason() -> String {
    format!(
        "recovery attempt limit reached ({MAX_RECOVERY_ATTEMPTS} attempts without new assistant or tool progress)"
    )
}

/// Decide recovery for a durable run whose adapter produced a turn
/// observation. `attempted_this_restart` is true when this host already sent a
/// recovery prompt for the run (the at-most-one-per-restart bound).
///
/// Cancel intent, ownership eligibility, missing harness errors and the actual
/// journaling/prompt I/O are handled by the runtime around this policy.
pub fn decide_recovery(
    record: &RunRecord,
    observation: &TurnObservation,
    attempted_this_restart: bool,
) -> RecoveryDecision {
    match observation {
        TurnObservation::Completed { result, .. } => RecoveryDecision::Completed {
            result: result.clone(),
        },
        TurnObservation::Active { .. } => RecoveryDecision::Reattach,
        TurnObservation::Waiting {
            permissions,
            questions,
            ..
        } => {
            if permissions.is_empty() && questions.is_empty() {
                RecoveryDecision::KeepWaiting {
                    reason: wait_unresolved_reason(record),
                }
            } else {
                RecoveryDecision::RestoreWaiting {
                    permissions: permissions.clone(),
                    questions: questions.clone(),
                }
            }
        }
        TurnObservation::IdleWithPrompt { .. } => {
            if record.state == RunState::Waiting {
                RecoveryDecision::KeepWaiting {
                    reason: wait_unresolved_reason(record),
                }
            } else if record.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
                RecoveryDecision::Interrupt {
                    reason: attempt_limit_reason(),
                }
            } else if attempted_this_restart {
                RecoveryDecision::Interrupt {
                    reason: "recovery continuation made no progress after the previous attempt"
                        .into(),
                }
            } else {
                RecoveryDecision::Continue {
                    prompt_text: crate::recovery::recovery_continuation_text(&record.id),
                }
            }
        }
        TurnObservation::NeverAccepted => {
            if record.state == RunState::Waiting {
                RecoveryDecision::KeepWaiting {
                    reason: wait_unresolved_reason(record),
                }
            } else if record.sent || record.accepted {
                RecoveryDecision::Interrupt {
                    reason: "durable send facts say the prompt may have reached the turn; refusing to resubmit the original prompt".into(),
                }
            } else if record.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
                RecoveryDecision::Interrupt {
                    reason: attempt_limit_reason(),
                }
            } else if attempted_this_restart || record.recovery_attempts > 0 {
                RecoveryDecision::Interrupt {
                    reason:
                        "prompt was not accepted and the original prompt was already resubmitted"
                            .into(),
                }
            } else {
                RecoveryDecision::ResubmitOriginal
            }
        }
        TurnObservation::MissingSession => RecoveryDecision::Interrupt {
            reason: format!(
                "session {} is missing from harness {}",
                record
                    .session
                    .as_ref()
                    .map(|session| session.as_str())
                    .unwrap_or("<none>"),
                record.harness
            ),
        },
        TurnObservation::Indeterminate { reason } => RecoveryDecision::Interrupt {
            reason: reason.clone(),
        },
    }
}

/// Decide recovery for a run that never recorded a session id.
pub fn decide_missing_session(
    record: &RunRecord,
    attempted_this_restart: bool,
) -> RecoveryDecision {
    if record.sent || record.accepted {
        RecoveryDecision::Interrupt {
            reason: format!(
                "run {} records a sent or accepted prompt but has no recorded session",
                record.id
            ),
        }
    } else if record.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
        RecoveryDecision::Interrupt {
            reason: attempt_limit_reason(),
        }
    } else if attempted_this_restart || record.recovery_attempts > 0 {
        RecoveryDecision::Interrupt {
            reason: "prompt was not accepted and the original prompt was already resubmitted"
                .into(),
        }
    } else {
        RecoveryDecision::ResubmitOriginal
    }
}
