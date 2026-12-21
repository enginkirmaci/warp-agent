use super::*;

impl Store {
    // ---- pending permission/question parking ----

    pub(super) fn drop_pending(&mut self, session_ids: &[String]) {
        for sid in session_ids {
            self.pending_by_session.remove(sid);
            self.pending_questions_by_session.remove(sid);
            self.mark_attention(sid, false);
        }
    }

    /// Drops the auto-retry bookkeeping for sessions whose workspace went away.
    pub(super) fn drop_retries(&mut self, session_ids: &[String]) {
        for sid in session_ids {
            self.last_prompt_by_session.remove(sid);
            self.retry_due_by_session.remove(sid);
        }
    }

    pub(super) fn flush_pending_permissions(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_by_session.remove(session_id) {
            // snapshot remaining countdowns first (items move under a &mut self borrow)
            let lefts: Vec<Option<i64>> = pending
                .iter()
                .map(|i| self.countdowns.get(&i.id).copied())
                .collect();
            if let Some(tile) = self.tile_for_session_mut(session_id) {
                for (mut item, left) in pending.into_iter().zip(lefts) {
                    // the countdown ran while the card was parked — show what's left
                    if let Some(left) = left {
                        item.auto_countdown = Some(left);
                    }
                    tile.items.push(Arc::new(ChatItem::Permission(item)));
                }
            }
        }
        let _ = cx;
    }

    pub(super) fn flush_pending_questions(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_questions_by_session.remove(session_id)
            && let Some(tile) = self.tile_for_session_mut(session_id)
        {
            for item in pending {
                if item.is_pending()
                    && !tile
                        .items
                        .iter()
                        .any(|i| matches!(i.as_ref(), ChatItem::Question(q) if q.id == item.id))
                {
                    tile.items.push(Arc::new(ChatItem::Question(item)));
                }
            }
        }
        let _ = cx;
    }

    /// A closing chat gives its still-pending cards back to the parked maps, so
    /// reopening it brings them back exactly once. dsh has no pull that could
    /// restore a card the store dropped: closing without this loses the ask and
    /// leaves the asking run blocked with nothing left to answer.
    pub(super) fn repark_pending_cards(&mut self, session_id: &str) {
        let mut cards: Vec<PermissionItem> = Vec::new();
        let mut questions: Vec<QuestionItem> = Vec::new();
        if let Some(tile) = self
            .open_tiles
            .iter()
            .find(|tile| tile.session_id.as_deref() == Some(session_id))
        {
            for item in &tile.items {
                match item.as_ref() {
                    ChatItem::Permission(p) if p.is_pending() => cards.push(p.clone()),
                    ChatItem::Question(q) if q.is_pending() => questions.push(q.clone()),
                    _ => {}
                }
            }
        }
        if cards.is_empty() && questions.is_empty() {
            return;
        }
        let asking: Vec<String> = cards
            .iter()
            .map(|card| card.session_id.clone())
            .chain(questions.iter().map(|question| question.session_id.clone()))
            .collect();
        let parked = self
            .pending_by_session
            .entry(session_id.to_string())
            .or_default();
        for card in cards {
            if !parked.iter().any(|existing| existing.id == card.id) {
                parked.push(card);
            }
        }
        let parked = self
            .pending_questions_by_session
            .entry(session_id.to_string())
            .or_default();
        for question in questions {
            if !parked.iter().any(|existing| existing.id == question.id) {
                parked.push(question);
            }
        }
        // the row keeps saying *Needs you* for a parked ask: the session behind
        // it is still blocked, and the rail dot is the only pointer left to it
        for session in asking {
            self.mark_attention(&session, true);
        }
    }

    pub(super) fn pull_pending_questions(&mut self, ws_key: &str, session_id: &str) {
        self.net.send(NetCommand::Request {
            ws_key: ws_key.to_string(),
            request: ApiRequest::GetQuestions {
                for_session: session_id.to_string(),
            },
        });
    }

    /// Rebuilds the rows: *Needs you* is derived from whether the session has
    /// a pending card, so answering one clears it and parking one keeps it.
    /// The argument is kept for the call sites' intent — a card was added or
    /// settled — and never stored, because a flag beside the cards could drift
    /// from them (an auto-allowed ask is still pending until it settles).
    pub fn mark_attention(&mut self, _session_id: &str, _attention: bool) {
        self.sync_run_rows();
    }

