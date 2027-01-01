use super::*;

impl Store {
    // ---- session list maintenance ----

    pub fn sort_sessions(&mut self) {
        self.sessions.sort_by_key(session_recency);
    }

    /// Adopts a title the server published for a chat: a title-only update
    /// folded into `session.updated`, opencode's session info, or a rename
    /// reply. The title map, the open tile, the sidebar mirror and the
    /// workspace's own section move together, so the header, the row and a
    /// later reopen agree.
    pub(super) fn adopt_session_title(
        &mut self,
        session_id: &str,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        if title.is_empty() {
            return;
        }
        let mut changed = self
            .title_by_session
            .get(session_id)
            .is_none_or(|current| current != title);
        if changed {
            self.title_by_session
                .insert(session_id.to_string(), title.to_string());
        }
        if let Some(tile) = self.tile_for_session_mut(session_id)
            && tile.title != title
        {
            tile.title = title.to_string();
            changed = true;
        }
        for item in self
            .sessions
            .iter_mut()
            .filter(|item| item.id == session_id)
        {
            if item.title != title {
                item.title = title.to_string();
                changed = true;
            }
        }
        if self
            .running_agents
            .iter()
            .any(|running| running.session_id == session_id)
        {
            // a subagent's Agents row carries its title through `run_title`;
            // rebuilding the rows is what moves it
            changed = true;
        }
        let path = self.workspace_by_session.get(session_id).cloned();
        if let Some(path) = path.as_deref()
            && let Some(ws) = self.workspace_by_path_mut(path)
        {
            for chat in ws.chats.iter_mut().filter(|chat| chat.id == session_id) {
                if chat.title != title {
                    chat.title = title.to_string();
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        // a subagent's Agents row carries its title; a rename of the child
        // must reach the parent's flyout
        if self.subagent_by_session.contains_key(session_id) {
            self.sync_run_rows();
            self.refresh_tile_agents();
        }
        let selected = path
            .as_deref()
            .is_some_and(|path| self.selected_workspace.as_deref() == Some(path));
        if selected {
            // the section and the sidebar mirror share one source; this
            // also repaints the chrome and every tile
            self.sync_workspace_chats(cx);
        } else {
            self.repaint(cx);
        }
    }

    pub(super) fn sync_workspace_chats(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected_workspace.clone() else {
            return;
        };
        let chats = self.sessions.clone();
        if let Some(ws) = self.workspace_by_path_mut(&path) {
            ws.chats = chats;
        }
        self.update_sidebar_selection();
        self.repaint(cx);
    }

    pub fn update_sidebar_selection(&mut self) {
        let selected_path = self.selected_workspace.clone();
        let focused_session = self
            .focused_tile
            .as_deref()
            .and_then(|key| self.tile_by_key(key))
            .and_then(|t| t.session_id.clone());
        for ws in &mut self.workspaces {
            ws.is_selected = Some(ws.folder_path()) == selected_path.as_deref();
            for chat in &mut ws.chats {
                chat.is_selected = focused_session.as_deref() == Some(chat.id.as_str());
            }
        }
    }

    /// The star of the station repos list, over workspaces only: chats are
    /// kept by pins. Favorites persist in `ui.json` and sort to the top of the
    /// workspace list.
    pub fn toggle_workspace_favorite(&mut self, path: &str, cx: &mut Context<Self>) {
        let is_favorite = !self.ui.favorites.contains_key(path);
        if is_favorite {
            self.ui.favorites.insert(path.to_string(), true);
        } else {
            self.ui.favorites.remove(path);
        }
        for ws in &mut self.workspaces {
            if ws.folder_path() == path {
                ws.is_favorite = is_favorite;
            }
        }
        // both lists sort favorites to the top: the serialized mirror for the
        // next launch, the runtime items for this session's sidebar
        sort_workspaces(&mut self.ui.workspaces, &self.ui.favorites);
        self.workspaces
            .sort_by_key(|w| workspace_order_key(w.folder_path(), &self.ui.favorites));
        self.save_state();
        self.repaint(cx);
    }

    pub fn toggle_pin(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let is_pinned = !self.ui.pins.contains_key(session_id);
        if is_pinned {
            self.ui.pins.insert(session_id.to_string(), true);
        } else {
            self.ui.pins.remove(session_id);
        }
        if let Some(item) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            item.is_pinned = is_pinned;
        }
        for ws in &mut self.workspaces {
            if let Some(chat) = ws.chats.iter_mut().find(|c| c.id == session_id) {
                chat.is_pinned = is_pinned;
            }
        }
        self.save_state();
        self.sort_sessions();
        self.sync_workspace_chats(cx);
        self.repaint(cx);
    }

    pub fn begin_rename(&mut self, session_id: &str, cx: &mut Context<Self>) {
        for ws in &mut self.workspaces {
            if let Some(chat) = ws.chats.iter_mut().find(|c| c.id == session_id) {
                chat.draft_title = chat.title.clone();
                chat.is_editing = true;
            }
        }
        let _ = cx;
    }

    /// Escape in the rename field: the title stays as it was.
    pub fn cancel_rename(&mut self, session_id: &str, cx: &mut Context<Self>) {
        for ws in &mut self.workspaces {
            if let Some(chat) = ws.chats.iter_mut().find(|c| c.id == session_id) {
                chat.is_editing = false;
                chat.draft_title.clear();
            }
        }
        self.repaint(cx);
    }

    /// The rename field's current text, applied before commit.
    pub fn set_rename_draft(&mut self, session_id: &str, text: String) {
        for ws in &mut self.workspaces {
            if let Some(chat) = ws.chats.iter_mut().find(|c| c.id == session_id) {
                chat.draft_title = text.clone();
            }
        }
    }

    pub fn commit_rename(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let draft = self
            .workspaces
            .iter()
            .flat_map(|w| w.chats.iter())
            .find(|c| c.id == session_id)
            .map(|c| {
                (
                    c.draft_title.trim().to_string(),
                    c.title.clone(),
                    c.is_editing,
                )
            });
        let Some((title, current, editing)) = draft else {
            return;
        };
        // Enter commits and also blurs the field: the blur that follows must
        // not send a second rename for the already-closed edit
        if !editing {
            return;
        }
        for ws in &mut self.workspaces {
            if let Some(chat) = ws.chats.iter_mut().find(|c| c.id == session_id) {
                chat.is_editing = false;
            }
        }
        if title.is_empty() || title == current {
            return;
        }
        let harness = self.session_harness(session_id);
        let Some(sender) = self.client.clone() else {
            return;
        };
        let workspace = self.workspace_by_session.get(session_id).cloned();
        let mut params = serde_json::json!({
            "harness": harness.as_str(),
            "session": session_id,
            "title": title,
        });
        if let Some(workspace) = workspace {
            params["workspace"] = serde_json::json!(workspace);
        }
        let tx = self.runtime_tx.clone();
        let session = session_id.to_string();
        let new_title = title.clone();
        Self::spawn_call(
            sender,
            tx,
            RuntimeCall::Rename {
                session_id: session,
                title: new_title,
            },
            move |sender| sender.harness_call("rename", params).recv_blocking(),
        );
        self.repaint(cx);
    }

    pub fn delete_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.is_busy(session_id) {
            self.announce("Stop the running turn before deleting this chat.", true, cx);
            return;
        }
        let harness = self.session_harness(session_id);
        let Some(sender) = self.client.clone() else {
            self.runtime_fail("delete requires an attached runtime".to_string(), cx);
            return;
        };
        let tx = self.runtime_tx.clone();
        let mut params = serde_json::json!({
            "harness": harness.as_str(),
            "session": session_id,
        });
        if let Some(workspace) = self.workspace_by_session.get(session_id) {
            params["workspace"] = serde_json::json!(workspace);
        }
        let id = session_id.to_string();
        let _ = std::thread::Builder::new()
            .name("runtime-delete".into())
            .spawn(move || {
                let result = sender.harness_call("delete", params).recv_blocking();
                let _ = tx.send_blocking(RuntimeOutcome::Deleted {
                    session_id: id,
                    result,
                });
            });
        // the server's delete answer settles the row or surfaces the failure
        // through the runtime outcome lane
    }

    pub(super) fn forget_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(tile_key) = self.tile_by_session.get(id).cloned() {
            self.detach_tile(&tile_key, cx);
        }
        self.turn_start_by_session.remove(id);
        self.user_stopped_by_session.remove(id);
        self.quiet_stop_by_session.remove(id);
        self.stopped_note_by_session.remove(id);
        self.workspace_by_session.remove(id);
        // a deleted parent takes its Agents section with it; a deleted child
        // leaves its parent's list
        self.subagent_chats.remove(id);
        for children in self.subagent_chats.values_mut() {
            children.retain(|child| child.session_id != id);
        }
        self.subagent_by_session.remove(id);
        self.running_by_session.remove(id);
        self.end_running(id);
        self.sync_run_rows();
        self.refresh_tile_agents();
        self.ui.harness_by_session.remove(id);
        self.ui.composer_by_session.remove(id);
        for ws in &mut self.ui.workspaces {
            ws.sessions.retain(|s| s != id);
        }
        for ws in &mut self.workspaces {
            // the runtime list too, or the next save_state resurrects the id
            ws.state.sessions.retain(|s| s != id);
            ws.chats.retain(|c| c.id != id);
        }
        self.title_by_session.remove(id);
        self.unrestored_sessions.remove(id);
        self.sessions.retain(|s| s.id != id);
        self.ui.pins.remove(id);
        self.drop_queue(&[id.to_string()]);
        self.drop_pending(&[id.to_string()]);
        self.drop_retries(&[id.to_string()]);
        // no sync_workspace_chats here: it overwrites the selected workspace's
        // section with the (often stale) self.sessions mirror, wiping every
        // chat that never made it into the mirror — the retains above already
        // updated the sections
        self.update_sidebar_selection();
        self.repaint(cx);
    }

