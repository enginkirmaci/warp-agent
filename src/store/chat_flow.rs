use super::*;

impl Store {
    pub fn tile_for_session_mut(&mut self, session_id: &str) -> Option<&mut ChatTile> {
        let key = self.tile_by_session.get(session_id)?.clone();
        self.tile_by_key_mut(&key)
    }

    pub(super) fn create_tile(&mut self, cx: &mut Context<Self>) -> &mut ChatTile {
        let key = format!("t{}", self.next_tile_key);
        self.next_tile_key += 1;
        let harness = self.settings.default_harness_id();
        let model = self.seed_model_for(harness.clone());
        // a variant only makes sense next to a model; the model's own list
        // decides the rest when the tile is built
        let variant = model.as_ref().and_then(|_| self.seed_variant());
        // A new draft starts on the server default instead of inheriting the
        // other harness's agent name: every current harness owns its catalog.
        let agent = None;
        let mut tile = ChatTile::new(key.clone(), model, agent, variant);
        tile.harness = harness.clone();
        tile.workspace = self.selected_workspace.clone();
        tile.apply_variant_list(
            &self.variants_by_model,
            self.settings.default_variant_highest,
        );
        tile.rev = Some(cx.new(|_| ()));
        self.open_tiles.push(tile);
        // the composer's worktree toggle is offered only where it can work
        self.probe_selected_repository();
        self.tile_by_key_mut(&key).unwrap()
    }

    /// The seed model for a new chat: the last model used, then the settings
    /// default, but only when the chosen harness lists it. The UI remembers
    /// one last-used key across harnesses, and a key means nothing to a
    /// harness that did not list it.
    fn seed_model_for(&self, harness: HarnessId) -> Option<String> {
        seed_model_for_harness(
            self.ui.model.as_deref(),
            self.settings.default_model.as_deref(),
            &self.model_infos,
            &harness,
        )
    }

    /// Moves untouched drafts from the old default harness to the new one.
    /// A draft that already carries a session, text or a manual harness pick
    /// is left alone, and a switch clears the model/variant that belonged to
    /// the old harness.
    pub fn retarget_untouched_drafts(
        &mut self,
        from: HarnessId,
        to: HarnessId,
        cx: &mut Context<Self>,
    ) {
        if from == to {
            return;
        }
        let mut changed = false;
        for tile in &mut self.open_tiles {
            if tile.background || !tile.is_untouched() || tile.harness != from {
                continue;
            }
            tile.harness = to.clone();
            tile.selected_model = None;
            tile.selected_variant = None;
            // an agent preset from the old harness must not ride a draft the
            // new harness never listed it on
            tile.selected_agent = None;
            changed = true;
        }
        if changed {
            // the picked harness's catalog and agent presets come from the
            // runtime, so a switch re-reads them through protocol 4
            self.refresh_catalog(to, cx);
            self.repaint(cx);
        }
    }

    /// New chat: focus the trailing untouched draft or open a new tile, then connect.
    pub fn new_chat(&mut self, cx: &mut Context<Self>) {
        let Some(ws_path) = self.selected_workspace.clone() else {
            return;
        };
        if let Some(ws) = self.workspace_by_path_mut(&ws_path) {
            ws.set_expanded(true); // the new chat belongs in a visible sidebar section
        }
        let untouched_last = self
            .open_tiles
            .last()
            .map(|t| t.is_untouched())
            .unwrap_or(false);
        if untouched_last {
            let key = self.open_tiles.last().unwrap().key.clone();
            // nothing was written in it yet, so the reused draft is this
            // folder's new chat
            if let Some(tile) = self.tile_by_key_mut(&key) {
                tile.workspace = Some(ws_path);
            }
            self.probe_selected_repository();
            self.focus_tile(&key, cx);
        } else {
            let key = {
                let tile = self.create_tile(cx);
                tile.key.clone()
            };
            self.focus_tile(&key, cx);
        }
        self.repaint(cx);
    }

    /// Switches a draft's harness. Only drafts: a chat with a session is
    /// bound to the server it was created on.
    pub fn set_tile_harness(&mut self, tile_key: &str, harness: HarnessId, cx: &mut Context<Self>) {
        if !self.harness_enabled(&harness) {
            return;
        }
        if let Some(tile) = self.tile_by_key(tile_key)
            && tile.session_id.is_none()
            && tile.harness != harness
        {
            self.cancel_prompt_optimize_for(tile_key);
            if let Some(tile) = self.tile_by_key_mut(tile_key) {
                tile.harness = harness.clone();
                // catalogs name different models — a draft must not carry a
                // model the new harness never listed; back to server default
                tile.selected_model = None;
                tile.selected_variant = None;
                // an agent preset is the old harness's own too
                tile.selected_agent = None;
            }
        }
        // the runtime owns every harness: a switch asks it for nothing here;
        // the catalog refresh control and attach snapshot supply the pickers
        let _ = cx;
    }

