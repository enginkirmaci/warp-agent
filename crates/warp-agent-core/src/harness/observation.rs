//! Adapter-neutral transcript evidence shared by the harness adapters.
//!
//! Adapters supply what their backend knows (session activity, pending asks and
//! stored transcript); this classifier turns that evidence into the typed
//! [`TurnObservation`] the runtime recovery state machine consumes. No adapter
//! name or protocol branch belongs here or in recovery.

use super::types::{
    FormRequest, HistoryMessage, MessageRole, PartPayload, PermissionRequest, ToolState,
    TurnObservation, TurnObservationRequest,
};

fn history_text(message: &HistoryMessage) -> String {
    let mut text = String::new();
    for part in &message.parts {
        if let PartPayload::Text(value) = &part.payload {
            text.push_str(value);
        }
    }
    text
}

pub(super) fn matching_prompt_index(
    history: &[HistoryMessage],
    request: &TurnObservationRequest,
) -> Option<usize> {
    let candidates: Vec<&str> = request
        .prompt_texts
        .iter()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    for (index, message) in history.iter().enumerate().rev() {
        if message.message.role != MessageRole::User {
            continue;
        }
        let text = history_text(message);
        let text = text.trim();
        // The same words sent in an earlier turn are that turn's prompt, and
        // its answer is not this run's. A message without a time can only be
        // judged by its text.
        let earlier = request.since_ms.is_some_and(|since| {
            message.message.created_ms > 0 && message.message.created_ms < since
        });
        if !earlier && !text.is_empty() && candidates.contains(&text) {
            return Some(index);
        }
    }
    // Slash commands and template prompts are stored on the server with their
    // expanded text, which the client never sent verbatim. Fall back to the
    // newest user message created at or after this run's submission time so
    // an earlier turn's user prompt can never stand in for this run.
    if let Some(since_ms) = request.since_ms.filter(|since| *since > 0) {
        for (index, message) in history.iter().enumerate().rev() {
            if message.message.role != MessageRole::User {
                continue;
            }
            if message.message.created_ms >= since_ms && message.message.created_ms > 0 {
                return Some(index);
            }
        }
    }
    None
}

/// Adapter evidence supplied to the pure turn classifier.
///
/// `active` is `Some(true)` while the backend reports the session running,
/// `Some(false)` when it reports idle, and `None` when status is not established.
/// `turn_completed` is a backend turn-completion marker, not mere transcript
/// narration. `ask_state_known` is true only
/// when the adapter can prove there is no pending ask when its ask lists are
/// empty; otherwise empty lists are unknown, never "no ask".
pub(super) struct TurnEvidence<'a> {
    pub history: &'a [HistoryMessage],
    pub request: &'a TurnObservationRequest,
    pub active: Option<bool>,
    pub turn_completed: bool,
    /// Whether an assistant message's own `completed_ms` proves the whole turn
    /// ended. Some multi-step adapters finish an intermediate tool-step
    /// message while the turn continues, so they supply their own strict
    /// terminal proof instead.
    pub message_completion_is_terminal: bool,
    pub permissions: Vec<PermissionRequest>,
    pub questions: Vec<FormRequest>,
    pub allow_never_accepted: bool,
    pub ask_state_known: bool,
}

