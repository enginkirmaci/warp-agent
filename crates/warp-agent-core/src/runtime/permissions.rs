//! Pending permission/question asks and the headless auto-allow policy.
//!
//! The runtime holds asks independently of any subscriber: an adapter event
//! creates an [`AskRecord`], the runtime stream carries [`AskEvent`] facts, and
//! a manual reply or the due auto-allow tick removes it. Questions are never
//! auto-answered. Flow workflow gates/approval files are outside this harness
//! ask policy and are not handled here.
//!
//! Production hosts drive [`super::RuntimeService::tick_auto_allow`] once per
//! second (or an equivalent timer); tests inject [`AutoAllowClock`] so the
//! local hour and the countdown roll are deterministic.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::sessions::SessionIndex;
use crate::harness::{
    FormAnswer, FormRequest, HarnessId, PermissionDecision, PermissionRequest, SessionId,
};
use crate::settings::AppSettings;

/// The settings-backed auto-allow policy. This mirrors the legacy GUI fields:
/// `auto_allow_always` unset means enabled, instant arms a zero countdown, and
/// the hour ranges choose the quick working-hours or long away range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoAllowPolicy {
    pub enabled: bool,
    pub instant: bool,
    pub default_min_seconds: i64,
    pub default_max_seconds: i64,
    pub away_min_seconds: i64,
    pub away_max_seconds: i64,
    pub workday_start_hour: i64,
    pub lunch_start_hour: i64,
    pub lunch_end_hour: i64,
    pub off_hours_start_hour: i64,
}

impl Default for AutoAllowPolicy {
    fn default() -> Self {
        Self::from_settings(&AppSettings::default())
    }
}

impl AutoAllowPolicy {
    pub fn from_settings(settings: &AppSettings) -> Self {
        Self {
            enabled: settings.auto_allow_always.unwrap_or(true),
            instant: settings.auto_allow_instant,
            default_min_seconds: settings.auto_allow_default_min_seconds,
            default_max_seconds: settings.auto_allow_default_max_seconds,
            away_min_seconds: settings.auto_allow_away_min_seconds,
            away_max_seconds: settings.auto_allow_away_max_seconds,
            workday_start_hour: settings.workday_start_hour,
            lunch_start_hour: settings.lunch_start_hour,
            lunch_end_hour: settings.lunch_end_hour,
            off_hours_start_hour: settings.off_hours_start_hour,
        }
    }

    /// Whether an hour is lunch or off-hours (the away range).
    pub fn is_away_at(&self, hour: i64) -> bool {
        (hour >= self.lunch_start_hour && hour < self.lunch_end_hour)
            || hour >= self.off_hours_start_hour
            || hour < self.workday_start_hour
    }

    /// The inclusive `(min, max)` countdown seconds for an hour.
    pub fn range_at(&self, hour: i64) -> (i64, i64) {
        let (min, max) = if self.is_away_at(hour) {
            (self.away_min_seconds, self.away_max_seconds)
        } else {
            (self.default_min_seconds, self.default_max_seconds)
        };
        let min = min.max(0);
        (min, max.max(min))
    }

    /// Seconds until an enabled ask is due, or `None` while auto-allow is off.
    /// `roll` is the injectable random value in `0..=max-min`.
    pub fn countdown_seconds(&self, hour: i64, roll: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        if self.instant {
            return Some(0);
        }
        let (min, max) = self.range_at(hour);
        Some(min + roll.clamp(0, max - min))
    }
}

/// Injectable clock and random source for the auto-allow scheduler. Tests use a
/// fixed hour/roll; the production clock reads the local hour and wall-clock
/// nanos, matching the legacy GUI policy.
pub trait AutoAllowClock: Send + Sync {
    fn hour(&self) -> i64;
    /// A roll in `0..=max_inclusive` (already inclusive, like legacy
    /// `rand_0_to(n)`).
    fn roll(&self, max_inclusive: i64) -> i64;
}

/// The real clock/random source. T14 drives it by calling
/// `RuntimeService::tick_auto_allow` on its own 1 Hz task; no GUI tick is
/// involved.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemAutoAllowClock;

impl AutoAllowClock for SystemAutoAllowClock {
    fn hour(&self) -> i64 {
        local_hour()
    }

    fn roll(&self, max_inclusive: i64) -> i64 {
        let max = max_inclusive.max(0);
        if max == 0 {
            return 0;
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() ^ u64::from(elapsed.subsec_nanos()))
            .unwrap_or(0);
        (nanos % (max as u64 + 1)) as i64
    }
}

fn utc_hour() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| ((elapsed.as_secs() / 3600) % 24) as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn local_hour() -> i64 {
    // SAFETY: `time` and `localtime_r` are called with valid pointers; the
    // result of `localtime_r` is checked before reading the broken-down time.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        if now == -1 {
            return utc_hour();
        }
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            utc_hour()
        } else {
            i64::from(tm.tm_hour)
        }
    }
}

#[cfg(windows)]
fn local_hour() -> i64 {
    #[repr(C)]
    struct WinSystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(value: *mut WinSystemTime);
    }
    let mut value = WinSystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: `GetLocalTime` writes the valid `WinSystemTime` layout.
    unsafe {
        GetLocalTime(&mut value);
    }
    i64::from(value.hour)
}

#[cfg(not(any(unix, windows)))]
fn local_hour() -> i64 {
    utc_hour()
}

/// Permission or structured question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AskKind {
    Permission,
    Question,
}

impl AskKind {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

/// The adapter request carried by a pending ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskRequest {
    Permission(PermissionRequest),
    Question(FormRequest),
}