    /// Every ask that is still waiting on a person, as `(asking session, owner
    /// chat)`: parked under its owner first, then drawn in an open tile. This
    /// is the one place that decides an ask is pending, so the run rows and the
    /// sidebar cannot disagree about who needs a person.
    fn pending_asks(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.pending_by_session
            .iter()
            .flat_map(|(owner, cards)| {
                cards
                    .iter()
                    .filter(|card| card.is_pending())
                    .map(move |card| (card.session_id.as_str(), owner.as_str()))
            })
            .chain(
                self.pending_questions_by_session
                    .iter()
                    .flat_map(|(owner, questions)| {
                        questions
                            .iter()
                            .filter(|question| question.is_pending())
                            .map(move |question| (question.session_id.as_str(), owner.as_str()))
                    }),
            )
            .chain(self.open_tiles.iter().flat_map(|tile| {
                // a draft tile holds no ask; an ask always names its session
                let owner = tile.session_id.as_deref().unwrap_or_default();
                tile.items
                    .iter()
                    .filter_map(move |item| match item.as_ref() {
                        ChatItem::Permission(card) if card.is_pending() => {
                            Some((card.session_id.as_str(), owner))
                        }
                        ChatItem::Question(question) if question.is_pending() => {
                            Some((question.session_id.as_str(), owner))
                        }
                        _ => None,
                    })
            }))
    }

    /// Every session whose own ask is still waiting on a person, whether the
    /// card is drawn in a tile or parked for later.
    pub(crate) fn pending_ask_sessions(&self) -> HashSet<String> {
        self.pending_asks()
            .map(|(asking, _)| asking.to_string())
            .collect()
    }

    /// Whether `session_id` has an ask still waiting on a person, either as the
    /// chat that drew/owns the card or as the session that asked. It exists
    /// beside [`Store::pending_ask_sessions`] because the sidebar asks this per
    /// row per frame: building the whole set would allocate every other chat's
    /// id on each of those rows, and the walk below stops at the first match.
    pub(crate) fn session_has_pending_ask(&self, session_id: &str) -> bool {
        self.pending_asks()
            .any(|(asking, owner)| asking == session_id || owner == session_id)
    }

    // ---- running/subagent tracking ----
    //
    // One authority answers "this session's agent is working": the running set.
    // A chat and a subagent run both live in it, so a tile head, a sidebar row
    // and a flyout row read one fact instead of three near-copies. The rows
    // themselves are derived — [`Store::sync_run_rows`] rebuilds them from the
    // running set, the parent map and the pending asks, never from mutation
    // history, so no path can leave a row disagreeing with the state.

    /// Records a session's turn state. Any known session takes it — a chat, a
    /// tracked subagent, or a child the stream named before any list did — so
    /// the run rows and the chat rows cannot disagree about who is working.
    pub(super) fn set_running(&mut self, session_id: Option<&str>, running: bool) {
        let Some(session_id) = session_id else { return };
        let changed = if running {
            self.begin_running(session_id);
            self.running_by_session.insert(session_id.to_string())
        } else {
            self.running_by_session.remove(session_id)
        };
        if !changed {
            return;
        }
        if !running {
            self.end_running(session_id);
        }
        self.sync_run_rows();
        self.update_sidebar_running();
        self.refresh_tile_agents();
        self.ipc_push_status();
    }

    /// The subagent entry point, kept so the stream arms name their intent.
    pub(super) fn set_subagent_running(&mut self, child_id: &str, running: bool) {
        self.set_running(Some(child_id), running);
    }

    fn update_sidebar_running(&mut self) {
        // a chat spins while it, or any run beneath it, works: the row is the
        // one pointer to a run whose chat closed, so it must not go quiet
        let running: HashSet<String> = self.live_chats().into_iter().collect();
        // both mirrors must move together: sync_workspace_chats copies
        // self.sessions over ws.chats (e.g. on the mid-turn auto-rename), so a
        // stale flag there would kill the spinner while the chat still runs
        for chat in &mut self.sessions {
            chat.is_running = running.contains(&chat.id);
        }
        for ws in &mut self.workspaces {
            for chat in &mut ws.chats {
                chat.is_running = running.contains(&chat.id);
            }
        }
    }

    /// Returns whether running-agent-visible state changed: `session.updated`
    /// fires at token rate for every (subagent) session, and an unchanged
    /// snapshot must not rebuild the tiles' agent lists.
    pub(super) fn track_session_info(
        &mut self,
        session_id: Option<&str>,
        parent_id: Option<&str>,
        agent: Option<&str>,
        origin: Option<&str>,
    ) -> bool {
        self.track_session_parent(session_id, parent_id, false, agent, origin)
    }