/// Classify a session's stored transcript plus the adapter's activity/ask
/// evidence into a typed turn observation.
///
/// Pending asks and an active backend turn beat terminal narration. Completion
/// requires terminal evidence: assistant text (or a completed assistant
/// message), a backend turn-completion marker or completed timestamp, no
/// active turn, no pending asks, no unfinished/running tool calls and no
/// assistant error. An idle state with unknown ask evidence is Indeterminate,
/// never a continuation.
pub(super) fn classify_turn_observation(evidence: TurnEvidence<'_>) -> TurnObservation {
    let TurnEvidence {
        history,
        request,
        active,
        turn_completed,
        message_completion_is_terminal,
        permissions,
        questions,
        allow_never_accepted,
        ask_state_known,
    } = evidence;
    let cursor = history.last().map(|message| message.message.id.clone());
    if !permissions.is_empty() || !questions.is_empty() {
        return TurnObservation::Waiting {
            permissions,
            questions,
            cursor,
        };
    }
    if active == Some(true) {
        return TurnObservation::Active { cursor };
    }
    let prompt_index = matching_prompt_index(history, request);
    let after_prompt: &[HistoryMessage] = match prompt_index {
        Some(index) => &history[index + 1..],
        None => &[],
    };
    let mut last_text: Option<&HistoryMessage> = None;
    let mut last_text_body = String::new();
    let mut last_assistant: Option<&HistoryMessage> = None;
    let mut unfinished_tool = false;
    for message in after_prompt {
        for part in &message.parts {
            if let PartPayload::Tool(tool) = &part.payload
                && matches!(tool.state, ToolState::Pending | ToolState::Running)
            {
                unfinished_tool = true;
            }
        }
        if message.message.role != MessageRole::Assistant {
            continue;
        }
        last_assistant = Some(message);
        let text = history_text(message);
        if !text.trim().is_empty() {
            last_text = Some(message);
            last_text_body = text;
        }
    }
    let assistant_error = last_assistant.and_then(|message| message.message.error.clone());
    if prompt_index.is_some() {
        if unfinished_tool {
            return TurnObservation::Indeterminate {
                reason: "unfinished tool calls after the recorded prompt".into(),
            };
        }
        if let Some(error) = assistant_error {
            return TurnObservation::Indeterminate {
                reason: format!("assistant error after the recorded prompt: {error}"),
            };
        }
        let message_complete =
            last_text.is_some_and(|message| message.message.completed_ms.is_some());
        let terminal_evidence = last_text.is_some()
            && ((message_complete && message_completion_is_terminal) || turn_completed)
            && ask_state_known;
        if terminal_evidence {
            return TurnObservation::Completed {
                result: last_text_body,
                cursor,
            };
        }
        if !ask_state_known {
            return TurnObservation::Indeterminate {
                reason: "pending ask state cannot be established".into(),
            };
        }
        return match active {
            Some(false) => TurnObservation::IdleWithPrompt { cursor },
            Some(true) => unreachable!("active turns returned above"),
            None => TurnObservation::Indeterminate {
                reason: "recorded prompt exists but turn activity is unknown".into(),
            },
        };
    }
    if unfinished_tool {
        return TurnObservation::Indeterminate {
            reason: "unfinished tool calls without a recorded prompt".into(),
        };
    }
    if !ask_state_known {
        return TurnObservation::Indeterminate {
            reason: "no recorded prompt and pending ask state cannot be established".into(),
        };
    }
    match active {
        Some(false) if allow_never_accepted => TurnObservation::NeverAccepted,
        Some(false) => TurnObservation::Indeterminate {
            reason: "no recorded prompt and the adapter cannot prove it never reached the session"
                .into(),
        },
        Some(true) => unreachable!("active turns returned above"),
        None => TurnObservation::Indeterminate {
            reason: "no recorded prompt and turn activity is unknown".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::types::{
        FormField, FormFieldKind, HistoryPart, MessageSnapshot, SessionId, ToolSnapshot,
    };

    fn history_message_with_parts(
        id: &str,
        role: MessageRole,
        parts: Vec<HistoryPart>,
        completed_ms: Option<i64>,
        error: Option<&str>,
    ) -> HistoryMessage {
        HistoryMessage {
            message: MessageSnapshot {
                id: id.into(),
                session: SessionId::new("s1"),
                role,
                created_ms: 1,
                completed_ms,
                provider: None,
                model: None,
                variant: None,
                error: error.map(String::from),
                tokens: None,
                cost_micros: None,
            },
            parts,
        }
    }

    fn history_message(
        id: &str,
        role: MessageRole,
        text: &str,
        completed_ms: Option<i64>,
    ) -> HistoryMessage {
        history_message_with_parts(
            id,
            role,
            vec![HistoryPart {
                id: format!("{id}:part"),
                payload: PartPayload::Text(text.into()),
            }],
            completed_ms,
            None,
        )
    }

    fn tool_part(id: &str, state: ToolState) -> HistoryPart {
        HistoryPart {
            id: id.into(),
            payload: PartPayload::Tool(ToolSnapshot {
                name: "bash".into(),
                state,
                input: None,
                title: None,
                metadata: None,
            }),
        }
    }

    fn request() -> TurnObservationRequest {
        TurnObservationRequest::new(vec![
            "original prompt".into(),
            "continue after restart".into(),
        ])
    }

    /// The same words sent twice are two turns: the earlier one's answer is
    /// not the later run's. A message that carries no time is matched by text.
    #[test]
    fn an_identical_earlier_prompt_does_not_prove_this_run() {
        let history = |created_ms| {
            let mut prompt = history_message("u1", MessageRole::User, "original prompt", None);
            prompt.message.created_ms = created_ms;
            vec![
                prompt,
                history_message("a1", MessageRole::Assistant, "old answer", Some(20)),
            ]
        };
        let request = request().with_since_ms(100);
        assert_eq!(matching_prompt_index(&history(10), &request), None);
        assert_eq!(matching_prompt_index(&history(100), &request), Some(0));
        assert_eq!(matching_prompt_index(&history(0), &request), Some(0));
    }

    fn permission() -> PermissionRequest {
        PermissionRequest {
            id: "p1".into(),
            session: SessionId::new("s1"),
            action: "bash".into(),
            resources: vec!["ls".into()],
            message: None,
            diff: None,
        }
    }

    fn question() -> FormRequest {
        FormRequest {
            id: "f1".into(),
            session: SessionId::new("s1"),
            title: "Proceed?".into(),
            fields: vec![FormField {
                id: "choice".into(),
                title: "Pick".into(),
                kind: FormFieldKind::Text,
                required: true,
                options: Vec::new(),
            }],
        }
    }

    fn classify(
        history: &[HistoryMessage],
        active: Option<bool>,
        turn_completed: bool,
        ask_state_known: bool,
        permissions: Vec<PermissionRequest>,
        questions: Vec<FormRequest>,
        allow_never_accepted: bool,
    ) -> TurnObservation {
        let request = request();
        classify_turn_observation(TurnEvidence {
            history,
            request: &request,
            active,
            turn_completed,
            message_completion_is_terminal: true,
            permissions,
            questions,
            allow_never_accepted,
            ask_state_known,
        })
    }

    #[test]
    fn terminal_assistant_text_after_the_prompt_is_completed_only_with_evidence() {
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message("a1", MessageRole::Assistant, "the answer", Some(9)),
        ];
        assert_eq!(
            classify(&history, None, false, true, vec![], vec![], true),
            TurnObservation::Completed {
                result: "the answer".into(),
                cursor: Some("a1".into())
            },
            "a completed message is terminal evidence even when live status is unknown"
        );
        // Stored assistant messages may omit completed_ms; the backend
        // completion marker is then the terminal evidence.
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message("a1", MessageRole::Assistant, "the answer", None),
        ];
        assert_eq!(
            classify(&history, Some(false), true, true, vec![], vec![], true),
            TurnObservation::Completed {
                result: "the answer".into(),
                cursor: Some("a1".into())
            }
        );
        assert!(
            matches!(
                classify(&history, Some(false), false, true, vec![], vec![], true),
                TurnObservation::Indeterminate { .. } | TurnObservation::IdleWithPrompt { .. }
            ),
            "idle with narration but no completion marker is not Completed"
        );
        assert_eq!(
            classify(&history, Some(false), false, true, vec![], vec![], true),
            TurnObservation::IdleWithPrompt {
                cursor: Some("a1".into())
            }
        );
    }

    #[test]
    fn active_and_pending_asks_win_over_terminal_text() {
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message("a1", MessageRole::Assistant, "intermediate answer", Some(9)),
        ];
        assert_eq!(
            classify(&history, Some(true), true, true, vec![], vec![], true),
            TurnObservation::Active {
                cursor: Some("a1".into())
            },
            "streaming/active narration must never be treated as Completed"
        );
        assert_eq!(
            classify(
                &history,
                Some(true),
                true,
                true,
                vec![permission()],
                vec![question()],
                true
            ),
            TurnObservation::Waiting {
                permissions: vec![permission()],
                questions: vec![question()],
                cursor: Some("a1".into())
            },
            "pending asks beat both active and terminal narration"
        );
        assert_eq!(
            classify(
                &history,
                Some(false),
                true,
                true,
                vec![permission()],
                vec![],
                true
            ),
            TurnObservation::Waiting {
                permissions: vec![permission()],
                questions: vec![],
                cursor: Some("a1".into())
            },
            "pending asks beat a completed transcript response"
        );
    }

    #[test]
    fn unfinished_tools_or_assistant_errors_are_not_completed() {
        for state in [ToolState::Pending, ToolState::Running] {
            let history = vec![
                history_message("u1", MessageRole::User, "original prompt", None),
                history_message_with_parts(
                    "a1",
                    MessageRole::Assistant,
                    vec![
                        HistoryPart {
                            id: "a1:text".into(),
                            payload: PartPayload::Text("working on it".into()),
                        },
                        tool_part("a1:tool", state),
                    ],
                    Some(9),
                    None,
                ),
            ];
            let observation = classify(&history, Some(false), true, true, vec![], vec![], true);
            assert!(
                matches!(observation, TurnObservation::Indeterminate { ref reason } if reason.contains("tool")),
                "an unfinished tool must block Completed, got {observation:?}"
            );
        }
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message_with_parts(
                "a1",
                MessageRole::Assistant,
                vec![HistoryPart {
                    id: "a1:text".into(),
                    payload: PartPayload::Text("partial".into()),
                }],
                Some(9),
                Some("provider failed"),
            ),
        ];
        let observation = classify(&history, Some(false), true, true, vec![], vec![], true);
        assert!(
            matches!(observation, TurnObservation::Indeterminate { ref reason } if reason.contains("assistant error")),
            "an assistant error must block Completed, got {observation:?}"
        );
    }

    #[test]
    fn idle_recorded_prompt_and_never_accepted_need_known_ask_state() {
        let history = vec![history_message(
            "u1",
            MessageRole::User,
            "original prompt",
            None,
        )];
        assert_eq!(
            classify(&history, Some(false), false, true, vec![], vec![], true),
            TurnObservation::IdleWithPrompt {
                cursor: Some("u1".into())
            }
        );
        assert!(
            matches!(
                classify(&history, Some(false), false, false, vec![], vec![], true),
                TurnObservation::Indeterminate { ref reason } if reason.contains("ask")
            ),
            "unknown ask state must not become IdleWithPrompt"
        );
        let empty = Vec::new();
        assert_eq!(
            classify(&empty, Some(false), true, true, vec![], vec![], true),
            TurnObservation::NeverAccepted
        );
        assert!(matches!(
            classify(&empty, Some(false), true, true, vec![], vec![], false),
            TurnObservation::Indeterminate { .. }
        ));
    }

    #[test]
    fn unknown_activity_is_indeterminate_not_a_continuation() {
        let history = vec![history_message(
            "u1",
            MessageRole::User,
            "original prompt",
            None,
        )];
        assert!(matches!(
            classify(&history, None, true, true, vec![], vec![], true),
            TurnObservation::Indeterminate { .. }
        ));
    }

    #[test]
    fn the_last_recorded_prompt_wins_over_the_original() {
        let history = vec![
            history_message("u1", MessageRole::User, "original prompt", None),
            history_message("a1", MessageRole::Assistant, "first answer", Some(2)),
            history_message("u2", MessageRole::User, "continue after restart", None),
        ];
        assert_eq!(
            classify(&history, Some(false), false, true, vec![], vec![], true),
            TurnObservation::IdleWithPrompt {
                cursor: Some("u2".into())
            }
        );
    }
}