    pub fn new_chat_for_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.selected_workspace.as_deref() != Some(path) {
            self.select_workspace(path, cx);
        }
        self.new_chat(cx);
    }

    pub fn focus_tile(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.focused_tile.as_deref() == Some(key) {
            return;
        }
        // A closed tile is not focusable: a stale run-time mapping must not
        // become the focused key or every later sidebar click would target a
        // tile that is not in the grid.
        if self.tile_by_key(key).is_none() {
            return;
        }
        for tile in &mut self.open_tiles {
            tile.is_focused = tile.key == key;
        }
        self.focused_tile = Some(key.to_string());
        // record the focused chat only on the workspace it belongs to
        let session = self.tile_by_key(key).and_then(|t| t.session_id.clone());
        let owner = session
            .as_ref()
            .and_then(|sid| self.workspace_by_session.get(sid).cloned());
        if let Some(ws) = self.selected_workspace_mut() {
            match owner {
                Some(path) if path == ws.folder_path() => ws.state.active_session = session,
                None => ws.state.active_session = None,
                _ => {}
            }
        }
        self.update_sidebar_selection();
        self.persist_tiles();
        self.save_state();
        self.repaint(cx);
    }

    /// The live tile key for a session, dropping a mapping whose tile was
    /// closed. A late run event can have rebound the session to the dead
    /// tile's key; a sidebar click must clear that and load a fresh tile.
    pub(super) fn open_tile_key_for_session(&mut self, session_id: &str) -> Option<String> {
        let key = self.tile_by_session.get(session_id)?.clone();
        if self.tile_by_key(&key).is_some() {
            Some(key)
        } else {
            self.tile_by_session.remove(session_id);
            None
        }
    }

    /// Closing a tile only un-tiles it; the chat stays in the sidebar and keeps running in the background.
    pub fn close_tile(&mut self, key: &str, cx: &mut Context<Self>) {
        let was_focused = self.focused_tile.as_deref() == Some(key);
        self.detach_tile(key, cx);
        if !was_focused {
            self.persist_tiles();
            self.save_state();
        }
        self.repaint(cx);
    }

    pub(super) fn detach_tile(&mut self, key: &str, cx: &mut Context<Self>) {
        // a closed tile owns no composer optimizer run anymore
        self.cancel_prompt_optimize_for(key);
        // A closed tile cannot receive a prompt outcome: drop its in-flight
        // marker so reopening a fresh draft is never gated by a stale key.
        self.prompt_in_flight.remove(key);
        self.pending_draft_runs
            .retain(|_, pending| pending.tile_key != key);
        let session = self
            .open_tiles
            .iter()
            .find(|t| t.key == key)
            .and_then(|t| t.session_id.clone());
        if let Some(sid) = session {
            // a pending card must survive its chat closing: a harness may offer
            // no pull that could restore one, so the ask would be lost and the
            // run behind it would stay blocked with nothing to answer
            self.repark_pending_cards(&sid);
            // the saved draft is written from open tiles, and this one is
            // about to stop being one
            if let Some(input) = self.tile_by_key(key).map(|tile| tile.input.clone()) {
                if input.trim().is_empty() {
                    self.ui.drafts.remove(&sid);
                } else {
                    self.ui.drafts.insert(sid.clone(), input);
                }
            }
            self.unrestored_sessions.remove(&sid);
            // a closed debug tile is an ordinary external session again: its
            // events are not this window's
            self.revealed_external_sessions.remove(&sid);
            self.tile_by_session.remove(&sid);
            self.forget_saved_tile(&sid);
        }
        self.open_tiles.retain(|t| t.key != key);
        if self.focused_tile.as_deref() == Some(key) {
            self.focused_tile = self.open_tiles.last().map(|t| t.key.clone());
            for tile in &mut self.open_tiles {
                tile.is_focused = self.focused_tile.as_deref() == Some(tile.key.as_str());
            }
            if let Some(focus) = self.focused_tile.clone() {
                self.focus_tile(&focus, cx);
            }
        }
    }

    fn forget_saved_tile(&mut self, session_id: &str) {
        let Some(path) = self.workspace_by_session.get(session_id).cloned() else {
            return;
        };
        if let Some(ws) = self.workspace_by_path_mut(&path) {
            ws.state.open_sessions.retain(|id| id != session_id);
            if ws.state.active_session.as_deref() == Some(session_id) {
                ws.state.active_session = None;
            }
        }
    }

    /// Drafts without content are dropped once real chats are restored.
    pub(super) fn prune_untouched_drafts(&mut self, cx: &mut Context<Self>) {
        if self.tile_by_session.is_empty() {
            return;
        }
        let untouched: Vec<String> = self
            .open_tiles
            .iter()
            .filter(|t| t.is_untouched())
            .map(|t| t.key.clone())
            .collect();
        for key in untouched {
            if self.open_tiles.len() == 1 {
                break;
            }
            self.open_tiles.retain(|t| t.key != key);
            if self.focused_tile.as_deref() == Some(&key) {
                self.focused_tile = None;
            }
        }
        let _ = cx;
    }

    /// Mirrors the queue's entries for this tile's session into the tile's
    /// own row list, in queue order. The strip draws exactly these keys, so
    /// opening a chat, enqueueing a prompt or draining one all move the UI
    /// from this one projection.
    pub(super) fn show_queued_for(&mut self, tile_key: &str) {
        let Some(session_id) = self
            .tile_by_key(tile_key)
            .and_then(|t| t.session_id.clone())
        else {
            return;
        };
        let keys: Vec<usize> = self
            .queue
            .iter()
            .filter(|e| e.session_id == session_id)
            .map(|e| e.key)
            .collect();
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.queue_rows = keys;
        }
    }

    /// Parks one prompt in the production queue for a busy session and shows
    /// it on the tile right away. `front` preserves the order of a drained or
    /// steered prompt that the runtime still refused as busy; a fresh send
    /// joins the back of that session's queue.
    pub(super) fn enqueue_prompt(
        &mut self,
        tile_key: &str,
        session_id: &str,
        text: String,
        attachments: Vec<AttachmentItem>,
        front: bool,
    ) -> usize {
        let key = self.next_key;
        self.next_key += 1;
        let entry = QueueEntry {
            session_id: session_id.to_string(),
            text,
            attachments,
            key,
        };
        let insert_at = if front {
            self.queue
                .iter()
                .position(|queued| queued.session_id == session_id)
                .unwrap_or(self.queue.len())
        } else {
            self.queue.len()
        };
        self.queue.insert(insert_at, entry);
        self.show_queued_for(tile_key);
        key
    }

    // ---- sending ----

    pub fn send_from_tile(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let (text, attachment_count) = {
            let Some(tile) = self.tile_by_key(tile_key) else {
                return;
            };
            (tile.input.trim().to_string(), tile.attachments.len())
        };
        if text.is_empty() && attachment_count == 0 {
            return;
        }
        self.send_runtime_from_tile(tile_key, cx);
    }

    pub(super) fn on_worktree_created(
        &mut self,
        tile_key: String,
        folder: String,
        branch: String,
        cx: &mut Context<Self>,
    ) {
        let folder = normalize_dir(&folder);
        self.install_workspace(&folder, cx);
        if let Some(tile) = self.tile_by_key_mut(&tile_key)
            && let Some(state) = tile.worktree.as_mut()
        {
            state.creating = false;
            state.folder = Some(folder.clone());
            state.branch = branch.clone();
        }
        self.tile_note(&tile_key, &format!("Worktree ready: {branch}"), false, cx);
        // The runtime owns the harness and accepts the worktree folder as the
        // prompt's workspace, so the parked send resumes as soon as the
        // checkout exists; nothing has to start a GUI-side server first.
        self.send_from_tile(&tile_key, cx);
        self.save_state();
        self.repaint(cx);
    }

    /// A chat whose worktree folder disappeared cannot send: the guard marks
    /// the tile, says why once, and the composer offers the restore. Returns
    /// true when it took the send.
    pub(super) fn worktree_guard(&mut self, tile_key: &str, cx: &mut Context<Self>) -> bool {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return false;
        };
        let Some(folder) = tile
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.folder.clone())
        else {
            return false;
        };
        let was_missing = tile
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.missing);
        if std::path::Path::new(&folder).is_dir() {
            // a restored checkout (by hand or by the restore action) sends again
            if was_missing {
                if let Some(worktree) = self
                    .tile_by_key_mut(tile_key)
                    .and_then(|tile| tile.worktree.as_mut())
                {
                    worktree.missing = false;
                }
                self.repaint(cx);
            }
            return false;
        }
        if !was_missing {
            let branch = self
                .tile_by_key(tile_key)
                .and_then(|tile| tile.worktree.as_ref())
                .map(|worktree| worktree.branch.clone())
                .unwrap_or_default();
            if let Some(worktree) = self
                .tile_by_key_mut(tile_key)
                .and_then(|tile| tile.worktree.as_mut())
            {
                worktree.missing = true;
            }
            self.tile_note(
                tile_key,
                &format!(
                    "The worktree for {branch} is gone ({folder}). Restore it to keep this chat going."
                ),
                true,
                cx,
            );
        }
        true
    }

    /// A draft with the worktree toggle on creates its worktree before it can
    /// create a session; the send stays parked in the composer and resumes
    /// when that worktree's server is up. Returns true when it took the send.
    pub(super) fn worktree_prepare(&mut self, tile_key: &str, cx: &mut Context<Self>) -> bool {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return false;
        };
        if tile.session_id.is_some() {
            return false;
        }
        let Some(worktree) = tile.worktree.clone() else {
            return false;
        };
        if !worktree.enabled || worktree.folder.is_some() {
            return false;
        }
        if worktree.creating {
            // a second press while the first create is in flight must not
            // start another worktree
            return true;
        }
        let Some(repo) = self.draft_parent_workspace(tile_key) else {
            return false;
        };
        let branch = if worktree.branch.trim().is_empty() {
            warpui_kit_worktree::branch_name(&draft_title(tile))
        } else {
            worktree.branch.trim().to_string()
        };
        if let Some(tile) = self.tile_by_key_mut(tile_key)
            && let Some(state) = tile.worktree.as_mut()
        {
            state.branch = branch.clone();
            state.creating = true;
            state.pending_send = true;
        }
        self.tile_note(tile_key, &format!("Creating worktree {branch}…"), false, cx);
        let _ = self
            .worktree_tx
            .try_send(worktree_worker::WorktreeCommand::Create {
                tile_key: tile_key.to_string(),
                repo,
                branch,
            });
        self.repaint(cx);
        true
    }

    pub fn steer_queued(&mut self, queue_key: usize, cx: &mut Context<Self>) {
        let Some(index) = self.queue.iter().position(|e| e.key == queue_key) else {
            return;
        };
        let entry = self.queue[index].clone();
        let tile_key = self.tile_by_session.get(&entry.session_id).cloned();
        if !self.is_busy(&entry.session_id) {
            // nothing running anymore: dispatch it right away
            let Some(tile_key) = tile_key else {
                // closed chat: keep the prompt queued until its chat reopens
                return;
            };
            self.queue.remove(index);
            if let Some(tile) = self.tile_by_key_mut(&tile_key) {
                tile.queue_rows.retain(|k| *k != queue_key);
            }
            self.drain_parked_by_session.remove(&entry.session_id);
            self.steer_requested_by_session.remove(&entry.session_id);
            let choice = self
                .tile_by_key(&tile_key)
                .map(attached_choice)
                .unwrap_or_default();
            self.runtime_dispatch_prompt(
                &tile_key,
                Some(entry.session_id.clone()),
                entry.text,
                entry.attachments,
                choice,
                true,
                0,
                cx,
            );
            return;
        }
        // put it in front of its own session's queue; the running turn's idle
        // then sends this one first, without jumping ahead of another chat.
        let first_same = self
            .queue
            .iter()
            .position(|queued| queued.session_id == entry.session_id)
            .unwrap_or(index);
        if first_same != index {
            let steered = self.queue.remove(index);
            self.queue.insert(first_same, steered);
            if let Some(tile_key) = tile_key.as_deref() {
                self.show_queued_for(tile_key);
            }
        }
        // Steer means abort the running turn and send this next. A chat whose
        // tile was closed still has a session mapping, so cancel by session.
        if let Some(tile_key) = tile_key {
            self.abort_tile(&tile_key, cx);
        } else {
            self.runtime_cancel_session(&entry.session_id, cx);
        }
        // The cancel above was issued as a plain Stop; mark it as Steer so
        // its idle/terminal completion drains the chosen front entry.
        self.drain_parked_by_session.remove(&entry.session_id);
        self.steer_requested_by_session
            .insert(entry.session_id.clone());
    }

    /// Edit: pull a queued prompt back into the composer, dropping it from the queue.
    pub fn edit_queued(&mut self, queue_key: usize, cx: &mut Context<Self>) {
        let Some(index) = self.queue.iter().position(|e| e.key == queue_key) else {
            return;
        };
        let Some(tile_key) = self
            .tile_by_session
            .get(&self.queue[index].session_id)
            .cloned()
        else {
            // the chat is closed: keep the prompt queued until it reopens
            return;
        };
        let entry = self.queue.remove(index);
        if let Some(tile) = self.tile_by_key_mut(&tile_key) {
            tile.queue_rows.retain(|k| *k != queue_key);
            tile.set_input_direct(entry.text.clone());
            for attachment in entry.attachments {
                tile.attachments.push(attachment);
            }
        }
        self.clear_parked_if_queue_empty(&entry.session_id);
        self.repaint(cx);
    }

    pub fn remove_queued(&mut self, queue_key: usize, cx: &mut Context<Self>) {
        let session = self
            .queue
            .iter()
            .find(|entry| entry.key == queue_key)
            .map(|entry| entry.session_id.clone());
        self.queue.retain(|e| e.key != queue_key);
        for tile in &mut self.open_tiles {
            tile.queue_rows.retain(|k| *k != queue_key);
        }
        if let Some(session) = session {
            self.clear_parked_if_queue_empty(&session);
        }
        self.repaint(cx);
    }

    pub(super) fn drop_queue(&mut self, session_ids: &[String]) {
        let keys: Vec<usize> = self
            .queue
            .iter()
            .filter(|e| session_ids.contains(&e.session_id))
            .map(|e| e.key)
            .collect();
        for key in keys {
            self.remove_queued_inner(key);
        }
        for session in session_ids {
            self.drain_parked_by_session.remove(session);
            self.steer_requested_by_session.remove(session);
        }
    }

    fn remove_queued_inner(&mut self, key: usize) {
        let session = self
            .queue
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.session_id.clone());
        self.queue.retain(|e| e.key != key);
        for tile in &mut self.open_tiles {
            tile.queue_rows.retain(|k| *k != key);
        }
        if let Some(session) = session {
            self.clear_parked_if_queue_empty(&session);
        }
    }

    fn clear_parked_if_queue_empty(&mut self, session_id: &str) {
        if !self
            .queue
            .iter()
            .any(|entry| entry.session_id == session_id)
        {
            self.drain_parked_by_session.remove(session_id);
        }
    }

    /// Sends the oldest queued message after that chat finishes its turn; called on session.idle.
    pub(super) fn try_drain_queue(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.drain_queue(session_id, cx, false);
    }

    /// An explicit user send with queued prompts resumes the oldest one even
    /// when the workspace's runtime is currently down: `run-prompt` is what
    /// wakes/respawns the harness, so the user path must not wait for a
    /// connected runtime that only a successful send can restore.
    pub(super) fn resume_user_queue(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.drain_queue(session_id, cx, true);
    }

    fn drain_queue(&mut self, session_id: &str, cx: &mut Context<Self>, force_user: bool) {
        if force_user {
            self.drain_parked_by_session.remove(session_id);
            self.steer_requested_by_session.remove(session_id);
        }
        if self.drain_parked_by_session.contains(session_id) {
            return; // an explicit plain Stop parked this chat's queue
        }
        if !force_user && self.retry_timer_by_session.contains_key(session_id) {
            return; // the failed prompt is re-sent first; its end drains the queue
        }
        if (!force_user && !self.has_runtime(session_id)) || self.is_busy(session_id) {
            return; // busy: a steered prompt already took over; the rest stay queued
        }
        let Some(index) = self.queue.iter().position(|e| e.session_id == session_id) else {
            return;
        };
        // The chat's tile was closed while this prompt waited: keep it in the
        // queue (not lost) and let the reopen path drain it once the chat is
        // open again.
        let Some(tile_key) = self.tile_by_session.get(session_id).cloned() else {
            return;
        };
        let entry = self.queue.remove(index);
        if let Some(tile) = self.tile_by_key_mut(&tile_key) {
            tile.queue_rows.retain(|k| *k != entry.key);
        }
        let choice = self
            .tile_by_key(&tile_key)
            .map(attached_choice)
            .unwrap_or_default();
        self.runtime_dispatch_prompt(
            &tile_key,
            Some(session_id.to_string()),
            entry.text,
            entry.attachments,
            choice,
            true,
            0,
            cx,
        );
    }

    /// Marks a session for an automatic resend when its next idle lands.
    /// Only prompts this app sent qualify, only up to [`MAX_AUTO_RETRY`]
    /// attempts, and an explicitly stopped turn never retries.
    pub(super) fn arm_auto_retry(&mut self, session_id: &str) -> Option<u32> {
        if self.user_stopped_by_session.contains(session_id) {
            return None;
        }
        let payload = self.last_prompt_by_session.get_mut(session_id)?;
        if payload.attempts >= MAX_AUTO_RETRY {
            return None;
        }
        payload.attempts += 1;
        self.retry_due_by_session.insert(session_id.to_string());
        Some(payload.attempts)
    }

    /// Starts the pause before an armed resend. Both turn boundaries (the
    /// durable run's terminal state and the harness idle) call this, in either
    /// order, and only the first one finds the mark. Returns whether a resend
    /// now owns the chat's next prompt.
    pub(super) fn schedule_auto_retry(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        if !self.retry_due_by_session.remove(session_id) {
            return self.retry_timer_by_session.contains_key(session_id);
        }
        let token = self.next_key;
        self.next_key += 1;
        self.retry_timer_by_session
            .insert(session_id.to_string(), token);
        let delay = retry_backoff(
            self.last_prompt_by_session
                .get(session_id)
                .map(|p| p.attempts)
                .unwrap_or(1),
        );
        let sid = session_id.to_string();
        cx.spawn(async move |store, cx| {
            cx.background_executor().timer(delay).await;
            let _ = store.update(cx, |store, cx| store.fire_auto_retry(&sid, token, cx));
        })
        .detach();
        true
    }

    /// Forgets a resend that is armed or waiting: a Stop, a Steer or any newer
    /// prompt wins over it.
    pub(super) fn cancel_auto_retry(&mut self, session_id: &str) {
        self.retry_due_by_session.remove(session_id);
        self.retry_timer_by_session.remove(session_id);
    }

    /// The retry timer fired: put the stored prompt back on the wire.
    /// A prompt the user sent meanwhile or a stop press wins over the retry.
    pub(super) fn fire_auto_retry(
        &mut self,
        session_id: &str,
        token: usize,
        cx: &mut Context<Self>,
    ) {
        if self.retry_timer_by_session.get(session_id) != Some(&token) {
            return; // cancelled, or replaced by a newer resend
        }
        self.retry_timer_by_session.remove(session_id);
        if self.is_busy(session_id) || self.user_stopped_by_session.contains(session_id) {
            return;
        }
        if !self.has_runtime(session_id) {
            self.post_note_for_session(
                session_id,
                "Auto-retry cancelled — this chat's workspace server is stopped.",
                true,
            );
            return;
        }
        let Some(payload) = self.last_prompt_by_session.get(session_id).cloned() else {
            return;
        };
        self.runtime_retry_session(session_id, &payload, cx);
    }

    pub fn abort_tile(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let Some(session_id) = tile.session_id.clone() else {
            // A draft's first prompt has no bound session yet: its run id is
            // still mapped by tile key, so Stop can cancel the queued/harness
            // starting run instead of being a no-op.
            self.runtime_cancel_draft_run(tile_key, cx);
            return;
        };
        self.cancel_auto_retry(&session_id);
        let _ = self.runtime_cancel_session(&session_id, cx);
    }

    pub fn stop_running(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.cancel_auto_retry(session_id);
        self.runtime_cancel_session(session_id, cx);
    }

    pub(super) fn record_prompt(&mut self, text: &str) {
        crate::prompt_history::record(
            &crate::paths::AppPaths::prompt_history_file(),
            &mut self.prompt_history,
            text,
        );
    }

    pub fn prompt_history_count(&self) -> usize {
        self.prompt_history.len()
    }

    pub fn peek_prompt_history(&self, steps_from_end: usize) -> String {
        self.prompt_history[self.prompt_history.len() - steps_from_end - 1].clone()
    }

    /// Cycle depth for a tile: its own sent messages when it has any, else the
    /// global history so a fresh draft still recalls something.
    fn history_count_for(&self, tile_key: &str) -> usize {
        let own = self
            .tile_by_key(tile_key)
            .map(|t| t.sent_prompt_count())
            .unwrap_or(0);
        if own > 0 {
            own
        } else {
            self.prompt_history_count()
        }
    }

    /// `steps_from_end`-th prompt back for a tile (0 = newest), per the same rule.
    fn peek_history_for(&self, tile_key: &str, steps_from_end: usize) -> Option<String> {
        let tile = self.tile_by_key(tile_key)?;
        if tile.sent_prompt_count() > 0 {
            return Some(tile.peek_sent_prompt(steps_from_end));
        }
        if steps_from_end < self.prompt_history.len() {
            return Some(self.peek_prompt_history(steps_from_end));
        }
        None
    }

    /// Terminal-style Up/Down cycling through previously sent prompts; returns false to let the caret move.
    /// The source is the tile's OWN sent user messages, most-recent first; only
    /// a tile with none of its own yet falls back to the global prompt history.
    pub fn cycle_prompt_history(&mut self, tile_key: &str, up: bool) -> bool {
        let count = self.history_count_for(tile_key);
        let (current_index, current_input, current_draft) = {
            let Some(tile) = self.tile_by_key(tile_key) else {
                return false;
            };
            (
                tile.history_index,
                tile.input.clone(),
                tile.history_draft.clone(),
            )
        };
        let mut new_index = current_index;
        let text;
        if up {
            if current_index == 0 {
                if count == 0 {
                    return false;
                }
                new_index = 1;
                text = self.peek_history_for(tile_key, 0);
            } else if current_index < count {
                new_index = current_index + 1;
                text = self.peek_history_for(tile_key, current_index);
            } else {
                text = self.peek_history_for(tile_key, current_index - 1);
            }
        } else {
            if current_index == 0 {
                return false;
            }
            new_index = current_index - 1;
            text = if new_index == 0 {
                Some(current_draft.clone())
            } else {
                self.peek_history_for(tile_key, new_index - 1)
            };
        }
        let Some(text) = text else { return false };
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            if current_index == 0 && up && tile.history_draft.is_empty() {
                tile.history_draft = current_input;
            }
            tile.history_index = new_index;
            tile.set_input_direct(text);
        }
        true
    }

    /// Re-prompt: sends a previous user message's text again in this chat by
    /// staging it into the composer first, so the queue rules, prompt-history
    /// record and "done in Xs" note all ride the regular send path.
    pub fn reprompt(&mut self, tile_key: &str, text: &str, cx: &mut Context<Self>) {
        if text.trim().is_empty() {
            return;
        }
        let mut draft = String::new();
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            draft = std::mem::replace(&mut tile.input, text.to_string());
            tile.reset_history();
        }
        self.send_from_tile(tile_key, cx);
        // what the person was writing is not part of the message sent again
        if !draft.trim().is_empty()
            && let Some(tile) = self.tile_by_key_mut(tile_key)
            && tile.input.is_empty()
        {
            tile.input = draft;
        }
    }

    /// Fork from here: create a NEW session in the same workspace and open it
    /// as a tile whose composer holds the transcript up to and including the
    /// chosen user message (`stop_key`) as a quoted context block. The serve
    /// API has no parts-append endpoint — its only message POST starts a model
    /// turn — so the seed waits in the composer for the user to send manually.
    pub fn fork_from_message(&mut self, tile_key: &str, stop_key: usize, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let Some(session_id) = tile.session_id.clone() else {
            return;
        };
        let stop_text = tile.peek_sent_prompt_key(stop_key);
        if stop_text.trim().is_empty() {
            return;
        }
        let title = derive_title(&stop_text);
        let choice = (
            tile.selected_model.clone(),
            tile.selected_agent.clone(),
            tile.selected_variant.clone(),
            tile.variants.clone(),
        );
        let context = fork_transcript(tile, stop_key, &self.title_for(&session_id));
        let folder = self
            .effective_workspace_path(&session_id)
            .unwrap_or_default();
        let harness = self.session_harness(&session_id);
        if !folder.is_empty()
            && !self
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == folder)
        {
            self.install_workspace(&folder, cx);
        }
        // A draft runs in the selected workspace, so a fork selects its
        // source's: otherwise it would run in whatever folder the sidebar
        // happened to show.
        if !folder.is_empty() {
            self.select_workspace(&folder, cx);
        }
        // A fork is a transcript-seeded draft: the runtime creates the new
        // session when the person sends it, so the GUI never mints a session
        // behind the runtime's ownership.
        let key = {
            let new_tile = self.create_tile(cx);
            let key = new_tile.key.clone();
            if let Some(tile) = self.tile_by_key_mut(&key) {
                tile.harness = harness;
                (
                    tile.selected_model,
                    tile.selected_agent,
                    tile.selected_variant,
                    tile.variants,
                ) = choice;
                tile.title = title;
                tile.input = context;
                tile.auto_title_pending = false;
            }
            key
        };
        self.focus_tile(&key, cx);
        self.persist_tiles();
        self.save_state();
        self.repaint(cx);
    }

    /// Step one variant up or down the tile's list, wrapping.
    ///
    /// `step` is the wheel's direction: a tick forward takes the next tier, a
    /// tick back the previous one. It reads the model's own option list, which
    /// the Variant picker already shows, so a wheel and a click can never land
    /// on different tiers.
    pub fn step_tile_variant(&mut self, tile_key: &str, step: i32, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let next = next_variant(&tile.variants, tile.selected_variant.as_deref(), step);
        let Some(next) = next else {
            return;
        };
        if tile.selected_variant.as_deref() == Some(next.as_str()) {
            return;
        }
        self.cancel_prompt_optimize_for(tile_key);
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_variant = Some(next);
        }
        self.persist_composer_for(Some(tile_key));
        self.repaint(cx);
    }

    /// Step one model up or down the tile's harness catalog, wrapping through
    /// the server default. It reads the picker's own ordered list
    /// ([`Store::model_choices_for`]), so a wheel and a click agree on the
    /// order. A harness with an empty catalog has nothing to step to and is a
    /// no-op (the server default stays selected).
    pub fn step_tile_model(&mut self, tile_key: &str, step: i32, cx: &mut Context<Self>) {
        if step == 0 {
            return;
        }
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let harness = tile.harness.clone();
        let models = self.model_choices_for(&harness);
        let Some(next) = next_model(&models, tile.selected_model.as_deref(), step) else {
            return;
        };
        if tile.selected_model.as_deref() == Some(next.as_str()) {
            return;
        }
        self.set_tile_model(tile_key, Some(next));
        self.repaint(cx);
    }

    /// Step one agent up or down the tile's agent list, wrapping. It reads the
    /// same ordered list the Agent picker renders, so a wheel over the agent
    /// pill and a click in its menu land on the same entries.
    pub fn step_tile_agent(&mut self, tile_key: &str, step: i32, cx: &mut Context<Self>) {
        if !self.has_agents() {
            return;
        }
        let current = self
            .tile_by_key(tile_key)
            .and_then(|t| t.selected_agent.clone())
            .unwrap_or_else(|| DEFAULT_AGENT_ENTRY.to_string());
        let Some(next) = next_agent(&self.agents, Some(&current), step) else {
            return;
        };
        if current == next {
            return;
        }
        self.cancel_prompt_optimize_for(tile_key);
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_agent = Some(next);
        }
        self.persist_composer_for(Some(tile_key));
        self.repaint(cx);
    }
}