    /// The full form: `parent_known` says whether the event actually spoke
    /// about the parent at all. A `session/title` update carries no parent,
    /// which is not the same as "this session has no parent" — reading the two
    /// as one is what let any title event wipe a subagent's mapping and row.
    pub(super) fn track_session_parent(
        &mut self,
        session_id: Option<&str>,
        parent_id: Option<&str>,
        parent_known: bool,
        agent: Option<&str>,
        origin: Option<&str>,
    ) -> bool {
        let Some(session_id) = session_id else {
            return false;
        };
        // An origin-marked row with no parent cannot be placed: the sidebar
        // already keeps it out of the chat list, and without a lineage there is
        // no tree to hang it under. It keeps whatever mapping a list gave it.
        let origin_is_subagent = origin == Some("subagent");
        if parent_id.is_none() && origin_is_subagent {
            return false;
        }
        if parent_id.is_none() && !parent_known {
            // the event said nothing about lineage: keep whatever is known,
            // and only refine the agent label of an already-tracked child
            let Some(known) = self.subagent_by_session.get(session_id).cloned() else {
                return false;
            };
            let Some(agent) = agent.filter(|a| !a.trim().is_empty()) else {
                return false;
            };
            if known.agent == agent {
                return false;
            }
            self.subagent_by_session.insert(
                session_id.to_string(),
                SubagentInfo {
                    parent_session_id: known.parent_session_id,
                    agent: agent.to_string(),
                },
            );
            return true;
        }
        match parent_id {
            // no parent (or a session naming itself): not a subagent
            None => self.clear_subagent(session_id),
            Some(parent_id) if parent_id == session_id => self.clear_subagent(session_id),
            Some(parent_id) => {
                let agent_label = agent
                    .filter(|a| !a.trim().is_empty())
                    .map(String::from)
                    .or_else(|| {
                        // an additive update may omit the agent; keep the name
                        // the earlier event published instead of resetting it
                        self.subagent_by_session
                            .get(session_id)
                            .map(|known| known.agent.clone())
                    })
                    .unwrap_or_else(|| "subagent".into());
                let info = SubagentInfo {
                    parent_session_id: parent_id.to_string(),
                    agent: agent_label.clone(),
                };
                let prior = self
                    .subagent_by_session
                    .insert(session_id.to_string(), info);
                prior.is_none_or(|p| p.parent_session_id != parent_id || p.agent != agent_label)
            }
        }
    }

    /// Drops the subagent mapping for a session that became a parent (or lost
    /// its parent); reports whether anything changed. The running set is left
    /// alone: whether a session is working is a separate fact from whether it
    /// is somebody's child.
    fn clear_subagent(&mut self, session_id: &str) -> bool {
        self.subagent_by_session.remove(session_id).is_some()
    }

    /// The lineage walk every row needs: `session → … → root`, nearest first.
    /// A cycle is broken by the depth cap rather than trusted.
    pub(super) fn lineage(&self, session_id: &str) -> Vec<String> {
        let mut walked = vec![session_id.to_string()];
        let mut current = session_id;
        for _ in 0..MAX_LINEAGE_DEPTH {
            match self.subagent_by_session.get(current) {
                Some(sub) if sub.parent_session_id.as_str() != current => {
                    current = sub.parent_session_id.as_str();
                    if walked.iter().any(|seen| seen == current) {
                        break;
                    }
                    walked.push(current.to_string());
                }
                _ => break,
            }
        }
        walked
    }

    /// The title a subtree row shows: the agent name, then what it works on.
    fn run_title(&self, session_id: &str) -> String {
        match self.subagent_by_session.get(session_id) {
            // "Explore → Fix the login bug": the agent, then what it works on.
            // A nested parent has no chat title of its own, so its agent name
            // stands in — "Build → Explore" — instead of a raw session id.
            Some(info) => format!(
                "{} → {}",
                info.agent,
                self.run_parent_name(&info.parent_session_id)
            ),
            None => self.job_title(session_id),
        }
    }

    /// What a run's parent is called on a row: the chat's visible title, or
    /// the parent run's agent name when the parent is itself a subagent.
    fn run_parent_name(&self, parent_id: &str) -> String {
        match self.subagent_by_session.get(parent_id) {
            Some(info) => info.agent.clone(),
            None => self.job_title(parent_id),
        }
    }

