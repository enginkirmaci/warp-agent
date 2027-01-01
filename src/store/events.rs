use super::*;

impl Store {
    // ---- event intake (UI events from the runtime seam and the worktree worker) ----

    pub fn on_ui_event(&mut self, event: UiEvent, cx: &mut Context<Self>) {
        match event {
            UiEvent::RepositoryProbed {
                folder,
                repository,
                branch,
                worktrees,
            } => {
                self.repository_probing.remove(&folder);
                self.repository_probes
                    .insert(folder.clone(), repository.is_some());
                if let Some(branch) = branch.filter(|branch| !branch.trim().is_empty()) {
                    self.branch_by_folder.insert(folder, branch);
                } else {
                    self.branch_by_folder.remove(&folder);
                }
                if let Some(root) = repository {
                    let mut children: Vec<WorktreeEntry> = worktrees
                        .into_iter()
                        .map(|(folder, branch)| WorktreeEntry { folder, branch })
                        .collect();
                    children.sort_by_key(|entry| entry.branch.to_lowercase());
                    self.worktrees_by_parent.insert(root.clone(), children);
                    self.worktree_folders = self
                        .worktrees_by_parent
                        .values()
                        .flatten()
                        .map(|entry| entry.folder.clone())
                        .collect();
                    // a worktree chat needs the repository's row above it
                    self.install_missing_repository(&root, cx);
                }
                self.repaint(cx);
            }
            UiEvent::WorktreeCreated {
                tile_key,
                folder,
                branch,
            } => self.on_worktree_created(tile_key, folder, branch, cx),
            UiEvent::WorktreeFailed { tile_key, error } => {
                if let Some(tile) = self.tile_by_key_mut(&tile_key)
                    && let Some(state) = tile.worktree.as_mut()
                {
                    state.creating = false;
                    state.pending_send = false;
                }
                self.tile_note(
                    &tile_key,
                    &format!("Could not create the worktree: {error}"),
                    true,
                    cx,
                );
                self.repaint(cx);
            }
            UiEvent::WorktreeAttached {
                tile_key,
                folder,
                branch,
                error,
            } => {
                match error {
                    Some(error) => self.tile_note(
                        &tile_key,
                        &format!("Could not restore the worktree: {error}"),
                        true,
                        cx,
                    ),
                    None => {
                        if let Some(worktree) = self
                            .tile_by_key_mut(&tile_key)
                            .and_then(|tile| tile.worktree.as_mut())
                        {
                            worktree.missing = false;
                            worktree.folder = Some(folder);
                            worktree.branch = branch.clone();
                        }
                        self.tile_note(
                            &tile_key,
                            &format!("Worktree restored: {branch}"),
                            false,
                            cx,
                        );
                    }
                }
                self.repaint(cx);
            }
            UiEvent::Event { ws_key, event } => {
                self.handle_stream_event(&ws_key, &event, cx);
            }
            UiEvent::StreamStatus { ws_key, status } => {
                self.runtime_set_stream_status(&ws_key, status, cx);
            }
            UiEvent::HealthChanged { ws_key, healthy } => {
                if let Some(runtime) = self.runtimes.get_mut(&ws_key)
                    && runtime.healthy != healthy
                {
                    runtime.healthy = healthy;
                    self.repaint(cx);
                }
            }
            UiEvent::ServerCrashed { ws_key } => {
                self.runtime_set_stream_status(&ws_key, oc::StreamStatus::Failed, cx);
            }
            UiEvent::AgentsLoaded { result } => {
                if let Ok(agents) = result {
                    let restore: Vec<(String, Option<String>)> = self
                        .open_tiles
                        .iter()
                        .map(|t| (t.key.clone(), t.selected_agent.clone()))
                        .collect();
                    for agent in agents {
                        if agent.hidden || !matches!(agent.mode.as_str(), "primary" | "all") {
                            continue;
                        }
                        if !self.agents.contains(&agent.name) {
                            self.agents.push(agent.name);
                        }
                    }
                    let known_agents = self.agents.clone();
                    for (key, agent) in restore {
                        if let Some(tile) = self.tile_by_key_mut(&key) {
                            tile.selected_agent = match agent {
                                Some(saved) if known_agents.contains(&saved) => Some(saved),
                                _ => Some(DEFAULT_AGENT_ENTRY.into()),
                            };
                        }
                    }
                }
                self.repaint(cx);
            }
            UiEvent::MessagesLoaded {
                ws_key: _,
                session_id,
                result,
            } => match result {
                Ok(messages) => {
                    if self.tile_for_session(&session_id).is_some() {
                        return; // already opened meanwhile
                    }
                    let title = self.title_for(&session_id);
                    // mint a key directly — create_tile() would push a phantom
                    // draft tile into open_tiles
                    let key = format!("t{}", self.next_tile_key);
                    self.next_tile_key += 1;
                    // A bound chat restores its own composer picks. Only a
                    // chat with no saved row falls back to the global seeds.
                    let saved_choice = self.ui.composer_by_session.get(&session_id).cloned();
                    let (seed_model, seed_agent, seed_variant) = match &saved_choice {
                        Some(choice) => (
                            choice.model.clone(),
                            choice.agent.clone(),
                            choice.variant.clone(),
                        ),
                        None => (self.seed_model(), self.seed_agent(), self.seed_variant()),
                    };
                    let mut tile = ChatTile::new(key.clone(), seed_model, seed_agent, seed_variant);
                    tile.harness = self.session_harness(&session_id);
                    // the chat reopens with the model/variant its last turn ran
                    // on where the per-session row did not record a real pick;
                    // the seeds only stand until the transcript says otherwise
                    if let Some((model, variant)) = session_chat_settings(&messages) {
                        let saved_real_model = saved_choice.as_ref().is_some_and(|choice| {
                            choice
                                .model
                                .as_deref()
                                .is_some_and(|model| model != DEFAULT_MODEL_ENTRY)
                        });
                        if !saved_real_model {
                            tile.selected_model = Some(model);
                        }
                        // A saved variant (including the explicit "(default)"
                        // sentinel) is the user's pick for this chat; only a
                        // row without one takes the transcript's variant.
                        if saved_choice
                            .as_ref()
                            .and_then(|choice| choice.variant.as_ref())
                            .is_none()
                        {
                            tile.selected_variant =
                                Some(variant.unwrap_or_else(|| DEFAULT_VARIANT_ENTRY.into()));
                        }
                    }
                    tile.apply_variant_list(
                        &self.variants_by_model,
                        self.settings.default_variant_highest,
                    );
                    tile.session_id = Some(session_id.clone());
                    tile.title = title;
                    // restore the unsent composer draft, if one was saved
                    if let Some(draft) = self.ui.drafts.get(&session_id) {
                        tile.input = draft.clone();
                    }
                    {
                        let mut next_key = self.next_key;
                        tile.restore(&messages, self, &mut next_key);
                        self.next_key = next_key;
                    }
                    self.tile_by_session.insert(session_id.clone(), key.clone());
                    self.unrestored_sessions.remove(&session_id);
                    tile.rev = Some(cx.new(|_| ()));
                    self.open_tiles.push(tile);
                    // a tile just opened: the restore banner has served its purpose
                    self.show_restore_prompt = false;
                    // the tile's Agents section is built from the tree as it
                    // stands now, not as it stood when the tile was created
                    self.sync_run_rows();
                    self.refresh_tile_agents();
                    self.flush_pending_permissions(&session_id, cx);
                    self.flush_pending_questions(&session_id, cx);
                    self.show_queued_for(&key);
                    // A prompt queued while its chat was closed waited for
                    // this tile: if the turn already went idle in the
                    // meantime, the reopen is its draining moment.
                    self.try_drain_queue(&session_id, cx);
                    // opening a chat sets it active on its workspace and focuses it
                    if let Some(path) = self.workspace_by_session.get(&session_id).cloned()
                        && let Some(ws) = self.workspace_by_path_mut(&path)
                    {
                        ws.state.active_session = Some(session_id.clone());
                    }
                    self.focus_tile(&key, cx);
                    self.repaint(cx);
                }
                Err(err) => {
                    tracing::warn!("could not load chat {session_id}: {err:#}");
                    self.announce(&format!("Could not load chat: {err:#}"), true, cx);
                }
            },
            UiEvent::SessionDeleted {
                session_id, result, ..
            } => {
                if let Err(err) = result {
                    tracing::warn!("delete failed: {err:#}");
                    self.announce(
                        &format!("Chat removed; the server could not delete it: {err:#}"),
                        true,
                        cx,
                    );
                } else {
                    self.forget_session(&session_id, cx);
                    self.save_state();
                }
                self.repaint(cx);
            }
        }
    }
}
