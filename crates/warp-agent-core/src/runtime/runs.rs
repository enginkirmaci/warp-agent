//! Runtime-owned prompt runs: stable opaque ids, explicit states and the
//! record/event shapes the door and recovery layers consume.
//!
//! T06 keeps these records in memory. The journal seam for T09 is deliberately
//! absent here: a `RunRecord` carries the fields a durable record will need
//! (id, ownership, workspace, session, prompt, result/error, background and
//! timestamps) without depending on persistence or idempotency yet.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::sessions::SessionOwnership;
use crate::harness::{HarnessId, Prompt, SessionId};

/// Stable opaque id of one runtime-owned prompt run.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The lifecycle of one prompt run. Only the terminal states end a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunState {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

impl fmt::Display for RunState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_wire())
    }
}

/// Who owns the turn. Runtime-owned runs are the only ones recovery may
/// continue; harness `send_prompt` turns remain client-owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOwnership {
    Runtime,
    Client,
}

/// One runtime-owned prompt run. The stored prompt is private runtime data;
/// a door projection should expose only the identifiers, state and result.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub id: RunId,
    pub state: RunState,
    pub owner: RunOwnership,
    pub harness: HarnessId,
    /// The workspace folder the run targets, when it has one.
    pub directory: Option<PathBuf>,
    /// The session created for the run or targeted by it.
    pub session: Option<SessionId>,
    /// The session's `created_by` ownership recorded for this run.
    pub session_ownership: Option<SessionOwnership>,
    pub prompt: Prompt,
    pub result: Option<String>,
    pub error: Option<String>,
    pub background: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl RunRecord {
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    /// The final assistant text, only for a completed run.
    pub fn final_text(&self) -> Option<&str> {
        if self.state == RunState::Completed {
            self.result.as_deref()
        } else {
            None
        }
    }
}

/// One run fact on the runtime event stream.
#[derive(Clone, Debug, PartialEq)]
pub enum RunEvent {
    /// The run was accepted (immediately `queued`).
    Submitted(RunRecord),
    /// A subsequent state/record change, including terminal settlement.
    Updated(RunRecord),
}

/// Internal settlement outcome; maps onto `RunState` and result/error fields.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum RunOutcome {
    Completed(String),
    Failed(String),
    Cancelled { error: Option<String> },
    Interrupted { error: Option<String> },
}

impl RunOutcome {
    pub(super) fn state(&self) -> RunState {
        match self {
            Self::Completed(_) => RunState::Completed,
            Self::Failed(_) => RunState::Failed,
            Self::Cancelled { .. } => RunState::Cancelled,
            Self::Interrupted { .. } => RunState::Interrupted,
        }
    }

    pub(super) fn result(&self) -> Option<String> {
        match self {
            Self::Completed(text) => Some(text.clone()),
            Self::Failed(_) | Self::Cancelled { .. } | Self::Interrupted { .. } => None,
        }
    }

    pub(super) fn error(&self) -> Option<String> {
        match self {
            Self::Failed(message) => Some(message.clone()),
            Self::Cancelled { error } | Self::Interrupted { error } => error.clone(),
            Self::Completed(_) => None,
        }
    }
}

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// Mint an in-memory opaque run id. T09 replaces this with the durable
/// journal's id allocation; nothing else depends on its shape.
pub(super) fn next_run_id() -> RunId {
    let counter = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    RunId::new(format!("run_{:016x}_{counter:016x}", now_ms()))
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