/// The agent a wheel step lands on in the picker's own list (the server
/// default sentinel is its first entry). No selection reads as the default
/// entry's slot; a stale name the list no longer carries reads the same.
fn next_agent(agents: &[String], current: Option<&str>, step: i32) -> Option<String> {
    if agents.len() < 2 || step == 0 {
        return None;
    }
    let len = agents.len() as i32;
    let index = current
        .and_then(|name| agents.iter().position(|a| a == name))
        .map(|i| i as i32)
        .unwrap_or(0);
    Some(agents[(((index + step) % len + len) % len) as usize].clone())
}

/// The tier a wheel step lands on: one tier from `current`, wrapping, or
/// `None` when the tile has nothing to step through.
///
/// No selection is "before the first tier", not "on it": stepping forward from
/// there lands on `[0]`, and stepping back on the last one. Otherwise the first
/// tick of a fresh chat would skip a tier. A tier the list no longer carries (a
/// model switch leaves a stale name behind) reads the same as no selection.
fn next_variant(variants: &[String], current: Option<&str>, step: i32) -> Option<String> {
    if variants.len() < 2 || step == 0 {
        return None;
    }
    let len = variants.len() as i32;
    Some(
        match current.and_then(|name| variants.iter().position(|v| v == name)) {
            Some(index) => variants[(((index as i32 + step) % len + len) % len) as usize].clone(),
            None if step > 0 => variants[0].clone(),
            None => variants[len as usize - 1].clone(),
        },
    )
}

