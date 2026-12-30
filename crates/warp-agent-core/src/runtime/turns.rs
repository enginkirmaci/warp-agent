//! Prompt-turn inputs and the pure turn tracker.
//!
//! The tracker folds the harness's message/part/status stream into the final
//! assistant text and the busy/activity facts a run needs to settle. It is
//! pure state: the runtime service feeds it events, and a unit test drives the
//! same fold without a process or a network.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::harness::{
    HarnessId, MessageRole, MessageSnapshot, NewSession, PartPayload, PartSnapshot, Prompt,
    SessionId, SessionState,
};

/// One runtime-owned prompt submission.
#[derive(Clone, Debug)]
pub struct RunPromptRequest {
    pub harness: HarnessId,
    /// The workspace folder / per-workspace instance scope.
    pub directory: Option<PathBuf>,
    /// Target an existing runtime-owned or unmanaged session. `None` creates a
    /// runtime-owned session for the run.
    pub session: Option<SessionId>,
    /// New-session fields used when `session` is `None`.
    pub new_session: NewSession,
    /// Prompt text, choice, attachments and command. `background` is kept in
    /// step with the request's runtime background flag at submission.
    pub prompt: Prompt,
    /// Runtime-level background semantics: retire the runtime-created session
    /// after the turn settles while keeping the run record and result.
    pub background: bool,
    /// Optional client idempotency key, validated and persisted before the
    /// run is acknowledged; a duplicate key returns the existing run.
    pub idempotency_key: Option<String>,
}

impl RunPromptRequest {
    /// A new-session run on `harness` in `directory`.
    pub fn new(harness: impl Into<HarnessId>, directory: Option<PathBuf>, prompt: Prompt) -> Self {
        let background = prompt.background;
        let new_session = NewSession {
            title: None,
            parent: None,
            directory: directory.clone(),
            choice: prompt.choice.clone(),
        };
        Self {
            harness: harness.into(),
            directory,
            session: None,
            new_session,
            prompt,
            background,
            idempotency_key: None,
        }
    }

    /// A follow-up run targeting an existing session.
    pub fn follow_up(
        harness: impl Into<HarnessId>,
        directory: Option<PathBuf>,
        session: SessionId,
        prompt: Prompt,
    ) -> Self {
        Self {
            session: Some(session),
            ..Self::new(harness, directory, prompt)
        }
    }

    pub fn with_new_session(mut self, new_session: NewSession) -> Self {
        self.new_session = new_session;
        self
    }

    pub fn with_background(mut self, background: bool) -> Self {
        self.background = background;
        self.prompt.background = background;
        self
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }
}

#[derive(Clone, Debug)]
struct TrackedTextPart {
    message_id: String,
    part_id: String,
    text: String,
}

/// Folds one turn's harness events into busy/activity facts and final text.
#[derive(Clone, Debug, Default)]
pub(super) struct TurnTracker {
    user_messages: BTreeSet<String>,
    seen_messages: BTreeSet<String>,
    message_order: Vec<String>,
    parts: Vec<TrackedTextPart>,
    activity: bool,
}

impl TurnTracker {
    pub(super) fn observe_message(&mut self, message: &MessageSnapshot) {
        if self.seen_messages.insert(message.id.clone()) {
            self.message_order.push(message.id.clone());
        }
        match message.role {
            MessageRole::User => {
                self.user_messages.insert(message.id.clone());
            }
            MessageRole::Assistant => {
                self.activity = true;
            }
        }
    }

    pub(super) fn observe_part(&mut self, part: &PartSnapshot) {
        if self.user_messages.contains(&part.message_id) {
            return;
        }
        if self.seen_messages.insert(part.message_id.clone()) {
            self.message_order.push(part.message_id.clone());
        }
        self.activity = true;
        let PartPayload::Text(text) = &part.payload else {
            return;
        };
        if let Some(existing) = self
            .parts
            .iter_mut()
            .find(|tracked| tracked.part_id == part.id && tracked.message_id == part.message_id)
        {
            existing.text = text.clone();
        } else {
            self.parts.push(TrackedTextPart {
                message_id: part.message_id.clone(),
                part_id: part.id.clone(),
                text: text.clone(),
            });
        }
    }

    /// Whether a part snapshot is new assistant/tool work for recovery-budget
    /// purposes: user prompt echoes and step markers are not progress.
    pub(super) fn part_counts_as_recovery_progress(&self, part: &PartSnapshot) -> bool {
        !self.user_messages.contains(&part.message_id)
            && !matches!(
                part.payload,
                PartPayload::StepStart | PartPayload::StepFinish
            )
    }

