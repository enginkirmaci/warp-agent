use super::*;

impl Store {
    // ---- stream events (HandleEvent port) ----
    //
    // The raw frame is the store's one event vocabulary. The runtime adapter
    // translates each protocol-4 `harness-event` push into this opencode-shaped
    // JSON and calls back in through [`Store::handle_stream_event`]. Each arm
    // below names the harness fact that produces it, so a dead arm is visible
    // rather than plausible.

    pub(super) fn handle_stream_event(
        &mut self,
        ws_key: &str,
        evt: &serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let type_ = evt
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let data = evt.get("properties").unwrap_or(evt);
        match type_ {
            // raw: `oc::forward_events` on every successful attach.
            "server.connected" => {
                let harness = crate::harness::harness_for_key(ws_key)
                    .map(|id| crate::harness::label(&id))
                    .unwrap_or("harness");
                self.announce_for_key(
                    ws_key,
                    &format!("Connected to the {harness} event stream."),
                    cx,
                );
            }
            // HarnessEvent::SessionCreated / SessionChanged
            "session.created" | "session.updated" => {
                if let Some(info) = data.get("info") {
                    let tracked_id = info.get("id").and_then(serde_json::Value::as_str);
                    let parent_id = info.get("parentID").and_then(serde_json::Value::as_str);
                    let agent = info.get("agent").and_then(serde_json::Value::as_str);
                    // the server owns the title and revises it as the chat
                    // earns a better one. Adopt it live so the tile header and
                    // the sidebar row do not wait for a list refresh.
                    if let Some(id) = tracked_id
                        && let Some(title) = info.get("title").and_then(serde_json::Value::as_str)
                    {
                        self.adopt_session_title(id, title, cx);
                    }
                    // the row's own running flag seeds the run tree: a child
                    // that started inside this turn is live before any list
                    // can say so, and a status flip may never arrive for it
                    let running = info.get("running").and_then(serde_json::Value::as_bool);
                    let origin = info.get("origin").and_then(serde_json::Value::as_str);
                    // an event that carries no `parentID` says nothing about
                    // lineage: a title-only update can fold into one, and
                    // treating that as "no parent" wiped the child's row
                    let parent_known = info.get("parentID").is_some();
                    if self.track_session_parent(tracked_id, parent_id, parent_known, agent, origin)
                    {
                        // subagent tracking feeds the sidebar spinners too; rare
                        self.sync_run_rows();
                        self.refresh_tile_agents();
                        self.repaint(cx);
                    }
                    if let (Some(id), Some(running)) = (tracked_id, running) {
                        self.set_running(Some(id), running);
                    }
                }
                // metadata-only session pings changed nothing visible: the
                // dirty set stays empty and the flush is a no-op
                self.notify_stream(cx);
                return;
            }
            // HarnessEvent::MessageSnapshot
            "message.updated" => {
                if let Some(tile_key) = self.tile_from_data(data, ws_key) {
                    self.with_tile(&tile_key, |tile, store, _| {
                        tile.on_message_updated(data, store)
                    });
                    self.mark_stream_dirty(tile_key, cx);
                }
                return;
            }
            // HarnessEvent::PartSnapshot
            "message.part.updated" => {
                // the stream re-sends unchanged part snapshots constantly while a
                // turn runs; only an actual transcript change may repaint
                if let Some(tile_key) = self.tile_from_data(data, ws_key) {
                    let changed = self
                        .with_tile(&tile_key, |tile, _store, _| tile.on_part_updated(data))
                        .unwrap_or(false);
                    if changed {
                        self.mark_stream_dirty(tile_key, cx);
                    }
                }
                return;
            }
            // the append form of the same update: live text streams as a tail
            // instead of a growing full snapshot, so a long answer does not
            // resend itself on every flush
            "message.part.delta" => {
                if let Some(tile_key) = self.tile_from_data(data, ws_key) {
                    let changed = self
                        .with_tile(&tile_key, |tile, _store, _| tile.on_part_delta(data))
                        .unwrap_or(false);
                    if changed {
                        self.mark_stream_dirty(tile_key, cx);
                    }
                }
                return;
            }
            // HarnessEvent::PermissionAsked (v1 and attached/v2 agree on the
            // `permission`/`patterns` shape the card reads)
            "permission.asked" => self.on_permission_asked(data, false, false, cx),
            "permission.v2.asked" => self.on_permission_asked(data, true, false, cx),
            // HarnessEvent::QuestionAsked. A reply/dismissal arrives as
            // HarnessEvent::QuestionResolved, which resolves the card directly;
            // no `question.replied` frame is left to match here.
            "question.asked" => self.on_question_asked(data, cx),
            // HarnessEvent::SessionStatus { state: Busy | Retry }
            "session.status" => {
                let status = read_status(data);
                let status_session = read_session_id(data);
                let busy = status == "busy" || status == "retry";
                if let Some(sid) = status_session {
                    if busy {
                        // the harness went on after the error it reported
                        self.failed_turns.remove(sid);
                    }
                    if self.subagent_by_session.contains_key(sid) {
                        self.set_subagent_running(sid, busy);
                    } else {
                        self.set_running(Some(sid), busy);
                        // the transcript's "Working…" line is the turn's status,
                        // not a row: the typed path draws it from a step part,
                        // and a raw-only adapter has no step part to forward,
                        // so the status carries it
                        if let Some(tile_key) =
                            self.tile_for_session(sid).map(|tile| tile.key.clone())
                        {
                            if busy {
                                self.tile_note_once(&tile_key, super::notes::STEP_NOTE, cx);
                            } else {
                                self.tile_note_remove(&tile_key, super::notes::STEP_NOTE, cx);
                            }
                        }
                    }
                }
            }
            // HarnessEvent::SessionStatus { state: Idle }
            "session.idle" => {
                let idle_session = read_session_id(data);
                if let Some(sid) = idle_session {
                    // a harness reports a session it has only just added as
                    // idle before its first turn starts. Settling a door run
                    // on that idle answers it with no text
                    // and retires the background chat, which aborts the very
                    // turn the run is waiting for, so only a session that
                    // actually ran — or one that already has text — may answer
                    // it below.
                    self.set_running(Some(sid), false);
                    self.set_subagent_running(sid, false);
                    // the turn is over: the status note must not outlive it
                    if let Some(tile_key) = self.tile_for_session(sid).map(|tile| tile.key.clone())
                    {
                        self.tile_note_remove(&tile_key, super::notes::STEP_NOTE, cx);
                    }
                    if self.revealed_external_sessions.contains(sid) {
                        // A revealed debug session belongs to its external
                        // owner (Flow): show its status passively without GUI
                        // duration notes, alerts, auto-retry or queue drains.
                        self.repaint(cx);
                        return;
                    }
                    // one read of the turn for both surfaces: the transcript's
                    // "done in …" line and the alert a person elsewhere gets
                    let steer = self.steer_requested_by_session.remove(sid);
                    let turn = self.note_turn_duration(sid, cx);
                    let turn_stopped = turn.is_some_and(|(stopped, _)| stopped);
                    let failed = self.failed_turns.remove(sid);
                    let resending = self.retry_due_by_session.contains(sid)
                        || self.retry_timer_by_session.contains_key(sid);
                    if let Some((stopped, elapsed)) = turn
                        && !resending
                    {
                        self.alert_turn_finished(sid, stopped, failed, elapsed, cx);
                    }
                    // A terminal run-state may already have consumed the
                    // user-stop flag; the note marker keeps "stopped in" and
                    // the plain-Stop drain gate correct for this late idle.
                    let stopped = turn_stopped
                        || self.user_stopped_by_session.remove(sid)
                        || self.stopped_note_by_session.remove(sid);
                    // a background run's turn settling must not pull its
                    // (about to be deleted) session into the sidebar lists
                    let background = self
                        .tile_for_session(sid)
                        .is_some_and(|tile| tile.background);
                    let _ = background;
                    let sid = sid.to_string();
                    if stopped || steer {
                        self.cancel_auto_retry(&sid);
                    }
                    if self.schedule_auto_retry(&sid, cx) {
                        // the turn died retryable: the stored prompt is re-sent
                        // after a pause; the queue drains on the retry's idle
                    } else if !stopped || steer {
                        // A plain Stop parks this chat's queue until the user
                        // acts again; only Steer's own cancellation drains the
                        // entry it moved to the front. Steer is an explicit
                        // user send, so it skips the ready-map gate that a
                        // normal idle drain honours.
                        if steer {
                            self.resume_user_queue(&sid, cx);
                        } else {
                            self.try_drain_queue(&sid, cx);
                        }
                    }
                }
            }
            // HarnessEvent::Todos
            "todo.updated" => {
                if let Some(tile_key) = self.tile_from_data(data, ws_key) {
                    self.with_tile(&tile_key, |tile, _store, _k| {
                        tile.on_todos_updated(data);
                    });
                }
            }
            // HarnessEvent::PartRemoved
            "message.part.removed" => {
                if let Some(tile_key) = self.tile_from_data(data, ws_key) {
                    self.with_tile(&tile_key, |tile, _store, _k| tile.on_part_removed(data));
                }
            }
            // HarnessEvent::Error { session: Some(..) }; a server-level error
            // is announced directly and never reaches this match
            "session.error" => {
                let (message, retryable) = read_error_info(data);
                let error_session = read_session_id(data);
                if let Some(sid) = error_session {
                    // A harness reports its own abort as an error frame
                    // ("Aborted" / "Step interrupted"). After an explicit
                    // Stop or Steer that is expected, never a red transcript
                    // note and never an auto-retry trigger.
                    if self.quiet_stop_by_session.contains(sid)
                        || self.user_stopped_by_session.contains(sid)
                        || self.stopped_note_by_session.contains(sid)
                        || self.steer_requested_by_session.contains(sid)
                    {
                        return;
                    }
                    let attempt = if retryable && !self.revealed_external_sessions.contains(sid) {
                        self.arm_auto_retry(sid)
                    } else {
                        None
                    };
                    if attempt.is_none() {
                        self.failed_turns.insert(sid.to_string());
                    }
                    // a background chat posts nothing visible: its notes
                    // would land on the user's own tiles once the hidden
                    // tile retires
                    let background = self
                        .tile_for_session(sid)
                        .is_some_and(|tile| tile.background);
                    if !background {
                        match attempt {
                            Some(attempt) => self.post_note_for_session(
                                sid,
                                &format!("Connection lost — re-sending the last prompt (attempt {attempt}/{MAX_AUTO_RETRY})…"),
                                false,
                            ),
                            None => self.post_note_for_session(sid, &message, true),
                        }
                    }
                } else {
                    self.announce(&message, true, cx);
                }
            }
            // an event type nothing renders must not repaint the window — the
            // bus emits plenty of these while a turn runs
            _ => return,
        }
        self.repaint(cx);
    }