/// The model a wheel step lands on: the picker's list is the server default
/// first, then the catalog in picker order. `None` means the catalog is empty
/// and there is nothing to choose; the current value is returned as the
/// `(server default)` sentinel when the step lands back on the default row.
fn next_model(models: &[String], current: Option<&str>, step: i32) -> Option<String> {
    if models.is_empty() || step == 0 {
        return None;
    }
    let len = models.len() as i32 + 1;
    let index = current
        .filter(|model| *model != DEFAULT_MODEL_ENTRY)
        .and_then(|model| models.iter().position(|candidate| candidate == model))
        .map(|position| position as i32 + 1)
        // Server default, or a stale model the catalog no longer lists.
        .unwrap_or(0);
    let next = ((index + step) % len + len) % len;
    Some(if next == 0 {
        DEFAULT_MODEL_ENTRY.to_string()
    } else {
        models[next as usize - 1].clone()
    })
}

/// The seed model for a new chat: the last model used, then the settings
/// default, but only when the chosen harness lists it. The UI remembers one
/// last-used key across harnesses, and a key means nothing to a harness that
/// did not list it. An empty catalog cannot validate, so it keeps the
/// candidate rather than dropping it.
fn seed_model_for_harness(
    last_used: Option<&str>,
    default: Option<&str>,
    infos: &[crate::oc::ModelInfo],
    harness: &HarnessId,
) -> Option<String> {
    let fits = |key: &str| {
        infos.is_empty()
            || infos
                .iter()
                .any(|model| &model.harness == harness && model.key == key)
    };
    last_used
        .filter(|model| fits(model))
        .or_else(|| default.filter(|model| fits(model)))
        .map(str::to_string)
}