    /// Rebuilds [`Store::running_agents`] from the state that owns the truth:
    /// the one running set, the parent map, the listed children and the pending
    /// asks. Every live run and every child the listing named gets exactly one
    /// row, in pre-order under the chat that spawned it, so the title bar's
    /// panel and every flyout read one forest.
    pub(super) fn sync_run_rows(&mut self) {
        let waiting = self.pending_ask_sessions();
        let mut rows: Vec<RunningAgentItem> = Vec::new();
        for root in self.run_roots() {
            rows.push(RunningAgentItem {
                session_id: root.clone(),
                parent_session_id: None,
                workspace: self.workspace_name_for(&root),
                title: self.title_for(&root),
                is_subagent: false,
                is_running: self.running_by_session.contains(&root),
                needs_attention: waiting.contains(&root),
                depth: 0,
                parent_title: String::new(),
            });
            self.push_children(&root, 0, &mut rows, &waiting);
        }
        // a child whose lineage root is not a chat the sidebar lists (an older
        // build's leftover, or a tree whose parent was deleted) still gets a
        // row: losing it would make the transcript unreachable
        for (child, info) in self.subagent_by_session.clone() {
            if rows.iter().any(|row| row.session_id == child) {
                continue;
            }
            rows.push(RunningAgentItem {
                session_id: child,
                parent_session_id: Some(info.parent_session_id.clone()),
                workspace: String::new(),
                title: String::new(),
                is_subagent: true,
                is_running: false,
                needs_attention: false,
                depth: 1,
                parent_title: self.title_for(&info.parent_session_id),
            });
        }
        for row in &mut rows {
            if row.title.is_empty() {
                row.title = self.run_title(&row.session_id);
            }
            if row.workspace.is_empty() {
                row.workspace = self.workspace_name_for(&row.session_id);
            }
            row.needs_attention = waiting.contains(&row.session_id);
            row.is_running = self.running_by_session.contains(&row.session_id);
        }
        let order: Vec<(u64, Vec<u64>, usize, String)> =
            rows.iter().map(|row| self.run_order_key(row)).collect();
        let mut keyed: Vec<(_, RunningAgentItem)> = order.into_iter().zip(rows).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        self.running_agents = keyed.into_iter().map(|(_, row)| row).collect();
    }

