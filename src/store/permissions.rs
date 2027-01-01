use super::*;
impl Store {
    pub(super) fn on_permission_asked(
        &mut self,
        data: &serde_json::Value,
        v2: bool,
        auto_answered: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(id), Some(session_id)) = (
            data.get("id").and_then(serde_json::Value::as_str),
            data.get("sessionID").and_then(serde_json::Value::as_str),
        ) else {
            return;
        };
        let id = id.to_string();
        let session_id = session_id.to_string();
        // One card per ask id: the harness-event and runtime ask sources both
        // announce the same pending ask; a duplicate must not stack a second card.
        if self.find_permission(&id).is_some() {
            return;
        }

        let kind;
        let mut detail;
        let mut diff = None;
        if v2 {
            kind = data
                .get("action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("permission")
                .to_string();
            detail = data
                .get("resources")
                .and_then(serde_json::Value::as_array)
                .map(|r| {
                    r.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|x| !x.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            // the exact command (or the harness's own sentence) under the
            // resources, unless they already say it
            if let Some(message) = data.get("message").and_then(serde_json::Value::as_str)
                && !message.trim().is_empty()
                && !detail.lines().any(|line| line == message)
            {
                if !detail.is_empty() {
                    detail.push('\n');
                }
                detail.push_str(message);
            }
            diff = data
                .get("diff")
                .and_then(serde_json::Value::as_str)
                .filter(|diff| !diff.is_empty())
                .map(str::to_string);
        } else {
            kind = data
                .get("permission")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("permission")
                .to_string();
            detail = String::new();
            if let Some(md) = data.get("metadata").and_then(serde_json::Value::as_object) {
                if let Some(command) = md.get("command").and_then(serde_json::Value::as_str)
                    && !command.is_empty()
                {
                    detail = command.to_string();
                }
                if let Some(d) = md.get("diff").and_then(serde_json::Value::as_str)
                    && !d.is_empty()
                {
                    diff = Some(d.to_string());
                }
            }
            if detail.is_empty() {
                detail = data
                    .get("patterns")
                    .and_then(serde_json::Value::as_array)
                    .map(|p| {
                        p.iter()
                            .filter_map(|x| x.as_str())
                            .filter(|x| !x.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
            }
        }
        if detail.is_empty() {
            detail = "(no detail provided)".into();
        }

        let item = PermissionItem {
            id: id.clone(),
            session_id: session_id.clone(),
            kind,
            detail,
            is_v2: v2,
            diff,
            answer: None,
            was_auto_answered: false,
            auto_countdown: None,
        };
        // a subagent's ask belongs to the chat that spawned it; an open tile takes the
        // card now, otherwise it parks until that chat's tile opens
        let owner = self.owner_session_id(&session_id);
        if !self.is_app_session(&owner) {
            return;
        }
        // the toast names what is being asked, in one line: a v2 ask's
        // resources arrive newline-joined and a fold would make a card nobody
        // can read at a glance
        let alert_detail = item.detail.lines().next().unwrap_or("").to_string();
        if let Some(tile_key) = self.tile_by_session.get(&owner).cloned() {
            let tile = self.tile_by_key_mut(&tile_key).unwrap();
            tile.items.push(Arc::new(ChatItem::Permission(item)));
        } else {
            self.pending_by_session.entry(owner).or_default().push(item);
        }
        // wherever the card is drawn, `Needs you` is derived from it: the run
        // that asked is blocked, and the row says so at any depth
        self.mark_attention(&session_id, true);
        self.alert_needs_you(&session_id, &alert_detail, auto_answered, cx);
        self.repaint(cx);
    }

    /// Called once per second: the notices' focus poll/toast TTL and the
    /// runtime outcome drain. Auto-allow countdowns are runtime-owned and
    /// arrive as ask updates; the GUI never counts them down or answers.
    pub fn tick(&mut self, cx: &mut Context<Self>) {
        self.tick_notices(cx);
        self.drain_runtime(cx);
    }

    pub(super) fn find_permission(&self, permission_id: &str) -> Option<&PermissionItem> {
        for tile in &self.open_tiles {
            for item in &tile.items {
                if let ChatItem::Permission(p) = item.as_ref()
                    && p.id == permission_id
                {
                    return Some(p);
                }
            }
        }
        for pending in self.pending_by_session.values() {
            for p in pending {
                if p.id == permission_id {
                    return Some(p);
                }
            }
        }
        None
    }

    pub fn respond_permission(
        &mut self,
        permission_id: &str,
        response: &str,
        is_auto: bool,
        cx: &mut Context<Self>,
    ) {
        // Runtime owns auto-allow: the GUI never auto-answers.
        if is_auto {
            return;
        }
        // close the buttons immediately so a slow reply cannot be clicked twice
        let sending = PermissionItem::sending_label(response);
        let mut session_id = None;
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Permission(p) = Arc::make_mut(item)
                    && p.id == permission_id
                    && p.is_pending()
                {
                    p.answer = Some(sending.into());
                    p.was_auto_answered = is_auto;
                    p.auto_countdown = None;
                    session_id = Some(p.session_id.clone());
                }
            }
        }
        for pending in self.pending_by_session.values_mut() {
            for item in pending {
                if item.id == permission_id && item.is_pending() {
                    item.answer = Some(sending.into());
                    item.was_auto_answered = is_auto;
                    item.auto_countdown = None;
                    session_id = Some(item.session_id.clone());
                }
            }
        }
        let Some(session_id) = session_id else { return };
        // A manual click is forwarded through the harness namespace.
        let harness = self.session_harness(&session_id);
        let decision = match response {
            "always" => "always",
            "reject" => "reject",
            _ => "once",
        };
        let params = serde_json::json!({
            "harness": harness.as_str(),
            "session": session_id,
            "request": permission_id,
            "decision": decision,
        });
        self.runtime_reply_ask(
            "permission",
            permission_id,
            harness.as_str(),
            &session_id,
            "reply_permission",
            params,
            false,
            cx,
        );
    }

    pub(super) fn resolve_permission(&mut self, permission_id: &str, label: String, is_auto: bool) {
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Permission(p) = Arc::make_mut(item)
                    && p.id == permission_id
                    && p.awaits_resolution()
                {
                    p.answer = Some(label.clone());
                    p.was_auto_answered = is_auto;
                    p.auto_countdown = None;
                }
            }
        }
        for pending in self.pending_by_session.values_mut() {
            for item in pending {
                if item.id == permission_id && item.awaits_resolution() {
                    item.answer = Some(label.clone());
                    item.was_auto_answered = is_auto;
                    item.auto_countdown = None;
                }
            }
        }
    }

    // ---- question tool asks ----
    // The agent's `question` tool parks the turn until the user answers; never auto-answered.

    pub(super) fn on_question_asked(&mut self, data: &serde_json::Value, cx: &mut Context<Self>) {
        let Some(request) = oc::read_question_request(data) else {
            return;
        };
        if request.questions.is_empty() {
            return;
        }
        // a subagent's ask belongs to the chat that spawned it; when that chat's tile is
        // open the card must land now — the parked list only drains when a tile opens
        let owner = self.owner_session_id(&request.session_id);
        if !self.is_app_session(&owner) {
            return;
        }
        let mut next_key = self.next_key;
        let built = build_question_item(&request, &mut next_key);
        self.next_key = next_key;
        // a question is never auto-answered (the countdown path only ever
        // answers permissions), so it always waits on the person; the toast
        // names the first field's title, which is the question's own gist
        let alert_detail = request
            .questions
            .first()
            .map(|question| question.question.trim().to_string())
            .unwrap_or_default();
        if let Some(tile_key) = self.tile_by_session.get(&owner).cloned() {
            let mut asked = false;
            if let Some(tile) = self.tile_by_key_mut(&tile_key)
                && !tile
                    .items
                    .iter()
                    .any(|i| matches!(i.as_ref(), ChatItem::Question(q) if q.id == built.id))
            {
                tile.items.push(Arc::new(ChatItem::Question(built)));
                asked = true;
            }
            // the row for the asking run is derived: without this the child
            // keeps reading "Running" while it is actually blocked on the
            // question — the permission path's `mark_attention` is what makes
            // the two kinds of ask agree
            self.mark_attention(&request.session_id, true);
            // every refresh repeats the open asks; only a new one rings
            if asked {
                self.alert_needs_you(&request.session_id, &alert_detail, false, cx);
            }
            self.repaint(cx);
            return;
        }
        let pending = self.pending_questions_by_session.entry(owner).or_default();
        let asked = !pending.iter().any(|i| i.id == built.id);
        if asked {
            pending.push(built);
        }
        self.mark_attention(&request.session_id, true);
        if asked {
            self.alert_needs_you(&request.session_id, &alert_detail, false, cx);
        }
        self.repaint(cx);
    }

    pub(super) fn resolve_question(&mut self, request_id: &str, summary: &str) {
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Question(q) = Arc::make_mut(item)
                    && q.id == request_id
                    && question_awaits_resolution(q)
                {
                    q.resolution = Some(summary.to_string());
                    for question in &mut q.questions {
                        question.locked = true;
                    }
                }
            }
        }
        for pending in self.pending_questions_by_session.values_mut() {
            for item in pending {
                if item.id == request_id && question_awaits_resolution(item) {
                    item.resolution = Some(summary.to_string());
                    for question in &mut item.questions {
                        question.locked = true;
                    }
                }
            }
        }
    }

    pub fn submit_question(&mut self, question_id: &str, cx: &mut Context<Self>) {
        let mut answers: Option<Vec<Vec<String>>> = None;
        let mut field_ids: Vec<String> = Vec::new();
        let mut session_id = None;
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Question(q) = Arc::make_mut(item)
                    && q.id == question_id
                    && q.is_pending()
                    && q.can_submit()
                {
                    answers = Some(q.questions.iter().map(|e| e.answer()).collect());
                    field_ids = q.questions.iter().map(|e| e.field_id.clone()).collect();
                    q.resolution = Some(format!(
                        "sending {}…",
                        answers
                            .as_ref()
                            .unwrap()
                            .iter()
                            .map(|a| if a.is_empty() {
                                "(empty)".to_string()
                            } else {
                                a.join(", ")
                            })
                            .collect::<Vec<_>>()
                            .join(" · ")
                    ));
                    for question in &mut q.questions {
                        question.locked = true;
                    }
                    session_id = Some(q.session_id.clone());
                }
            }
        }
        let (Some(answers), Some(session_id)) = (answers, session_id) else {
            return;
        };
        let summary = answers
            .iter()
            .map(|answer| {
                if answer.is_empty() {
                    "(empty)".to_string()
                } else {
                    answer.join(", ")
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let harness = self.session_harness(&session_id);
        let mut values = serde_json::Map::new();
        for (field, answer) in field_ids.iter().zip(answers.iter()) {
            values.insert(
                field.clone(),
                if answer.len() == 1 {
                    serde_json::json!(answer[0])
                } else {
                    serde_json::json!(answer)
                },
            );
        }
        let params = serde_json::json!({
            "harness": harness.as_str(),
            "session": session_id,
            "form": question_id,
            "values": serde_json::Value::Object(values),
        });
        self.runtime_reply_ask(
            "question",
            question_id,
            harness.as_str(),
            &session_id,
            "reply_form",
            params,
            false,
            cx,
        );
        let _ = summary;
    }

    pub fn dismiss_question(&mut self, question_id: &str, cx: &mut Context<Self>) {
        let mut session_id = None;
        for tile in &mut self.open_tiles {
            for item in &mut tile.items {
                if let ChatItem::Question(q) = Arc::make_mut(item)
                    && q.id == question_id
                    && q.is_pending()
                {
                    q.resolution = Some("dismissing…".into());
                    for question in &mut q.questions {
                        question.locked = true;
                    }
                    session_id = Some(q.session_id.clone());
                }
            }
        }
        let Some(session_id) = session_id else { return };
        let harness = self.session_harness(&session_id);
        let params = serde_json::json!({
            "harness": harness.as_str(),
            "session": session_id,
            "form": question_id,
            "values": {},
        });
        self.runtime_reply_ask(
            "question",
            question_id,
            harness.as_str(),
            &session_id,
            "reply_form",
            params,
            false,
            cx,
        );
    }

    // ---- question interaction ----

    /// Toggles a question option: single-select clears siblings, multi keeps them.
    pub fn toggle_question_option(
        &mut self,
        tile_key: &str,
        question_id: &str,
        qi: usize,
        oi: usize,
        multiple: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tile) = self.tile_by_key_mut(tile_key) else {
            return;
        };
        for item in &mut tile.items {
            if let ChatItem::Question(q) = Arc::make_mut(item) {
                if q.id != question_id {
                    continue;
                }
                let Some(entry) = q.questions.get_mut(qi) else {
                    return;
                };
                for (i, option) in entry.options.iter_mut().enumerate() {
                    if multiple && i == oi {
                        option.is_selected = !option.is_selected;
                    } else if !multiple {
                        option.is_selected = i == oi;
                    }
                }
            }
        }
        self.repaint(cx);
    }

    /// Write-through for a question custom-answer field. Deliberately
    /// notify-free: the field lives in its own leaf view (typing must not
    /// repaint the window) and the leaf nudges the tile only when the
    /// answer's filled state flips, since that is the only visible
    /// consequence outside the field (the Answer button's can_submit).
    pub fn set_question_custom(
        &mut self,
        tile_key: &str,
        question_id: &str,
        qi: usize,
        text: String,
    ) {
        let Some(tile) = self.tile_by_key_mut(tile_key) else {
            return;
        };
        // make_mut only the one question item: a blind per-item make_mut
        // deep-copies the whole transcript on every keystroke
        let Some(index) = tile
            .items
            .iter()
            .position(|i| matches!(i.as_ref(), ChatItem::Question(q) if q.id == question_id))
        else {
            return;
        };
        if let ChatItem::Question(q) = Arc::make_mut(&mut tile.items[index])
            && let Some(entry) = q.questions.get_mut(qi)
        {
            entry.custom_text = text;
        }
    }
}

/// A question still waiting for the harness, including the in-flight
/// "sending …"/"dismissing …" resolution that submit/dismiss install before
/// the reply returns. A settled question keeps its final summary.
fn question_awaits_resolution(question: &QuestionItem) -> bool {
    match question.resolution.as_deref() {
        None => true,
        Some(text) => text.starts_with("sending ") || text.starts_with("dismissing "),
    }
}