/// The tile's pill choices as a session's choice.
///
/// A pill's placeholder row (`(default build)`, `(server default)`,
/// `(default)`) is a sentinel, not a name. Sending one is not harmless: the
/// attached service created the session on `"(default build)"` and then
/// answered `Agent not found`, so a brand-new opencode v2 chat died before a
/// single token streamed.
pub(super) fn attached_choice(tile: &ChatTile) -> crate::harness::ModelChoice {
    crate::harness::ModelChoice {
        model: tile
            .selected_model
            .clone()
            .filter(|model| model != DEFAULT_MODEL_ENTRY),
        agent: tile
            .selected_agent
            .clone()
            .filter(|agent| agent != DEFAULT_AGENT_ENTRY),
        variant: tile
            .selected_variant
            .clone()
            .filter(|variant| variant != DEFAULT_VARIANT_ENTRY),
    }
}

#[cfg(test)]
mod seed_tests {
    use super::{attached_choice, seed_model_for_harness};
    use crate::harness::HarnessId;
    use crate::oc::ModelInfo;
    use crate::store::{ChatTile, DEFAULT_AGENT_ENTRY, DEFAULT_MODEL_ENTRY, DEFAULT_VARIANT_ENTRY};

    fn info(key: &str, harness: HarnessId) -> ModelInfo {
        ModelInfo {
            key: key.into(),
            harness,
            variants: Vec::new(),
            context_limit: 0,
        }
    }