impl AskRequest {
    pub fn kind(&self) -> AskKind {
        match self {
            Self::Permission(_) => AskKind::Permission,
            Self::Question(_) => AskKind::Question,
        }
    }
}

/// One pending permission or question, with the facts a door/GUI needs to draw
/// it. `owner_session` is the root chat (subagent lineage) when the session is
/// hosted by this runtime; `auto_countdown` is `Some(seconds)` only while an
/// enabled permission countdown is armed (`Some(0)` is instant mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskRecord {
    pub id: String,
    pub kind: AskKind,
    pub harness: HarnessId,
    pub directory: Option<PathBuf>,
    pub session: SessionId,
    pub owner_session: Option<SessionId>,
    pub request: AskRequest,
    pub auto_countdown: Option<i64>,
    pub created_ms: i64,
}

/// Who resolved an ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskResolvedBy {
    /// A manual runtime reply API.
    Runtime,
    /// The due auto-allow tick.
    AutoAllow,
    /// A harness reply/resolution event (possibly from another client).
    Harness,
}

/// The resolved decision or answer.
#[derive(Clone, Debug, PartialEq)]
pub enum AskOutcome {
    Permission(PermissionDecision),
    Question {
        answer: Option<FormAnswer>,
        summary: Option<String>,
    },
    /// The runtime withdrew the ask because its harness stopped or died.
    Withdrawn,
}

/// Resolution fact; pending state/countdown are already gone when this lands.
#[derive(Clone, Debug, PartialEq)]
pub struct AskResolution {
    pub id: String,
    pub kind: AskKind,
    pub harness: HarnessId,
    pub directory: Option<PathBuf>,
    pub session: SessionId,
    pub owner_session: Option<SessionId>,
    pub outcome: AskOutcome,
    pub resolved_by: AskResolvedBy,
    pub auto_answered: bool,
}

/// A failed reply keeps the ask pending (parked, no countdown) and surfaces
/// the failure so a person can retry instead of a silent "sending" state.
#[derive(Clone, Debug, PartialEq)]
pub struct AskFailure {
    pub ask: AskRecord,
    pub auto_attempt: bool,
    pub error: String,
}

/// One ask fact on the runtime stream.
#[derive(Clone, Debug, PartialEq)]
pub enum AskEvent {
    /// A new pending ask, or a duplicate announcement of one still pending.
    Asked(AskRecord),
    /// A pending ask changed without resolving (countdown tick, park, ...).
    Updated(AskRecord),
    /// The ask was resolved and removed.
    Resolved(AskResolution),
    /// A reply failed; the ask remains pending with no countdown.
    ReplyFailed(AskFailure),
}

/// Result of one explicit headless tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoAllowTick {
    pub resolved: Vec<AskResolution>,
    pub failed: Vec<AskFailure>,
}

/// The root owner of a session through parent lineage. The second value is
/// whether that root is hosted by this runtime's session index (the runtime
/// equivalent of the legacy app-session check used before arming auto-allow).
pub(super) fn owner_session_id(
    sessions: &SessionIndex,
    harness: &HarnessId,
    session: &SessionId,
) -> (SessionId, bool) {
    let mut current = session.clone();
    for _ in 0..64 {
        let Some(record) = sessions.get(harness, &current) else {
            break;
        };
        let Some(parent) = record.parent.clone() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent;
    }
    let hosted = sessions.get(harness, &current).is_some();
    (current, hosted)
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// A compact human summary for a manual form answer, ordered by field id.
pub(super) fn form_answer_summary(answer: &FormAnswer) -> String {
    answer
        .values
        .iter()
        .map(|(id, value)| format!("{id}: {}", value_text(value)))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_from_settings_matches_legacy_defaults_and_hours() {
        let mut settings = AppSettings::default();
        let policy = AutoAllowPolicy::from_settings(&settings);
        assert!(policy.enabled);
        assert_eq!(policy.range_at(9), (1, 15));
        assert_eq!(policy.range_at(12), (60, 600));
        assert_eq!(policy.range_at(13), (60, 600));
        assert_eq!(policy.range_at(14), (1, 15));
        assert_eq!(policy.range_at(18), (60, 600));
        assert_eq!(policy.range_at(7), (60, 600));
        assert_eq!(policy.countdown_seconds(9, 3), Some(4));

        settings.auto_allow_always = Some(false);
        assert_eq!(
            AutoAllowPolicy::from_settings(&settings).countdown_seconds(9, 0),
            None
        );
        settings.auto_allow_always = Some(true);
        settings.auto_allow_instant = true;
        assert_eq!(
            AutoAllowPolicy::from_settings(&settings).countdown_seconds(12, 999),
            Some(0)
        );
    }

    #[test]
    fn countdown_clamps_to_the_hour_range() {
        let policy = AutoAllowPolicy {
            enabled: true,
            instant: false,
            default_min_seconds: 4,
            default_max_seconds: 9,
            away_min_seconds: 60,
            away_max_seconds: 600,
            workday_start_hour: 8,
            lunch_start_hour: 12,
            lunch_end_hour: 14,
            off_hours_start_hour: 18,
        };
        assert_eq!(policy.countdown_seconds(9, -3), Some(4));
        assert_eq!(policy.countdown_seconds(9, 99), Some(9));
        assert_eq!(policy.countdown_seconds(12, 3), Some(63));
    }

    #[test]
    fn form_answer_summary_joins_fields_by_id() {
        let answer = FormAnswer {
            values: std::collections::BTreeMap::from([
                ("choice".to_string(), serde_json::json!("a")),
                ("multi".to_string(), serde_json::json!(["x", "y"])),
            ]),
        };
        assert_eq!(form_answer_summary(&answer), "choice: a · multi: x, y");
    }
}