    /// Repaint coalescer for the high-frequency stream arms (part and
    /// message updates): flush now when the last one is old enough,
    /// otherwise schedule a single deferred flush — a streaming transcript
    /// repaints at most once per STREAM_REPAINT_INTERVAL no matter how fast
    /// tokens arrive, and only the tiles that actually changed.
    fn notify_stream(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let since_last = self.stream_repaint_last.map(|t| now.duration_since(t));
        if since_last.is_none_or(|d| d >= STREAM_REPAINT_INTERVAL) {
            self.stream_repaint_last = Some(now);
            self.stream_repaint_scheduled = false;
            self.flush_stream(cx);
            return;
        }
        if self.stream_repaint_scheduled {
            return;
        }
        self.stream_repaint_scheduled = true;
        let wait = STREAM_REPAINT_INTERVAL - since_last.unwrap();
        cx.spawn(async move |store, cx| {
            cx.background_executor().timer(wait).await;
            let _ = store.update(cx, |store, cx| {
                store.stream_repaint_scheduled = false;
                store.stream_repaint_last = Some(Instant::now());
                store.flush_stream(cx);
            });
        })
        .detach();
    }

    /// Queue a tile into the coalesced stream flush.
    pub(super) fn mark_stream_dirty(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.stream_dirty.contains(&key) {
            self.stream_dirty.push(key);
        }
        self.notify_stream(cx);
    }