    /// A placeholder pill row must never become a session's model or agent:
    /// the attached service rejects `(default build)` by name and the whole
    /// turn dies before a token streams.
    #[test]
    fn a_placeholder_pill_is_sent_as_no_choice() {
        let mut tile = ChatTile::new("t1".to_string(), None, None, None);
        tile.selected_model = Some(DEFAULT_MODEL_ENTRY.into());
        tile.selected_agent = Some(DEFAULT_AGENT_ENTRY.into());
        tile.selected_variant = Some(DEFAULT_VARIANT_ENTRY.into());
        let choice = attached_choice(&tile);
        assert!(choice.model.is_none() && choice.agent.is_none() && choice.variant.is_none());

        // a real pick still rides
        tile.selected_model = Some("opencode/glm".into());
        tile.selected_agent = Some("build".into());
        let choice = attached_choice(&tile);
        assert_eq!(choice.model.as_deref(), Some("opencode/glm"));
        assert_eq!(choice.agent.as_deref(), Some("build"));
    }

    #[test]
    fn the_last_used_model_only_wins_when_the_new_harness_lists_it() {
        let infos = [
            info("opencode/a", HarnessId::from("opencode")),
            info("opencode-v2/b", HarnessId::from("opencode-v2")),
        ];

        // same harness: the last-used key stays
        assert_eq!(
            seed_model_for_harness(
                Some("opencode/a"),
                Some("opencode/c"),
                &infos,
                &HarnessId::from("opencode")
            )
            .as_deref(),
            Some("opencode/a")
        );
        // switched to opencode-v2: the opencode key is dropped, the v2 default
        // wins
        assert_eq!(
            seed_model_for_harness(
                Some("opencode/a"),
                Some("opencode-v2/b"),
                &infos,
                &HarnessId::from("opencode-v2")
            )
            .as_deref(),
            Some("opencode-v2/b")
        );
        // neither candidate is an opencode-v2 model: the server default is safer
        assert_eq!(
            seed_model_for_harness(
                Some("opencode/a"),
                None,
                &infos,
                &HarnessId::from("opencode-v2")
            ),
            None
        );
        // an empty catalog cannot validate; keep the candidate
        assert_eq!(
            seed_model_for_harness(
                Some("opencode/a"),
                None,
                &[],
                &HarnessId::from("opencode-v2")
            )
            .as_deref(),
            Some("opencode/a")
        );
    }
}