    pub(super) fn observe_part_removed(&mut self, part_id: &str) {
        self.parts.retain(|tracked| tracked.part_id != part_id);
    }

    pub(super) fn observe_status(&mut self, state: SessionState) {
        match state {
            SessionState::Busy | SessionState::Retry => {
                self.activity = true;
            }
            SessionState::Idle => {}
        }
    }

    /// Whether an idle status can end the turn. A new session can announce an
    /// idle before its first turn starts; that status is not a turn end.
    pub(super) fn can_settle_on_idle(&self) -> bool {
        self.activity
    }

    /// The final assistant text: the last assistant message that has text,
    /// concatenating that message's latest part snapshots in first-seen order.
    /// Parts of user messages are ignored. An adapter that sends no
    /// message-role snapshot (only part snapshots) still contributes its last
    /// text message; a known user message never does.
    pub(super) fn final_text(&self) -> String {
        let mut final_text = String::new();
        for message_id in &self.message_order {
            if self.user_messages.contains(message_id) {
                continue;
            }
            let message_text: String = self
                .parts
                .iter()
                .filter(|tracked| &tracked.message_id == message_id)
                .map(|tracked| tracked.text.as_str())
                .collect();
            if !message_text.is_empty() {
                final_text = message_text;
            }
        }
        final_text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{PartSnapshot, SessionId};

    fn message(id: &str, role: MessageRole) -> MessageSnapshot {
        MessageSnapshot {
            id: id.into(),
            session: SessionId::new("s-1"),
            role,
            created_ms: 1,
            completed_ms: None,
            provider: None,
            model: None,
            variant: None,
            error: None,
            tokens: None,
            cost_micros: None,
        }
    }

    fn part(part_id: &str, message_id: &str, text: &str) -> PartSnapshot {
        PartSnapshot {
            id: part_id.into(),
            session: SessionId::new("s-1"),
            message_id: message_id.into(),
            payload: PartPayload::Text(text.into()),
        }
    }

    #[test]
    fn final_text_ignores_user_parts_updates_parts_in_place_and_keeps_order() {
        let mut tracker = TurnTracker::default();
        tracker.observe_message(&message("user-1", MessageRole::User));
        tracker.observe_part(&part("user-part", "user-1", "the prompt"));
        tracker.observe_message(&message("assistant-1", MessageRole::Assistant));
        tracker.observe_part(&part("p-1", "assistant-1", "Hello"));
        tracker.observe_part(&part("p-1", "assistant-1", "Hello world"));
        tracker.observe_part(&part("p-2", "assistant-1", "!"));
        assert_eq!(tracker.final_text(), "Hello world!");
    }

    #[test]
    fn unknown_role_parts_count_as_assistant_text_but_user_parts_never_do() {
        let mut tracker = TurnTracker::default();
        tracker.observe_part(&part("p-1", "v2-assistant", "from v2"));
        assert_eq!(tracker.final_text(), "from v2");

        tracker.observe_message(&message("late-user", MessageRole::User));
        tracker.observe_part(&part("p-2", "late-user", "not the answer"));
        assert_eq!(tracker.final_text(), "from v2");
    }

    #[test]
    fn final_text_is_the_last_assistant_message_with_text() {
        let mut tracker = TurnTracker::default();
        tracker.observe_message(&message("user-1", MessageRole::User));
        tracker.observe_part(&part("user-part", "user-1", "ignored"));
        tracker.observe_message(&message("assistant-1", MessageRole::Assistant));
        tracker.observe_part(&part("p-1", "assistant-1", "narration"));
        tracker.observe_message(&message("assistant-2", MessageRole::Assistant));
        tracker.observe_part(&part("p-2", "assistant-2", "final "));
        tracker.observe_part(&part("p-3", "assistant-2", "answer"));
        tracker.observe_message(&message("assistant-3", MessageRole::Assistant));
        assert_eq!(
            tracker.final_text(),
            "final answer",
            "only the last assistant message with text is the final answer"
        );
    }

    #[test]
    fn an_early_idle_without_turn_activity_is_not_a_settle_point() {
        let mut tracker = TurnTracker::default();
        tracker.observe_status(SessionState::Idle);
        assert!(!tracker.can_settle_on_idle());

        tracker.observe_status(SessionState::Busy);
        assert!(tracker.can_settle_on_idle());
        tracker.observe_part_removed("missing");
        assert!(tracker.can_settle_on_idle());
    }
}