    /// Drain the stream-dirty set into per-tile revision bumps. Fires no
    /// store-level notify: unchanged tiles keep their cached subtree and the
    /// sidebar doesn't rebuild for token noise.
    fn flush_stream(&mut self, cx: &mut Context<Self>) {
        for key in std::mem::take(&mut self.stream_dirty) {
            self.touch_tile(&key, cx);
        }
    }

    fn tile_from_data(&self, data: &serde_json::Value, ws_key: &str) -> Option<String> {
        if let Some(id) = read_session_id(data) {
            return self.tile_by_session.get(id).cloned();
        }
        // events without a session id belong to a tile of the same workspace
        let focused = self
            .focused_tile
            .as_deref()
            .and_then(|key| self.tile_by_key(key))?;
        let focused_session = focused.session_id.as_ref()?;
        if self
            .workspace_by_session
            .get(focused_session)
            .map(|p| p == ws_key)
            .unwrap_or(false)
        {
            Some(focused.key.clone())
        } else {
            None
        }
    }

    /// Turn finished: drop a muted note telling how long the prompt took, send to final answer.
    /// A user-aborted turn says "stopped in" instead — it didn't finish.
    ///
    /// Returns what the turn was, so the alert hook can read the same facts: the
    /// note is the transcript's line about the turn and the alert is the one a
    /// person elsewhere gets, and both must agree on whether the person stopped
    /// it and how long it took. `None` when no turn was running (a status flip
    /// for a session this app never prompted).
    fn note_turn_duration(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<(bool, std::time::Duration)> {
        let start = self.turn_start_by_session.remove(session_id)?;
        let stopped = self.user_stopped_by_session.remove(session_id)
            || self.stopped_note_by_session.remove(session_id);
        let elapsed = start.elapsed();
        let duration = format_duration(elapsed);
        let Some(tile_key) = self.tile_by_session.get(session_id).cloned() else {
            return Some((stopped, elapsed));
        };
        let text = format!(
            "{} in {}",
            if stopped { "stopped" } else { "done" },
            duration
        );
        let note_key = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(&tile_key) {
            tile.items.push(Arc::new(ChatItem::SystemNote {
                key: note_key,
                text,
                is_error: false,
            }));
        }
        let _ = cx;
        Some((stopped, elapsed))
    }
}
