use super::*;

impl Store {
    // ---- session list maintenance ----

    /// Reads an attached adapter's own chat list and files it under the
    /// workspace folders it names.
    ///
    /// An attached adapter (opencode v2) is one app-wide service with no
    /// per-workspace child, so none of the events that pull a workspace
    /// server's list ever fire for it: without this read the sections only
    /// fill from live `session.created` events, and every chat that existed
    /// before this launch stays invisible. The adapter lives in the store, not
    /// on the net thread, which is why the read happens here — one call per
    /// attach or section open, the way the catalog is read.
    ///
    /// `folder` narrows the refresh to one workspace's section; None seeds
    /// every workspace at once.
    pub fn refresh_attached_session_lists(&mut self, folder: Option<&str>, cx: &mut Context<Self>) {
        if self.runtime_mode {
            return;
        }
        let harnesses: Vec<HarnessId> = self
            .attached
            .keys()
            .filter(|id| crate::harness::attached(id))
            .cloned()
            .collect();
        for harness in harnesses {
            let Some(mut adapter) = self.attached.remove(&harness) else {
                continue;
            };
            let listed = adapter.sessions();
            self.attached.insert(harness.clone(), adapter);
            let summaries = match listed {
                Ok(summaries) => summaries,
                Err(err) => {
                    tracing::debug!("{harness} session list failed: {err}");
                    continue;
                }
            };
            let rows: Vec<(String, crate::oc::SessionInfo)> = summaries
                .into_iter()
                .filter_map(|summary| {
                    let directory = summary.directory.as_ref()?.to_string_lossy().to_string();
                    Some((directory, crate::harness::bridge::session_info(summary)))
                })
                .collect();
            if rows.is_empty() {
                continue;
            }
            let folders: Vec<String> = match folder {
                Some(folder) => vec![folder.to_string()],
                None => self
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.folder_path().to_string())
                    .collect(),
            };
            for folder in folders {
                let ours: Vec<crate::oc::SessionInfo> = rows
                    .iter()
                    .filter(|(directory, _)| directory == &folder)
                    .map(|(_, info)| info.clone())
                    .collect();
                if ours.is_empty() {
                    continue;
                }
                self.apply_session_list(&folder, ours, &harness, cx);
            }
        }
    }

    /// Boots every enabled attached adapter so its chats can be listed.
    ///
    /// The section asks for a folder's chats the moment it opens, but an
    /// attached service has to be discovered first; without this the first
    /// ask finds no adapter and nothing retries until someone opens a chat on
    /// it. The ready answer seeds every workspace again
    /// ([`Store::refresh_attached_session_lists`]), so a service that is still
    /// starting loses nothing.
    pub fn warm_attached_harnesses(&mut self, cx: &mut Context<Self>) {
        if self.runtime_mode {
            return;
        }
        let enabled: Vec<HarnessId> = crate::harness::registry()
            .iter()
            .filter(|descriptor| crate::harness::attached(&descriptor.id))
            .map(|descriptor| descriptor.id.clone())
            .filter(|id| self.settings.harness_enabled(id.as_str()))
            .collect();
        for harness in enabled {
            self.ensure_attached(&harness, cx);
        }
    }

    pub(super) fn apply_session_list(
        &mut self,
        ws_key: &str,
        sessions: Vec<SessionInfo>,
        owner: &HarnessId,
        cx: &mut Context<Self>,
    ) {
        // a deleted chat can still ride a server list (the shared server archives
        // per process); never let one back into a workspace after a restart
        let sessions: Vec<SessionInfo> = sessions
            .into_iter()
            .filter(|s| !self.deleted_sessions.contains(&s.id))
            .collect();
        // A subagent chat is not a top-level chat: file it under its parent for
        // its Agents section (the only place it stays reachable) and keep it
        // out of every sidebar list below. dsh's own web client draws the same
        // line, and opencode's CLI lists top-level sessions only.
        self.note_subagent_chats(ws_key, &sessions);
        // every row this list carries belongs to the adapter that answered:
        // without the tag the store guesses the workspace's harness, so a chat
        // from an app-wide adapter (dsh, opencode v2) reopens through the
        // wrong client and the lists fight over which of them own it
        for s in &sessions {
            self.ui
                .harness_by_session
                .insert(s.id.clone(), owner.clone());
        }
        // A row the harness marks `origin: subagent` is a child even when its
        // parent link is missing: the sidebar must not grow a chat row for a
        // run, and the only place such a row stays reachable is the tree.
        let children: HashSet<String> = sessions
            .iter()
            .filter(|s| {
                s.parent_id.is_some() || s.origin == Some(crate::oc::SessionOrigin::Subagent)
            })
            .map(|s| s.id.clone())
            .collect();
        if !children.is_empty() {
            // an earlier build listed children as chats: drop those persisted
            // rows without closing a tile a person may have opened from the
            // parent's Agents section
            for ws in &mut self.workspaces {
                ws.chats.retain(|chat| !children.contains(&chat.id));
            }
            self.sessions.retain(|item| !children.contains(&item.id));
            if let Some(ws) = self.workspace_by_path_mut(ws_key) {
                ws.state.sessions.retain(|id| !children.contains(id));
            }
        }
        // keep the subagent→parent map warm from the listing too, and seed the
        // running set from each row's own flag: a child created and finished
        // inside one parent turn would otherwise never be seen
        for s in &sessions {
            if !children.contains(&s.id) {
                continue;
            }
            self.track_session_info(
                Some(&s.id),
                s.parent_id.as_deref(),
                None,
                (s.origin == Some(crate::oc::SessionOrigin::Subagent)).then_some("subagent"),
            );
        }
        // A row's own flag seeds the tree: a child created and finished inside
        // one parent turn never emits a flip this app could see. The same flag
        // must also CLEAR the set — the list is the authority, and seeding only
        // additions meant a turn that finished while the stream was down (no
        // `session.idle` reached the store) stayed "Running" forever: the chat
        // spun, every send was queued against an idle that never came, and only
        // a restart cleared it.
        for s in &sessions {
            // a row whose turn this store started after the list was asked for
            // is newer than the list; it must not be cancelled by a stale read
            if self.turn_start_by_session.contains_key(&s.id) {
                continue;
            }
            self.set_running(Some(&s.id), s.running);
        }
        self.sync_run_rows();
        self.refresh_tile_agents();
        let sessions: Vec<SessionInfo> = sessions
            .into_iter()
            .filter(|s| !children.contains(&s.id))
            .collect();
        // An app-wide server (dsh, opencode v2) is not per workspace: its list
        // reveals the chats this folder has not seen yet by their own cwd
        let app_wide = crate::harness::shared_server(owner) || crate::harness::attached(owner);
        if app_wide {
            let unknown: Vec<SessionInfo> = {
                let known = self
                    .workspaces
                    .iter()
                    .find(|w| w.folder_path() == ws_key)
                    .map(|w| w.state.sessions.clone())
                    .unwrap_or_default();
                sessions
                    .iter()
                    // a background run's chat is revealed by cwd here — it
                    // must stay hidden until its run retires it
                    .filter(|s| !known.contains(&s.id) && !self.hidden_sessions.contains(&s.id))
                    .cloned()
                    .collect()
            };
            if !unknown.is_empty() {
                if let Some(ws) = self.workspace_by_path_mut(ws_key) {
                    for s in &unknown {
                        ws.state.sessions.insert(0, s.id.clone());
                    }
                }
                for s in &unknown {
                    self.workspace_by_session
                        .insert(s.id.clone(), ws_key.to_string());
                    self.title_by_session.insert(s.id.clone(), s.title.clone());
                }
            }
        }
        if self.selected_workspace.as_deref() != Some(ws_key) {
            // a background chat load for another workspace: fill its sidebar section
            let known: HashSet<String> = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == ws_key)
                .map(|w| w.state.sessions.iter().cloned().collect())
                .unwrap_or_default();
            // the selected branch fills the title map below; this branch must
            // too, or a chat clicked out of this section opens as "agent ses_xx"
            for s in sessions.iter().filter(|s| known.contains(&s.id)) {
                self.title_by_session.insert(s.id.clone(), s.title.clone());
                if let Some(tile) = self.tile_for_session_mut(&s.id) {
                    tile.title = s.title.clone();
                }
            }
            // the run rows are derived from the maps, so a title that just
            // landed in one of them reaches the panel by rebuilding them
            self.sync_run_rows();
            let pins = &self.ui.pins;
            let mut chats: Vec<SessionItem> = sessions
                .iter()
                .filter(|s| known.contains(&s.id))
                .map(|s| SessionItem {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    updated_ms: s.updated_ms,
                    created_ms: s.created_ms,
                    is_pinned: pins.contains_key(&s.id),
                    is_selected: false,
                    is_running: self.running_by_session.contains(&s.id),
                    is_editing: false,
                    draft_title: String::new(),
                })
                .collect();
            chats.sort_by_key(session_recency);
            // this server's list knows nothing about the other harness's chats
            // the section already shows — keep those instead of flip-flopping
            let keep: Vec<SessionItem> = {
                let existing = self
                    .workspaces
                    .iter()
                    .find(|w| w.folder_path() == ws_key)
                    .map(|w| w.chats.clone())
                    .unwrap_or_default();
                existing
                    .into_iter()
                    .filter(|chat| self.session_harness(&chat.id) != *owner)
                    .filter(|chat| !self.is_subagent_chat(&chat.id))
                    .collect()
            };
            for chat in keep {
                if !chats.iter().any(|c| c.id == chat.id) {
                    chats.push(chat);
                }
            }
            chats.sort_by_key(session_recency);
            if let Some(ws) = self.workspace_by_path_mut(ws_key) {
                ws.chats = chats;
            }
            self.repaint(cx);
            return;
        }
        let Some(state) = self
            .workspaces
            .iter()
            .find(|w| w.folder_path() == ws_key)
            .map(|w| w.state.clone())
        else {
            return;
        };
        let pins = self.ui.pins.clone();
        let mut mine: Vec<SessionInfo> = sessions
            .into_iter()
            .filter(|s| state.sessions.contains(&s.id))
            .collect();
        mine.sort_by_key(|s| {
            std::cmp::Reverse((pins.contains_key(&s.id), s.updated_ms, s.created_ms))
        });
        let alive: HashSet<String> = mine.iter().map(|s| s.id.clone()).collect();
        // drop chats that no longer exist on the server — only the ones this
        // list's server owns (another harness's list knows nothing about them)
        let gone: Vec<String> = state
            .sessions
            .iter()
            .filter(|id| self.session_harness(id) == *owner && !alive.contains(*id))
            .cloned()
            .collect();
        if !gone.is_empty() {
            if let Some(ws) = self.workspace_by_path_mut(ws_key) {
                // remove only this list's own missing ids: the workspace keeps
                // both harnesses' chats, and the other harness's list is the
                // only one that can report its ids gone
                ws.state.sessions.retain(|id| !gone.contains(id));
            }
            for id in &gone {
                self.workspace_by_session.remove(id);
                self.title_by_session.remove(id);
                let tile_key = self.tile_by_session.get(id).cloned();
                if let Some(tile_key) = tile_key {
                    self.detach_tile(&tile_key, cx);
                }
            }
            self.drop_queue(&gone);
            self.drop_pending(&gone);
        }
        // this server's list knows nothing about the other harness's chats the
        // sidebar already shows — keep those instead of flip-flopping the
        // section between servers on every list refresh. The section (ws.chats)
        // is the keep source, not the selected mirror: the mirror only fills
        // from list replies, so a bare opencode list on a dsh-heavy workspace
        // would otherwise wipe the section
        let mut items: Vec<SessionItem> = mine
            .iter()
            .map(|s| SessionItem {
                id: s.id.clone(),
                title: s.title.clone(),
                updated_ms: s.updated_ms,
                created_ms: s.created_ms,
                is_pinned: self.ui.pins.contains_key(&s.id),
                is_selected: false,
                is_running: self.running_by_session.contains(&s.id),
                is_editing: false,
                draft_title: String::new(),
            })
            .collect();
        let keep: Vec<SessionItem> = {
            let existing = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == ws_key)
                .map(|w| w.chats.clone())
                .unwrap_or_default();
            existing
                .into_iter()
                .filter(|item| self.session_harness(&item.id) != *owner)
                .filter(|item| !self.is_subagent_chat(&item.id))
                .collect()
        };
        for item in keep {
            if !items.iter().any(|c| c.id == item.id) {
                items.push(item);
            }
        }
        items.sort_by_key(session_recency);
        // the list carries the server's latest title; a tile that missed a
        // live `session/title` (or predates this list) catches up even when
        // the sidebar row itself did not move
        let mut tiles_moved = false;
        for s in &mine {
            self.title_by_session.insert(s.id.clone(), s.title.clone());
            if let Some(tile) = self.tile_for_session_mut(&s.id)
                && tile.title != s.title
            {
                tile.title = s.title.clone();
                tiles_moved = true;
            }
        }
        // an idle fires at the end of every turn; when nothing visible changed,
        // skip the full rebuild + disk save (the common case while chatting)
        let unchanged = !tiles_moved
            && self.sessions.len() == items.len()
            && self.sessions.iter().zip(items.iter()).all(|(cur, s)| {
                cur.id == s.id
                    && cur.title == s.title
                    && cur.updated_ms == s.updated_ms
                    && cur.is_pinned == s.is_pinned
                    && cur.is_running == s.is_running
            });
        if unchanged {
            return;
        }
        self.sessions = items;
        self.sync_run_rows();
        self.update_sidebar_selection();
        self.sync_workspace_chats(cx);
        self.save_state();
        self.repaint(cx);
    }

    /// Files every subagent session a listing named under its parent, newest
    /// first, so the parent's Agents section can reopen a finished child even
    /// though the sidebar lists top-level chats only.
    fn note_subagent_chats(&mut self, ws_key: &str, sessions: &[SessionInfo]) {
        for session in sessions {
            let Some(parent_id) = &session.parent_id else {
                continue;
            };
            // a child never gets a sidebar row; its tile and its Agents row
            // read the title from this map. The workspace mapping lets a child
            // tab persist across launches and route back to its parent's server.
            self.title_by_session
                .insert(session.id.clone(), session.title.clone());
            self.workspace_by_session
                .entry(session.id.clone())
                .or_insert_with(|| ws_key.to_string());
            let entry = SubagentChat {
                session_id: session.id.clone(),
                parent_session_id: parent_id.clone(),
                updated_ms: session.updated_ms,
            };
            let children = self.subagent_chats.entry(parent_id.clone()).or_default();
            match children
                .iter_mut()
                .find(|child| child.session_id == session.id)
            {
                Some(child) => *child = entry,
                None => children.push(entry),
            }
            children.sort_by_key(|child| std::cmp::Reverse(child.updated_ms));
        }
    }

    /// Whether a session is a subagent child rather than a top-level chat. Both
    /// maps answer: the parent link outlives a stopped workspace runtime, and
    /// the listed children carry chats whose mapping an earlier stop dropped.
    fn is_subagent_chat(&self, session_id: &str) -> bool {
        self.subagent_by_session.contains_key(session_id)
            || self
                .subagent_chats
                .values()
                .any(|children| children.iter().any(|child| child.session_id == session_id))
    }

    pub fn sort_sessions(&mut self) {
        self.sessions.sort_by_key(session_recency);
    }

    /// Adopts a title the server published for a chat: a dsh `session/title`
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
        let Some(ws_key) = self.net_key_for_session(session_id) else {
            return;
        };
        self.net.send(NetCommand::Request {
            ws_key,
            request: ApiRequest::RenameSession {
                session_id: session_id.to_string(),
                title,
            },
        });
        self.repaint(cx);
    }

    pub fn delete_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.is_busy(session_id) {
            self.announce("Stop the running turn before deleting this chat.", true, cx);
            return;
        }
        if self.runtime_mode {
            let harness = self.session_harness(session_id);
            let Some(sender) = self.client.clone() else {
                self.runtime_fail("delete requires an attached runtime".to_string(), cx);
                return;
            };
            let tx = self.runtime_tx.clone();
            let params = serde_json::json!({
                "harness": harness.as_str(),
                "session": session_id,
                "workspace": self.workspace_by_session.get(session_id),
            });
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
            return;
        }
        // Delete absorbs the old Remove row: the chat leaves the sidebar at
        // once (the local unlink Remove did) and the server is asked to delete
        // the session behind it. Waiting for the round-trip kept a stale row on
        // a server that had already gone away, so the list update comes first.
        let ws_key = self.net_key_for_session(session_id);
        if let Some(ws_key) = ws_key {
            self.net.send(NetCommand::Request {
                ws_key,
                request: ApiRequest::DeleteSession {
                    session_id: session_id.to_string(),
                },
            });
        }
        self.forget_session(session_id, cx);
        self.save_state();
        self.repaint(cx);
    }

    pub(super) fn forget_session(&mut self, id: &str, cx: &mut Context<Self>) {
        // a dsh follow stream keeps folded state for the chat; the net thread
        // drops it (a no-op for opencode) so deleting chats frees memory
        self.net.send(NetCommand::ForgetSession {
            session_id: id.to_string(),
        });
        if let Some(tile_key) = self.tile_by_session.get(id).cloned() {
            self.detach_tile(&tile_key, cx);
        }
        self.turn_start_by_session.remove(id);
        self.user_stopped_by_session.remove(id);
        self.workspace_by_session.remove(id);
        self.hidden_sessions.remove(id);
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
        // dsh's `session/list` keeps naming archived chats after a restart;
        // remembering the id here is what keeps a deleted chat deleted
        self.deleted_sessions.insert(id.to_string());
        self.ui.harness_by_session.remove(id);
        for ws in &mut self.ui.workspaces {
            ws.sessions.retain(|s| s != id);
        }
        for ws in &mut self.workspaces {
            // the runtime list too, or the next save_state resurrects the id
            ws.state.sessions.retain(|s| s != id);
            ws.chats.retain(|c| c.id != id);
        }
        self.title_by_session.remove(id);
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

    /// Reopens every chat the last session left tiled, starting each involved workspace's server.
    pub fn restore_previous_session(&mut self, cx: &mut Context<Self>) {
        self.show_restore_prompt = false;
        let wanted_by_ws: Vec<(String, Vec<String>)> = self
            .workspaces
            .iter()
            .filter(|w| !w.state.open_sessions.is_empty())
            .map(|w| (w.folder_path().to_string(), w.state.open_sessions.clone()))
            .collect();
        for (path, wanted) in wanted_by_ws {
            if let Some(ws) = self.workspace_by_path_mut(&path) {
                ws.set_expanded(true); // restored chats belong in a visible sidebar section
            }
            if self.runtime_mode || self.runtimes.contains_key(&path) {
                self.restore_open_tiles(&path, wanted, cx);
            } else {
                self.start_workspace(&path, cx);
                // the restore completes when ServerStarted arrives; stash the wanted list
                self.pending_restores.push((path.clone(), wanted));
            }
        }
        self.repaint(cx);
    }

    pub fn dismiss_restore_prompt(&mut self, cx: &mut Context<Self>) {
        self.show_restore_prompt = false;
        for ws in &mut self.workspaces {
            ws.state.open_sessions.clear();
        }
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
        // tiles are (re)opening: the restore banner has served its purpose
        self.show_restore_prompt = false;
        let mut added = 0;
        for id in wanted {
            if self.runtime_mode {
                let known = self
                    .workspaces
                    .iter()
                    .find(|w| w.folder_path() == ws_key)
                    .map(|w| w.state.sessions.contains(&id))
                    .unwrap_or(false)
                    || self.subagent_by_session.contains_key(&id);
                if known && !self.tile_by_session.contains_key(&id) {
                    self.runtime_open_session(&id, cx);
                    added += 1;
                }
                continue;
            }
            let known = self
                .workspaces
                .iter()
                .find(|w| w.folder_path() == ws_key)
                .map(|w| w.state.sessions.contains(&id))
                .unwrap_or(false)
                // a restored subagent tab has no sidebar row; its parent link
                // is the whole of what makes it known
                || self.subagent_by_session.contains_key(&id);
            if !known || self.tile_by_session.contains_key(&id) {
                continue;
            }
            let route = self
                .net_key_for_session(&id)
                .unwrap_or_else(|| ws_key.to_string());
            if self.session_is_attached(&id) {
                // attached chats have no net route; their adapter reads them
                self.open_attached_session(&id, cx);
            } else if self.is_shared_key(&route) && !self.runtimes.contains_key(&route) {
                self.ensure_shared_server(cx);
                self.pending_opens.push((route, id.clone()));
            } else {
                self.net.send(NetCommand::Request {
                    ws_key: route,
                    request: ApiRequest::GetMessages {
                        session_id: id.clone(),
                    },
                });
            }
            added += 1;
        }
        if added == 0 {
            self.prune_untouched_drafts(cx);
        }
        self.repaint(cx);
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::super::test_support::HomeGuard;
    use crate::store::Store;
    use crate::store::test_support::lock_home;

    /// A turn that finished while the event stream was down never delivers its
    /// `session.idle`, so the running set has to be reconciled from the list's
    /// own flag. Seeding only additions left such a chat "Running" forever:
    /// it spun, and every send was queued against an idle that never came.
    #[gpui_kit::gpui::test]
    fn a_list_row_that_is_not_running_clears_a_stuck_run(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            // a turn the stream reported as started…
            store.set_running(Some("session-stuck"), true);
            assert!(store.is_busy("session-stuck"));

            // …whose row now says it is done (the idle was never delivered)
            let idle = crate::oc::SessionInfo {
                id: "session-stuck".into(),
                title: "Stuck".into(),
                updated_ms: 0,
                created_ms: 0,
                parent_id: None,
                running: false,
                origin: None,
            };
            store.apply_session_list(
                &folder,
                vec![idle],
                &crate::harness::workspace_harness().unwrap_or_default(),
                cx,
            );
            assert!(
                !store.is_busy("session-stuck"),
                "the list is the authority: a row that is not running clears the set"
            );

            // the running direction still seeds from the list, so a child that
            // starts and finishes inside one parent turn is still seen
            let busy = crate::oc::SessionInfo {
                id: "session-busy".into(),
                title: "Busy".into(),
                updated_ms: 0,
                created_ms: 0,
                parent_id: None,
                running: true,
                origin: None,
            };
            store.apply_session_list(
                &folder,
                vec![busy],
                &crate::harness::workspace_harness().unwrap_or_default(),
                cx,
            );
            assert!(store.is_busy("session-busy"));
        });
    }

    /// An attached adapter (opencode v2) is one app-wide service: its list
    /// carries a folder's chats but must never prune the ones dsh's own list
    /// put in the same section, and each chat has to keep the harness that
    /// listed it — that tag is what a reopen uses to pick the client.
    #[gpui_kit::gpui::test]
    fn an_attached_list_fills_its_section_beside_the_shared_one(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();

        let store = cx.update(Store::for_probe);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
        });
        let row = |id: &str, title: &str| crate::oc::SessionInfo {
            id: id.into(),
            title: title.into(),
            updated_ms: 2,
            created_ms: 1,
            parent_id: None,
            running: false,
            origin: None,
        };
        let shared = crate::harness::shared_server_id().expect("a shared harness");
        let attached = crate::harness::attached_id().expect("an attached harness");

        // the attached service's list lands first: the section learns the chat
        store.update(cx, |store, cx| {
            store.apply_session_list(&folder, vec![row("ses_v2", "v2 chat")], &attached, cx);
        });
        store.read_with(cx, |store, _| {
            let ws = store
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == folder)
                .expect("workspace");
            assert_eq!(ws.state.sessions, vec!["ses_v2".to_string()]);
            assert_eq!(store.session_harness("ses_v2"), attached);
        });

        // dsh's list for the same folder knows nothing about it, and must keep
        // it: the section holds both servers' chats
        store.update(cx, |store, cx| {
            store.apply_session_list(&folder, vec![row("ses_dsh", "dsh chat")], &shared, cx);
        });
        store.read_with(cx, |store, _| {
            let ws = store
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == folder)
                .expect("workspace");
            assert!(
                ws.state.sessions.iter().any(|id| id == "ses_v2"),
                "the attached chat survives another harness's list"
            );
            assert!(ws.state.sessions.iter().any(|id| id == "ses_dsh"));
            assert_eq!(store.session_harness("ses_v2"), attached);
            assert_eq!(store.session_harness("ses_dsh"), shared);
            let ids: Vec<&str> = ws.chats.iter().map(|chat| chat.id.as_str()).collect();
            assert!(ids.contains(&"ses_v2") && ids.contains(&"ses_dsh"));
        });

        // an attached chat that the service no longer has is the one its own
        // list may drop; the dsh chat stays
        store.update(cx, |store, cx| {
            store.apply_session_list(&folder, Vec::new(), &attached, cx);
        });
        store.read_with(cx, |store, _| {
            let ws = store
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == folder)
                .expect("workspace");
            assert!(!ws.state.sessions.iter().any(|id| id == "ses_v2"));
            assert!(ws.state.sessions.iter().any(|id| id == "ses_dsh"));
        });
    }
}