    // ---- restore ----

    /// The restore banner's explicit action: reopens every chat the last
    /// session left tiled and only then drops leftover untouched drafts.
    pub fn restore_previous_session(&mut self, cx: &mut Context<Self>) {
        self.restore_accepted = true;
        self.restore_open_sessions(cx);
        self.prune_untouched_drafts(cx);
        self.repaint(cx);
    }

    /// The strip asks for as long as chats of the last launch wait for an
    /// answer and the runtime still knows them.
    pub(super) fn refresh_restore_prompt(&mut self) {
        let waiting = self
            .unrestored_sessions
            .iter()
            .filter(|id| {
                self.subagent_by_session.contains_key(*id)
                    || self
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.state.sessions.contains(*id))
            })
            .count();
        self.show_restore_prompt = waiting > 0 && !self.restore_accepted;
        self.restore_prompt_text = if waiting == 1 {
            "1 chat was open last time".into()
        } else {
            format!("{waiting} chats were open last time")
        };
    }

    /// A runtime status refresh reopens chats this window had open and lost
    /// (a restarted host), never the last launch's before the person asked for
    /// them, and never prunes drafts: a chat the person just opened with `+` is not
    /// an artifact of the restore and must survive every snapshot push.
    pub(super) fn reconcile_open_sessions(&mut self, cx: &mut Context<Self>) {
        self.restore_open_sessions(cx);
        self.repaint(cx);
    }

    fn restore_open_sessions(&mut self, cx: &mut Context<Self>) {
        self.refresh_restore_prompt();
        let wanted_by_ws: Vec<(String, Vec<String>)> = self
            .workspaces
            .iter()
            .map(|w| {
                // only what is still to open: a chat already on screen must
                // not unfold a section the person folded
                let missing: Vec<String> = w
                    .state
                    .open_sessions
                    .iter()
                    .filter(|id| !self.tile_by_session.contains_key(*id))
                    .filter(|id| !self.runtime_opening_sessions.contains(*id))
                    .filter(|id| self.restore_accepted || !self.unrestored_sessions.contains(*id))
                    .filter(|id| {
                        w.state.sessions.contains(id) || self.subagent_by_session.contains_key(*id)
                    })
                    .cloned()
                    .collect();
                (w.folder_path().to_string(), missing)
            })
            .filter(|(_, missing)| !missing.is_empty())
            .collect();
        for (path, wanted) in wanted_by_ws {
            if let Some(ws) = self.workspace_by_path_mut(&path) {
                ws.set_expanded(true); // restored chats belong in a visible sidebar section
            }
            self.restore_open_tiles(&path, wanted, cx);
        }
    }

    pub fn dismiss_restore_prompt(&mut self, cx: &mut Context<Self>) {
        for ws in &mut self.workspaces {
            ws.state
                .open_sessions
                .retain(|id| !self.unrestored_sessions.contains(id));
        }
        self.unrestored_sessions.clear();
        self.refresh_restore_prompt();
        self.save_state();
        let _ = cx;
    }

    /// Refills the grid from a workspace's saved open chats; sessions already tiled are skipped.
    pub(super) fn restore_open_tiles(
        &mut self,
        ws_key: &str,
        wanted: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        for id in wanted {
            let known = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == ws_key)
                .map(|w| w.state.sessions.contains(&id))
                .unwrap_or(false)
                || self.subagent_by_session.contains_key(&id);
            if known && !self.tile_by_session.contains_key(&id) {
                self.runtime_open_session(&id, cx);
            }
        }
    }
}