    /// The chats that own a run tree: every app session with a live turn or a
    /// listed child, plus the root of any run whose own workspace entry a
    /// stopped runtime took with it. A background door run stays off the
    /// visible rails — its client watches it over the door, and a row for it
    /// would be churn.
    fn run_roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = self
            .workspaces
            .iter()
            .flat_map(|ws| ws.state.sessions.iter().cloned())
            .filter(|id| {
                self.running_by_session.contains(id) || self.subagent_chats.contains_key(id)
            })
            .filter(|id| !self.is_background(id))
            .collect();
        for live in self.running_by_session.clone() {
            if roots.contains(&live) {
                continue;
            }
            let Some(root) = self.lineage(&live).last().cloned() else {
                continue;
            };
            if root != live && self.is_app_session(&root) && !self.is_background(&root) {
                roots.push(root);
            }
        }
        roots.sort_by_key(|id| {
            (
                self.running_order.get(id).copied().unwrap_or(u64::MAX),
                id.clone(),
            )
        });
        roots.dedup();
        roots
    }

    fn is_background(&self, session_id: &str) -> bool {
        self.tile_for_session(session_id)
            .is_some_and(|tile| tile.background)
    }

    /// Appends every child of `parent` into `rows`, depth-first pre-order.
    /// Children come from the parent map (live runs) and from the listing
    /// (finished ones), de-duplicated by session id, so a child that already
    /// finished keeps its row after its status settles.
    fn push_children(
        &self,
        parent: &str,
        depth: usize,
        rows: &mut Vec<RunningAgentItem>,
        waiting: &HashSet<String>,
    ) {
        let mut children: Vec<String> = self
            .subagent_by_session
            .iter()
            .filter(|(id, info)| info.parent_session_id == parent && id.as_str() != parent)
            .map(|(id, _)| id.clone())
            .collect();
        for child in self.subagent_chats.get(parent).into_iter().flatten() {
            if !children.contains(&child.session_id) {
                children.push(child.session_id.clone());
            }
        }
        // live runs before finished ones, then by start order
        children.sort_by_key(|id| {
            (
                !self.running_by_session.contains(id),
                self.running_order.get(id).copied().unwrap_or(u64::MAX),
                self.title_for(id),
            )
        });
        for child in children {
            if rows.iter().any(|row| row.session_id == child) {
                continue;
            }
            rows.push(RunningAgentItem {
                session_id: child.clone(),
                parent_session_id: Some(parent.to_string()),
                workspace: self.workspace_name_for(&child),
                title: self.run_title(&child),
                is_subagent: true,
                is_running: self.running_by_session.contains(&child),
                needs_attention: waiting.contains(&child),
                depth: depth + 1,
                parent_title: self.run_parent_name(parent),
            });
            self.push_children(&child, depth + 1, rows, waiting);
        }
    }

    /// Order for one row: a root first, then its whole subtree, each level by
    /// start order. The key is the root's start sequence followed by every
    /// ancestor's own sequence down to this row, so a child can never sort
    /// beside its parent's next sibling — that is what makes the list
    /// pre-order rather than merely grouped.
    fn run_order_key(&self, row: &RunningAgentItem) -> (u64, Vec<u64>, usize, String) {
        let mut chain = self.lineage(&row.session_id);
        chain.reverse();
        let path: Vec<u64> = chain
            .iter()
            .map(|id| self.running_order.get(id).copied().unwrap_or(u64::MAX))
            .collect();
        let root_seq = path.first().copied().unwrap_or(u64::MAX);
        (root_seq, path, row.depth, row.title.clone())
    }

    /// Mirrors the tree into each open chat's flyout. A tile's rows are its
    /// whole live subtree in pre-order, so a depth ≥ 2 run appears under the
    /// chat that started it, not only under its direct parent.
    pub(super) fn refresh_tile_agents(&mut self) {
        let rows: Vec<Vec<RunningAgentItem>> = self
            .open_tiles
            .iter()
            .map(|tile| self.tile_agent_rows(tile.session_id.as_deref()))
            .collect();
        for (tile, rows) in self.open_tiles.iter_mut().zip(rows) {
            tile.tile_agents = rows;
        }
    }

    /// The flyout rows of one chat: its subtree, re-rooted at the chat itself
    /// (a direct child reads depth 0), so indentation starts inside the card
    /// rather than repeating the chat that owns it.
    fn tile_agent_rows(&self, owner: Option<&str>) -> Vec<RunningAgentItem> {
        let Some(owner) = owner else {
            return Vec::new();
        };
        let mut rows: Vec<RunningAgentItem> = self
            .running_agents
            .iter()
            .filter(|row| row.session_id != owner)
            .filter(|row| self.lineage(&row.session_id).iter().any(|id| id == owner))
            .map(|row| {
                let mut row = row.clone();
                row.depth = row.depth.saturating_sub(1);
                row
            })
            .collect();
        // the flyout is indented from its own chat, so re-base the levels: the
        // shallowest row in the card is a direct child whatever its absolute
        // depth was
        let base = rows.iter().map(|row| row.depth).min().unwrap_or(0);
        for row in &mut rows {
            row.depth -= base;
        }
        rows
    }

    pub(super) fn drop_subagent_rows(&mut self, folder_path: &str) {
        let children: Vec<String> = self
            .subagent_by_session
            .keys()
            .filter(|id| {
                self.effective_workspace_path(id)
                    .map(|path| path == folder_path)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        for child_id in children {
            self.running_by_session.remove(&child_id);
            self.end_running(&child_id);
            // the mapping only describes live runs; keep it from growing forever
            self.subagent_by_session.remove(&child_id);
            // the listing named it under a parent that is going away: the row
            // would have nothing left to reopen it from
            for children in self.subagent_chats.values_mut() {
                children.retain(|child| child.session_id != child_id);
            }
        }
        self.sync_run_rows();
        self.refresh_tile_agents();
    }

    /// Opens a chat from the running panel straight into the grid.
    pub fn open_running(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.open_subagent_session(session_id, cx);
    }

    /// Opens any session's chat into the grid: focuses its tile when one is
    /// already open, otherwise loads it through its owner's workspace server.
    /// A depth ≥ 2 child has no workspace entry of its own, so the walk to the
    /// root is what makes its transcript reachable at all.
    pub fn open_subagent_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(tile_key) = self.tile_by_session.get(session_id).cloned() {
            self.focus_tile(&tile_key, cx);
            return;
        }
        let Some(path) = self.effective_workspace_path(session_id) else {
            return;
        };
        self.open_session_into_grid(&path, session_id, cx);
    }

    /// Opens the clicked sidebar chat: focuses its tile when one exists, otherwise
    /// loads it from its own workspace's server — without switching the selected
    /// workspace, so chats of different workspaces share one grid.
    pub fn select_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        tracing::info!("select_session {}", session_id);
        if self
            .focused_tile
            .as_deref()
            .and_then(|k| self.tile_by_key(k))
            .and_then(|t| t.session_id.clone())
            .as_deref()
            == Some(session_id)
        {
            return;
        }
        if let Some(tile_key) = self.tile_by_session.get(session_id).cloned() {
            self.focus_tile(&tile_key, cx);
            return;
        }
        let Some(path) = self.workspace_by_session.get(session_id).cloned() else {
            return;
        };
        if self.runtime_mode {
            self.runtime_open_session(session_id, cx);
            return;
        }
        self.open_session_into_grid(&path, session_id, cx);
    }

    /// Loads a chat into a grid tile through its own workspace's server, starting
    /// that server if needed; the selected workspace is left alone.
    pub fn open_session_into_grid(
        &mut self,
        ws_path: &str,
        session_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.runtime_mode {
            self.runtime_open_session(session_id, cx);
            return;
        }
        if let Some(ws) = self.workspace_by_path_mut(ws_path) {
            ws.set_expanded(true); // the opened chat's row belongs in a visible sidebar section
        }
        self.touch_server_activity(ws_path);
        // an attached harness has no per-workspace server to start: its
        // adapter lives in the store and its own message log is the history
        // read. Routing it through the workspace's v1 server (the fallthrough
        // below) either never starts one — a disabled v1 parked the click
        // forever — or asks the wrong backend for the session.
        if self.session_is_attached(session_id) {
            self.open_attached_session(session_id, cx);
            return;
        }
        if self.session_is_shared(session_id) {
            let shared = self.shared_key();
            if !self.runtimes.contains_key(&shared) {
                self.ensure_shared_server(cx);
                self.pending_opens.push((shared, session_id.to_string()));
                self.repaint(cx);
                return;
            }
            self.net.send(NetCommand::Request {
                ws_key: shared,
                request: ApiRequest::GetMessages {
                    session_id: session_id.to_string(),
                },
            });
            self.repaint(cx);
            return;
        }
        if !self.runtimes.contains_key(ws_path) {
            self.start_workspace(ws_path, cx);
            self.pending_opens
                .push((ws_path.to_string(), session_id.to_string()));
            self.repaint(cx);
            return;
        }
        self.net.send(NetCommand::Request {
            ws_key: ws_path.to_string(),
            request: ApiRequest::GetMessages {
                session_id: session_id.to_string(),
            },
        });
        self.repaint(cx);
    }

    /// Loads an attached harness's chat through the adapter that owns it.
    ///
    /// The adapter is the only reader: an attached service has no net instance
    /// to send `GetMessages` to, so the history call runs here against the
    /// store's own adapter and the typed result goes back through the same
    /// `MessagesLoaded` handler every other backend uses.
    pub(super) fn open_attached_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let harness = self.session_harness(session_id);
        if !crate::harness::attached(&harness) {
            return;
        }
        if !self.attached.contains_key(&harness) {
            self.ensure_attached(&harness, cx);
            if !self.attached.contains_key(&harness) {
                if !self
                    .pending_attached_opens
                    .iter()
                    .any(|(waiting, session)| waiting == &harness && session == session_id)
                {
                    self.pending_attached_opens
                        .push((harness.clone(), session_id.to_string()));
                }
                self.repaint(cx);
                return;
            }
        }
        let history = {
            let Some(adapter) = self.attached.get_mut(&harness) else {
                return;
            };
            adapter
                .transcript(&crate::harness::SessionId::new(session_id))
                .map(crate::harness::bridge::stored_messages)
        };
        match history {
            Ok(messages) => self.on_net_event(
                UiEvent::MessagesLoaded {
                    ws_key: harness.as_str().to_string(),
                    session_id: session_id.to_string(),
                    result: Ok(messages),
                },
                cx,
            ),
            Err(err) => {
                tracing::warn!("could not load {harness} chat {session_id}: {err}");
                self.announce(&format!("Could not load chat: {err}"), true, cx);
            }
        }
        self.repaint(cx);
    }
}