#[cfg(test)]
mod variant_step_tests {
    use super::next_variant;

    fn tiers() -> Vec<String> {
        vec!["low".into(), "medium".into(), "high".into()]
    }

    /// A step moves exactly one tier, in the wheel's direction, and wraps.
    #[test]
    fn a_step_moves_one_tier_and_wraps() {
        let list = tiers();
        // Nothing picked is "before the first tier", not "on it": the first
        // tick forward lands on `[0]` rather than skipping to `[1]`.
        assert_eq!(next_variant(&list, None, 1), Some("low".into()));
        assert_eq!(next_variant(&list, Some("low"), 1), Some("medium".into()));
        assert_eq!(next_variant(&list, Some("medium"), 1), Some("high".into()));
        // …and past the end it wraps rather than sticking.
        assert_eq!(next_variant(&list, Some("high"), 1), Some("low".into()));
        // Back the other way wraps at the front too.
        assert_eq!(next_variant(&list, Some("low"), -1), Some("high".into()));
        assert_eq!(next_variant(&list, Some("high"), -1), Some("medium".into()));
        // A tier the list no longer carries (a model switch leaves one
        // behind) reads as no selection rather than as "the last one".
        assert_eq!(next_variant(&list, Some("gone"), 1), Some("low".into()));
        assert_eq!(next_variant(&list, Some("gone"), -1), Some("high".into()));
    }

    /// One tier is not a list, and a zero step is not a step.
    #[test]
    fn a_step_needs_somewhere_to_go() {
        assert_eq!(next_variant(&["only".into()], Some("only"), 1), None);
        assert_eq!(next_variant(&[], None, 1), None);
        assert_eq!(next_variant(&tiers(), Some("medium"), 0), None);
    }
}

#[cfg(test)]
mod model_step_tests {
    use super::next_model;
    use crate::store::DEFAULT_MODEL_ENTRY;

    fn catalog() -> Vec<String> {
        vec!["p1/a".into(), "p1/b".into(), "p2/c".into()]
    }

    /// A step walks the picker's list, whose first row is the server default.
    #[test]
    fn a_step_walks_the_catalog_with_the_server_default_first() {
        let list = catalog();
        assert_eq!(next_model(&list, None, 1).as_deref(), Some("p1/a"));
        assert_eq!(
            next_model(&list, Some(DEFAULT_MODEL_ENTRY), -1).as_deref(),
            Some("p2/c"),
            "back from the server default wraps to the last catalog row"
        );
        assert_eq!(
            next_model(&list, Some("p2/c"), 1).as_deref(),
            Some(DEFAULT_MODEL_ENTRY)
        );
        assert_eq!(next_model(&list, Some("p1/b"), -1).as_deref(), Some("p1/a"));
        // A stale selection the catalog no longer carries reads as the default.
        assert_eq!(
            next_model(&list, Some("gone/model"), -1).as_deref(),
            Some("p2/c")
        );
        // An empty catalog leaves the server default alone.
        assert_eq!(next_model(&[], Some("p1/a"), 1), None);
    }

    #[test]
    fn an_agent_wheel_step_walks_the_pickers_list_both_ways() {
        let agents: Vec<String> = ["(default build)", "build", "plan", "general"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            super::next_agent(&agents, Some("(default build)"), 1).as_deref(),
            Some("build")
        );
        assert_eq!(
            super::next_agent(&agents, Some("(default build)"), -1).as_deref(),
            Some("general"),
            "wheel back from the default wraps to the last agent"
        );
        assert_eq!(
            super::next_agent(&agents, Some("general"), 1).as_deref(),
            Some("(default build)"),
            "the wheel wraps forward through the default too"
        );
        assert_eq!(super::next_agent(&agents, Some("build"), 0), None);
        assert_eq!(super::next_agent(&agents[..1], None, 1), None);
    }
}
