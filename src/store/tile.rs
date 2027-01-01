use super::parsing::{
    apply_tool_metadata, apply_tool_state, decode_data_url, lookup_context_limit, todos_from_part,
};
use super::*;

// ---- tiles ---------------------------------------------------------------

/// What a chat's row says it is doing, shared by the sidebar tree and the
/// focus layout's strip so one chat cannot read two ways.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatState {
    /// A permission or a question is parked on it: only a person can move it.
    NeedsYou,
    /// The agent holds a live turn.
    Running,
    /// Nothing is happening; the row is history.
    Idle,
}

impl ChatState {
    /// The row's word. Short on purpose: the strip draws it at 12 px beside an
    /// icon, and the tight tier drops the word for the icon alone.
    pub fn word(self) -> &'static str {
        match self {
            ChatState::NeedsYou => "waiting",
            ChatState::Running => "running",
            ChatState::Idle => "idle",
        }
    }

    /// The icon the row leads with, the family's one shape per state.
    pub fn icon(self) -> &'static str {
        match self {
            ChatState::NeedsYou => "icons/icon-shield.svg",
            ChatState::Running => "icons/icon-refresh.svg",
            ChatState::Idle => "icons/icon-clock.svg",
        }
    }
}

/// Subagent runs spawned by THIS chat — the flyout's Agents section is scoped here.
#[derive(Clone, Debug)]
pub struct RunningAgentItem {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub workspace: String,
    pub title: String,
    pub is_subagent: bool,
    /// The agent holds a live turn. A finished subagent keeps its row (so its
    /// chat stays reachable from the parent's Agents section) but not this.
    pub is_running: bool,
    pub needs_attention: bool,
    /// How far under the flyout's chat this run sits: 0 is the chat itself,
    /// 1 its child. The row is indented by it, and a row's own children at
    /// depth + 1 is how the tree reads downwards.
    pub depth: usize,
    /// The parent run's displayed title, for the row's accessible name. Empty
    /// for a run whose parent is the chat the flyout belongs to.
    pub parent_title: String,
}

impl RunningAgentItem {
    /// The status word the row and its tooltip show, following the design's
    /// rule that the word, not the spinner, carries the state.
    pub fn status_word(&self) -> &'static str {
        if self.needs_attention {
            "Needs you"
        } else if self.is_running {
            "Running"
        } else {
            "Done"
        }
    }
}

/// A draft's worktree: where the checkout is, and the branch git named it.
#[derive(Clone, Debug, Default)]
pub struct WorktreeDraft {
    /// The composer toggle is on.
    pub enabled: bool,
    /// The branch git created when the first send made the checkout.
    pub branch: String,
    /// The worktree's folder, set when creation landed.
    pub folder: Option<String>,
    /// Creation is in flight: the toggle is locked and a second send must not
    /// start another.
    pub creating: bool,
    /// A send is parked on this worktree's server and resumes when it is up.
    pub pending_send: bool,
    /// The checkout's folder is gone: sending is refused until it is restored.
    pub missing: bool,
}

/// The last successful prompt-optimizer rewrite, kept so one click can put the
/// draft back. It is live only while the composer still holds `after`: once the
/// person edits the rewritten text, the undo affordance goes away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptOptimizeUndo {
    pub before: String,
    pub after: String,
}

pub struct ChatTile {
    /// Grid-stable key; differs from the session id so unsent drafts are addressable.
    pub key: String,
    pub session_id: Option<String>,
    /// The folder a draft was opened in and will run in, whatever the sidebar
    /// selects meanwhile. A bound chat's folder comes from its session.
    pub workspace: Option<String>,
    pub title: String,
    pub input: String,
    /// Backend this chat runs on; a draft carries the choice until its first
    /// send creates the session on that server.
    pub harness: HarnessId,
    pub selected_model: Option<String>,
    pub selected_variant: Option<String>,
    pub selected_agent: Option<String>,
    pub context_text: Option<String>,
    /// fraction of the context window consumed, 0..1 (0 when the limit is unknown)
    pub context_frac: f32,
    pub auto_title_pending: bool,
    /// Shared items: the tile view snapshots this list on every render, so the
    /// payload rides an Arc and a snapshot costs pointer copies, not deep clones.
    pub items: Vec<Arc<ChatItem>>,
    pub tile_agents: Vec<RunningAgentItem>,
    pub attachments: Vec<AttachmentItem>,
    pub variants: Vec<String>,
    pub tasks: Vec<TaskItem>,
    /// Monotonic counter bumped when a new task batch or a newly arrived
    /// subagent asks the tile's flyout to open itself once. The view remembers
    /// the last value it saw, so closing the flyout is never undone by a
    /// routine refresh of the same rows.
    pub flyout_spring: u64,
    pub queue_rows: Vec<usize>, // QueueEntry keys pinned above the composer
    pub is_focused: bool,
    /// A door-run's chat that must not surface: the tile stays out of every
    /// render and sidebar list, and the run retires it when the turn settles.
    /// Always false for tiles the user opened.
    pub background: bool,
    /// The draft's worktree choice; `None` until the toggle is first used.
    pub worktree: Option<WorktreeDraft>,
    /// The last optimizer rewrite this tile can undo in one click.
    pub prompt_optimize_undo: Option<PromptOptimizeUndo>,
    /// Notified only when THIS tile's content changed: its cached view
    /// (Entity::cached) re-renders on this and nothing else, so one tile's
    /// stream doesn't rebuild every open transcript. None on the with_tile
    /// checkout placeholder.
    pub rev: Option<Entity<()>>,

    role_by_message: HashMap<String, String>,
    created_by_message: HashMap<String, i64>,
    meta_by_message: HashMap<String, String>,
    tokens_by_message: HashMap<String, i64>,
    token_order: Vec<String>,
    key_by_part: HashMap<String, String>, // part id → item id
    pub(super) last_used_model: Option<String>,
    pub(super) context_limit: i64,

    // prompt-history browsing: 0 = not browsing, N = N steps back from the newest entry
    pub(super) history_index: usize,
    pub(super) history_draft: String,
    suppress_history_reset: bool,
}

impl ChatTile {
    /// Whether an open card here needs a person: a permission or a question.
    pub fn is_waiting(&self) -> bool {
        self.items.iter().any(|item| match item.as_ref() {
            ChatItem::Permission(perm) => perm.is_pending(),
            ChatItem::Question(question) => question.is_pending(),
            _ => false,
        })
    }

    /// Rebuild the variant picker list around the tile's model and keep the
    /// current pick when it still exists, else fall back to "(default)".
    /// Runs wherever the option list could have drifted: tile creation, the
    /// ModelsLoaded restore, and (list-only) set_tile_model. With
    /// `prefer_highest` (the settings checkbox), an unset/default pick
    /// upgrades to the model's top variant once real options are known.
    pub(super) fn apply_variant_list(
        &mut self,
        variants_by_model: &HashMap<String, Vec<String>>,
        prefer_highest: bool,
    ) {
        self.variants = variant_list_for(variants_by_model, &self.selected_model);
        let selected_ok = self
            .variants
            .iter()
            .any(|v| Some(v.as_str()) == self.selected_variant.as_deref());
        // a real model missing from the map means its options aren't known yet
        // (MessagesLoaded can outrun ModelsLoaded on a fresh server) — keep the
        // pick pending instead of resetting it to the sentinel the later
        // restore could not recover
        let options_pending = self
            .selected_model
            .as_deref()
            .is_some_and(|m| m != DEFAULT_MODEL_ENTRY && !variants_by_model.contains_key(m));
        if !selected_ok && !options_pending {
            self.selected_variant = Some(DEFAULT_VARIANT_ENTRY.into());
        }
        if prefer_highest
            && self.selected_variant.as_deref() == Some(DEFAULT_VARIANT_ENTRY)
            && let Some(model) = &self.selected_model
            && let Some(highest) = variants_by_model
                .get(model)
                .and_then(|vs| highest_variant(vs))
        {
            self.selected_variant = Some(highest);
        }
    }

    pub fn new(
        key: String,
        seed_model: Option<String>,
        seed_agent: Option<String>,
        seed_variant: Option<String>,
    ) -> Self {
        let variants = vec![DEFAULT_VARIANT_ENTRY.to_string()];
        let selected_variant = if seed_variant.is_some() {
            seed_variant.clone()
        } else {
            Some(DEFAULT_VARIANT_ENTRY.into())
        };
        ChatTile {
            key,
            session_id: None,
            workspace: None,
            title: DRAFT_TITLE.into(),
            input: String::new(),
            harness: HarnessId::default(),
            selected_model: seed_model,
            selected_variant,
            selected_agent: seed_agent,
            context_text: None,
            context_frac: 0.0,
            auto_title_pending: false,
            items: Vec::new(),
            tile_agents: Vec::new(),
            attachments: Vec::new(),
            variants,
            tasks: Vec::new(),
            flyout_spring: 0,
            queue_rows: Vec::new(),
            is_focused: false,
            background: false,
            worktree: None,
            prompt_optimize_undo: None,
            rev: None,
            role_by_message: HashMap::new(),
            created_by_message: HashMap::new(),
            meta_by_message: HashMap::new(),
            tokens_by_message: HashMap::new(),
            token_order: Vec::new(),
            key_by_part: HashMap::new(),
            last_used_model: None,
            context_limit: 0,
            history_index: 0,
            history_draft: String::new(),
            suppress_history_reset: false,
        }
    }

    /// The state the list and the focus strip draw on a chat's row, in one
    /// place so the sidebar and the strip cannot disagree about a chat: a
    /// pending card outranks a live turn, and anything else is idle.
    /// When this chat last moved: the newest timestamp it holds, or 0 when it
    /// has no dated item yet (a draft). The strip's age label reads this, so a
    /// busy chat sorts and reads by its last activity rather than its opening.
    pub fn last_activity_ms(&self) -> i64 {
        self.items
            .iter()
            .filter_map(|item| match item.as_ref() {
                ChatItem::UserMessage { created_ms, .. }
                | ChatItem::AssistantText { created_ms, .. }
                | ChatItem::Image { created_ms, .. } => Some(*created_ms),
                ChatItem::Tool(_)
                | ChatItem::Permission(_)
                | ChatItem::Question(_)
                | ChatItem::Reasoning { .. }
                | ChatItem::SystemNote { .. } => None,
            })
            .max()
            .unwrap_or(0)
    }

    pub fn strip_state(&self, store: &Store) -> ChatState {
        if self.is_waiting() {
            ChatState::NeedsYou
        } else if self.is_busy(store) {
            ChatState::Running
        } else {
            ChatState::Idle
        }
    }

    /// The last line a person would recognise the chat by, for the strip's
    /// preview: the newest message text, flattened to one line and capped.
    ///
    /// Only the two voices a person wrote or read are candidates — a tool
    /// row's title or a note is not "what the chat last said" — and the
    /// search walks back from the end because the newest such row is the
    /// answer.
    pub fn last_line(&self, limit: usize) -> String {
        let text = self
            .items
            .iter()
            .rev()
            .find_map(|item| match item.as_ref() {
                ChatItem::AssistantText { text, .. } | ChatItem::UserMessage { text, .. } => {
                    (!text.trim().is_empty()).then_some(text.as_str())
                }
                _ => None,
            });
        let Some(text) = text else {
            return String::new();
        };
        // markdown lightening: the strip is one plain line, so the syntax that
        // only reads as syntax in a rendered transcript is dropped rather than
        // shown literally
        let mut flat = String::with_capacity(text.len().min(limit * 2));
        for word in text.split_whitespace() {
            if !flat.is_empty() {
                flat.push(' ');
            }
            flat.push_str(word.trim_matches(|c: char| matches!(c, '*' | '`' | '#' | '>')));
            if flat.chars().count() >= limit {
                break;
            }
        }
        let trimmed: String = flat.chars().take(limit).collect();
        if flat.chars().count() > limit {
            format!("{}…", trimmed.trim_end())
        } else {
            trimmed
        }
    }

    pub fn is_busy(&self, store: &Store) -> bool {
        match &self.session_id {
            Some(id) => store.running_by_session.contains(id),
            // A draft's first prompt has no session id yet; its run still
            // needs a visible Stop instead of freezing behind a cold harness.
            None => {
                store.prompt_in_flight.contains(&self.key)
                    || store
                        .runtime_latest_run_by_tile
                        .get(&self.key)
                        .is_some_and(|run| !store.run_is_terminal(run))
            }
        }
    }

    pub fn is_untouched(&self) -> bool {
        self.session_id.is_none()
            && self.input.is_empty()
            && self.attachments.is_empty()
            && self.items.is_empty()
    }

    pub fn reset_history(&mut self) {
        self.history_index = 0;
        self.history_draft.clear();
    }

    /// Whether the composer is still holding the last optimizer rewrite, so
    /// the wand's slot should offer one-click undo instead of the wand.
    pub fn prompt_optimize_undo_available(&self) -> bool {
        self.prompt_optimize_undo
            .as_ref()
            .is_some_and(|undo| self.input == undo.after)
    }

    /// How many user messages this tile itself has sent — the ↑/↓ recall source.
    pub fn sent_prompt_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| matches!(i.as_ref(), ChatItem::UserMessage { .. }))
            .count()
    }

    /// The `steps_from_end`-th sent user message of this tile (0 = newest).
    /// Empty when out of range.
    pub fn peek_sent_prompt(&self, steps_from_end: usize) -> String {
        let mut seen = 0usize;
        for item in self.items.iter().rev() {
            if let ChatItem::UserMessage { text, .. } = item.as_ref() {
                if seen == steps_from_end {
                    return text.clone();
                }
                seen += 1;
            }
        }
        String::new()
    }

    /// A sent user message's text by its item key (menu → fork target). Empty
    /// when the row is gone — the caller treats that as a stale menu click.
    pub(super) fn peek_sent_prompt_key(&self, key: usize) -> String {
        for item in &self.items {
            if let ChatItem::UserMessage { key: k, text, .. } = item.as_ref()
                && *k == key
            {
                return text.clone();
            }
        }
        String::new()
    }

    pub fn has_messages(&self) -> bool {
        !self.items.is_empty()
    }
    pub fn has_queue_rows(&self) -> bool {
        !self.queue_rows.is_empty()
    }
    pub fn has_variants(&self) -> bool {
        self.variants.len() > 1
    }
    pub fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }
    pub fn tasks_progress(&self) -> String {
        format!(
            "{}/{}",
            self.tasks.iter().filter(|t| t.done()).count(),
            self.tasks.len()
        )
    }
    pub fn has_tile_agents(&self) -> bool {
        !self.tile_agents.is_empty()
    }
    /// The Agents header's summary: the live-row count, and how many of those
    /// rows are waiting on a person. A finished run is not the header's news —
    /// the rows themselves say "Done".
    pub fn tile_agents_summary(&self) -> String {
        let running = self
            .tile_agents
            .iter()
            .filter(|agent| agent.is_running)
            .count();
        let waiting = self
            .tile_agents
            .iter()
            .filter(|agent| agent.needs_attention)
            .count();
        match (running, waiting) {
            (0, 0) => format!("{} done", self.tile_agents.len()),
            (1, 0) => "1 running".to_string(),
            (running, 0) => format!("{running} running"),
            (running, waiting) => format!("{running} running · {waiting} need you"),
        }
    }
    pub fn has_tasks_or_agents(&self) -> bool {
        self.has_tasks() || self.has_tile_agents()
    }
    pub fn has_context(&self) -> bool {
        self.context_text.is_some()
    }
    /// Display-only name for the composer pill: the segment after the last '/'.
    pub fn selected_model_short(&self) -> String {
        match &self.selected_model {
            Some(m) => m.rsplit_once('/').map(|(_, s)| s).unwrap_or(m).to_string(),
            None => String::new(),
        }
    }

    pub(super) fn set_input_direct(&mut self, text: String) {
        if self
            .prompt_optimize_undo
            .as_ref()
            .is_some_and(|undo| undo.after != text)
        {
            self.prompt_optimize_undo = None;
        }
        self.suppress_history_reset = true;
        self.input = text;
        self.suppress_history_reset = false;
    }

    /// A draft edit from the composer: typing past the rewritten text drops the
    /// undo affordance, because one click would otherwise discard those edits.
    pub fn set_input_from_user(&mut self, text: String) {
        if self
            .prompt_optimize_undo
            .as_ref()
            .is_some_and(|undo| undo.after != text)
        {
            self.prompt_optimize_undo = None;
        }
        self.input = text;
        self.reset_history();
    }

    pub(super) fn update_context_text(&mut self) {
        let total = self
            .token_order
            .last()
            .map(|id| self.tokens_by_message[id])
            .unwrap_or(0);
        self.context_frac = if total > 0 && self.context_limit > 0 {
            (total as f32 / self.context_limit as f32).clamp(0., 1.)
        } else {
            0.
        };
        self.context_text = if total <= 0 {
            None
        } else if self.context_limit > 0 {
            Some(format!(
                "{}% · {} / {}",
                format_percent(total as f64 * 100.0 / self.context_limit as f64),
                format_tokens(total),
                format_tokens(self.context_limit)
            ))
        } else {
            Some(format!("{} tok", format_tokens(total)))
        };
    }

    fn update_context_limit(&mut self, store: &Store) {
        let limits = store.context_limit_by_model.clone();
        self.apply_context_limit(&limits);
    }

    /// Re-derives the context window from the model catalogue's limits for the
    /// chat's last used model. Called when the catalogue lands after the
    /// transcript (a restored chat), so the header readout never stays stuck
    /// on the limit-less `N tok` form.
    pub(super) fn apply_context_limit(&mut self, limits: &HashMap<String, i64>) {
        self.context_limit = self
            .last_used_model
            .as_ref()
            .and_then(|key| lookup_context_limit(limits, key))
            .unwrap_or(0);
        self.update_context_text();
    }

    fn meta_for(&self, message_id: Option<&String>) -> String {
        message_id
            .and_then(|id| self.meta_by_message.get(id))
            .cloned()
            .unwrap_or_default()
    }

    fn created_at_for(&self, message_id: Option<&String>) -> i64 {
        message_id
            .and_then(|id| self.created_by_message.get(id))
            .copied()
            .unwrap_or(0)
    }

    fn find_item_index(&self, item_id: &str) -> Option<usize> {
        self.items.iter().position(|i| i.matches_id(item_id))
    }

    // ---- SSE transcript building ----

    pub fn on_message_updated(&mut self, data: &serde_json::Value, store: &Store) {
        let Some(info) = data.get("info") else { return };
        let (Some(id), Some(role)) = (
            info.get("id").and_then(serde_json::Value::as_str),
            info.get("role").and_then(serde_json::Value::as_str),
        ) else {
            return;
        };
        let id = id.to_string();
        // the stream re-sends the same info snapshot constantly: guard every
        // per-event insert so an unchanged snapshot costs no allocation
        if self.role_by_message.get(&id).map(String::as_str) != Some(role) {
            self.role_by_message.insert(id.clone(), role.to_string());
        }
        if let Some(ms) = info
            .pointer("/time/created")
            .and_then(serde_json::Value::as_i64)
            && self.created_by_message.get(&id).copied() != Some(ms)
        {
            self.created_by_message.insert(id.clone(), ms);
        }
        if role != "assistant" {
            return;
        }
        let provider = info
            .get("providerID")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let model = info
            .get("modelID")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !provider.is_empty() && !model.is_empty() {
            let next = format!("{provider}/{model}");
            if self.last_used_model.as_deref() != Some(next.as_str()) {
                self.last_used_model = Some(next);
                self.update_context_limit(store);
            }
        }
        if let Some(meta) = build_meta(info) {
            // the stream re-sends the same info snapshot constantly: skip the
            // item walk (and the make_mut deep-copy it does per text part)
            // unless the label actually moved
            if self.meta_by_message.get(&id).map(String::as_str) != Some(meta.as_str())
                && let Some(items) = self.meta_items(&id)
            {
                for key in items {
                    if let Some(index) = self.find_item_index(&key)
                        && let ChatItem::AssistantText { meta_label, .. } =
                            Arc::make_mut(&mut self.items[index])
                    {
                        *meta_label = meta.clone();
                    }
                }
                self.meta_by_message.insert(id.clone(), meta);
            }
        }
        let total = read_token_total(info);
        if total > 0 && self.tokens_by_message.get(&id).copied() != Some(total) {
            if self.tokens_by_message.insert(id.clone(), total).is_none() {
                self.token_order.push(id);
            }
            self.update_context_text();
        }
    }

    /// Item keys of assistant text parts belonging to a message (for meta refresh).
    fn meta_items(&self, message_id: &str) -> Option<Vec<String>> {
        // rebuilt from key_by_part: parts of this message were recorded when their text item was added
        let prefix = format!("{message_id}:");
        Some(
            self.key_by_part
                .iter()
                .filter(|(part_id, _)| part_id.starts_with(&prefix))
                .map(|(_, item_id)| item_id.clone())
                .collect(),
        )
    }

    /// Applies a `message.part.updated` event; returns whether anything the
    /// transcript shows actually changed — the caller skips the repaint when
    /// the stream re-sends an unchanged part.
    /// Folds a re-read transcript into the rows already drawn, after events
    /// were missed. Starts at the turn of the last message this tile knows:
    /// everything before it was complete. The transcript may be older than a
    /// frame that arrived meanwhile, so it only ever adds: text never shrinks
    /// and a settled tool never goes back to running.
    pub(super) fn catch_up(
        &mut self,
        messages: &[crate::oc::StoredMessage],
        store: &Store,
    ) -> bool {
        let known = messages
            .iter()
            .rposition(|m| m.role == "assistant" && self.role_by_message.contains_key(&m.id))
            .unwrap_or(0);
        let start = messages
            .iter()
            .take(known + 1)
            .rposition(|m| m.role == "user")
            .unwrap_or(0);
        let mut changed = false;
        for message in messages.iter().skip(start) {
            self.on_message_updated(&serde_json::json!({"info": message.info}), store);
            if message.role != "assistant" {
                continue;
            }
            for part in &message.parts {
                if self.part_is_ahead(part) {
                    continue;
                }
                changed |= self.on_part_updated(&serde_json::json!({"part": part}));
            }
        }
        changed
    }

    /// Whether the drawn row already holds as much as this stored part. Step
    /// parts draw the turn's status, which a transcript cannot know.
    fn part_is_ahead(&self, part: &serde_json::Value) -> bool {
        let word = |key| part.get(key).and_then(serde_json::Value::as_str);
        let (Some(id), Some(kind)) = (word("id"), word("type")) else {
            return true;
        };
        let prefix = match kind {
            "text" => "a",
            "reasoning" => "r",
            "tool" => "t",
            "step-start" | "step-finish" => return true,
            _ => return false,
        };
        let Some(index) = self.find_item_index(&format!("{prefix}{id}")) else {
            return false;
        };
        match self.items[index].as_ref() {
            ChatItem::AssistantText { text, .. } | ChatItem::Reasoning { text, .. } => {
                text.len() >= word("text").unwrap_or("").len()
            }
            ChatItem::Tool(tool) => matches!(
                tool.status,
                crate::harness::ToolStatus::Completed | crate::harness::ToolStatus::Failed
            ),
            _ => false,
        }
    }

    pub fn on_part_updated(&mut self, data: &serde_json::Value) -> bool {
        let Some(part) = data.get("part") else {
            return false;
        };
        let Some(id) = part.get("id").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let part_type = part
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let message_id = part
            .get("messageID")
            .and_then(serde_json::Value::as_str)
            .map(String::from);

        // user parts are rendered locally at send time; stream echoes are skipped
        if let Some(mid) = &message_id
            && self.role_by_message.get(mid).map(String::as_str) == Some("user")
        {
            return false;
        }

        match part_type {
            "text" => {
                let item_id = format!("a{id}");
                // one scan answers both "exists?" and "where?": the push path
                // reuses the index instead of scanning the list a second time
                let index = match self.find_item_index(&item_id) {
                    Some(index) => index,
                    None => {
                        let item = ChatItem::AssistantText {
                            key: id.to_string(),
                            text: String::new(),
                            meta_label: self.meta_for(message_id.as_ref()),
                            created_ms: self.created_at_for(message_id.as_ref()),
                        };
                        self.items.push(Arc::new(item));
                        if let Some(mid) = &message_id {
                            self.key_by_part.insert(format!("{mid}:{id}"), item_id);
                        }
                        self.items.len() - 1
                    }
                };
                let text = part
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                // compare through the Arc first: make_mut on an item the render
                // snapshot still holds deep-copies the whole text just to
                // conclude "unchanged"
                if let ChatItem::AssistantText { text: t, .. } = self.items[index].as_ref()
                    && t == text
                {
                    return false;
                }
                match Arc::make_mut(&mut self.items[index]) {
                    ChatItem::AssistantText { text: t, .. } => {
                        *t = text.to_string();
                        true
                    }
                    _ => false,
                }
            }
            "reasoning" => {
                let item_id = format!("r{id}");
                let index = match self.find_item_index(&item_id) {
                    Some(index) => index,
                    None => {
                        self.items.push(Arc::new(ChatItem::Reasoning {
                            key: id.to_string(),
                            text: String::new(),
                        }));
                        self.items.len() - 1
                    }
                };
                let text = part
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if let ChatItem::Reasoning { text: t, .. } = self.items[index].as_ref()
                    && t == text
                {
                    return false;
                }
                match Arc::make_mut(&mut self.items[index]) {
                    ChatItem::Reasoning { text: t, .. } => {
                        *t = text.to_string();
                        true
                    }
                    _ => false,
                }
            }
            "tool" => {
                let item_id = format!("t{id}");
                let index = match self.find_item_index(&item_id) {
                    Some(index) => index,
                    None => {
                        let tool_name = part
                            .get("tool")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        self.items.push(Arc::new(ChatItem::Tool(ToolItem {
                            part_id: id.to_string(),
                            tool: tool_name.into(),
                            status: crate::harness::ToolStatus::Pending,
                            title: tool_name.into(),
                            file_path: String::new(),
                            diff: None,
                            numstat: None,
                            is_error: false,
                            error_preview: String::new(),
                            details: ToolDetails::default(),
                            state_sig: None,
                        })));
                        self.items.len() - 1
                    }
                };
                let Some(state) = part.get("state") else {
                    return true;
                };
                let sig = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    state.hash(&mut hasher);
                    hasher.finish()
                };
                if let ChatItem::Tool(t) = self.items[index].as_ref()
                    && t.state_sig == Some(sig)
                {
                    return false;
                }

                {
                    let tool = match Arc::make_mut(&mut self.items[index]) {
                        ChatItem::Tool(tool) => tool,
                        _ => return false,
                    };
                    let before = tool.clone();
                    apply_tool_state(state, tool);
                    apply_tool_metadata(state, tool);
                    tool.state_sig = Some(sig);
                    *tool != before
                }
            }
            "file" => {
                let item_id = format!("i{id}");
                if self.find_item_index(&item_id).is_some() {
                    return false;
                }
                if let (Some(url), Some(file_name)) = (
                    part.get("url").and_then(serde_json::Value::as_str),
                    part.get("filename").and_then(serde_json::Value::as_str),
                ) && let Some(png) = decode_data_url(url)
                {
                    self.items.push(Arc::new(ChatItem::Image {
                        key: id.to_string(),
                        file_name: file_name.into(),
                        png: Arc::new(png),
                        created_ms: self.created_at_for(message_id.as_ref()),
                    }));
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Appends to a part the stream is growing (`message.part.delta`). The
    /// frame carries the length the row must reach, so a row that is not the
    /// one the stream built — a fetched transcript, a dropped frame — refuses
    /// the delta instead of splicing text nobody produced: the next full
    /// snapshot repairs it. Returns whether the transcript changed.
    pub fn on_part_delta(&mut self, data: &serde_json::Value) -> bool {
        let Some(part) = data.get("part") else {
            return false;
        };
        let Some(id) = part.get("id").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let Some(delta) = part.get("delta").and_then(serde_json::Value::as_str) else {
            return false;
        };
        if delta.is_empty() {
            return false;
        }
        let message_id = part
            .get("messageID")
            .and_then(serde_json::Value::as_str)
            .map(String::from);
        // user parts are rendered locally at send time; stream echoes are skipped
        if let Some(mid) = &message_id
            && self.role_by_message.get(mid).map(String::as_str) == Some("user")
        {
            return false;
        }
        let reasoning = match part.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => false,
            Some("reasoning") => true,
            _ => return false,
        };
        let expected = part
            .get("length")
            .and_then(serde_json::Value::as_u64)
            .map(|length| length as usize);
        let item_id = format!("{}{id}", if reasoning { "r" } else { "a" });
        let index = match self.find_item_index(&item_id) {
            Some(index) => {
                let len = match self.items[index].as_ref() {
                    ChatItem::AssistantText { text, .. } | ChatItem::Reasoning { text, .. } => {
                        text.len()
                    }
                    _ => return false,
                };
                // the length is the contract: a row this delta does not fit
                // belongs to a different text, so it is left for the snapshot
                if expected.is_some_and(|expected| len + delta.len() != expected) {
                    return false;
                }
                index
            }
            None => {
                // the row is created only when this delta is the whole text so
                // far; anything else waits for the snapshot that carries it
                if expected.is_some_and(|expected| expected != delta.len()) {
                    return false;
                }
                if reasoning {
                    self.items.push(Arc::new(ChatItem::Reasoning {
                        key: id.to_string(),
                        text: delta.to_string(),
                    }));
                } else {
                    self.items.push(Arc::new(ChatItem::AssistantText {
                        key: id.to_string(),
                        text: delta.to_string(),
                        meta_label: self.meta_for(message_id.as_ref()),
                        created_ms: self.created_at_for(message_id.as_ref()),
                    }));
                }
                if let Some(mid) = &message_id {
                    self.key_by_part.insert(format!("{mid}:{id}"), item_id);
                }
                return true;
            }
        };
        match Arc::make_mut(&mut self.items[index]) {
            ChatItem::AssistantText { text, .. } | ChatItem::Reasoning { text, .. } => {
                text.push_str(delta);
                true
            }
            _ => false,
        }
    }

    pub fn on_part_removed(&mut self, data: &serde_json::Value) {
        let id = data
            .get("partID")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                data.get("part")
                    .and_then(|p| p.get("id"))
                    .and_then(serde_json::Value::as_str)
            })
            .map(String::from);
        let Some(id) = id else { return };
        if let Some(index) = self
            .items
            .iter()
            .position(|i| i.matches_part_id(id.as_str()))
        {
            self.items.remove(index);
        }
    }

    pub fn on_todos_updated(&mut self, data: &serde_json::Value) -> bool {
        let had_tasks = !self.tasks.is_empty();
        let known: Vec<String> = self.tasks.iter().map(|t| t.content.clone()).collect();
        self.tasks.clear();
        let Some(todos) = data.get("todos").and_then(serde_json::Value::as_array) else {
            return false;
        };
        for todo in todos {
            let Some(content) = todo.get("content").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if content.is_empty() {
                continue;
            }
            let status = TaskStatus::from_wire(
                todo.get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("pending"),
            );
            self.tasks.push(TaskItem {
                content: content.into(),
                status,
            });
        }
        // Only a newly arrived list (or a list carrying new items) springs the
        // flyout; a status-only tick must not reopen a flyout the user closed.
        if !self.tasks.is_empty()
            && (!had_tasks || self.tasks.iter().any(|t| !known.contains(&t.content)))
        {
            self.flyout_spring = self.flyout_spring.wrapping_add(1);
        }
        !self.tasks.is_empty()
    }

    /// Rebuild the transcript from stored messages (chat reopen / restore).
    pub fn restore(&mut self, messages: &[StoredMessage], store: &Store, next_key: &mut usize) {
        let mut todos: Option<Vec<TaskItem>> = None;
        for msg in messages {
            self.role_by_message
                .insert(msg.id.clone(), msg.role.clone());
            self.created_by_message
                .insert(msg.id.clone(), msg.created_ms);
            if let Some(meta) = build_meta(&msg.info) {
                self.meta_by_message.insert(msg.id.clone(), meta);
            }
            if msg.role == "assistant" {
                let provider = msg
                    .info
                    .get("providerID")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let model = msg
                    .info
                    .get("modelID")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if !provider.is_empty() && !model.is_empty() {
                    self.last_used_model = Some(format!("{provider}/{model}"));
                    self.update_context_limit(store);
                }
                let total = read_token_total(&msg.info);
                if total > 0
                    && self
                        .tokens_by_message
                        .insert(msg.id.clone(), total)
                        .is_none()
                {
                    self.token_order.push(msg.id.clone());
                }
            }
            if msg.role == "user" {
                // A user message's text and files draw as one bubble, so no
                // separate image rows are pushed for the files.
                let mut text = String::new();
                let mut attachments = Vec::new();
                for part in &msg.parts {
                    match part.get("type").and_then(serde_json::Value::as_str) {
                        Some("text") => {
                            if let Some(chunk) =
                                part.get("text").and_then(serde_json::Value::as_str)
                            {
                                text.push_str(chunk);
                            }
                        }
                        Some("file") => {
                            if let Some(attachment) = user_attachment(part, *next_key) {
                                attachments.push(attachment);
                                *next_key += 1;
                            }
                        }
                        _ => {}
                    }
                }
                if !text.is_empty() || !attachments.is_empty() {
                    self.items.push(Arc::new(ChatItem::UserMessage {
                        key: *next_key,
                        text,
                        created_ms: msg.created_ms,
                        attachments,
                    }));
                    *next_key += 1;
                }
                continue;
            }
            for part in &msg.parts {
                let (Some(id), Some(part_type)) = (
                    part.get("id").and_then(serde_json::Value::as_str),
                    part.get("type").and_then(serde_json::Value::as_str),
                ) else {
                    continue;
                };
                match part_type {
                    "text" => {
                        let text = part
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let item_id = format!("a{id}");
                        self.items.push(Arc::new(ChatItem::AssistantText {
                            key: id.into(),
                            text: text.into(),
                            meta_label: self.meta_for(Some(&msg.id)),
                            created_ms: msg.created_ms,
                        }));
                        self.key_by_part
                            .insert(format!("{}:{}", msg.id, id), item_id);
                    }
                    "reasoning" => {
                        let text = part
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        self.items.push(Arc::new(ChatItem::Reasoning {
                            key: id.into(),
                            text,
                        }));
                    }
                    "tool" => {
                        let tool_name = part
                            .get("tool")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        let mut tool = ToolItem {
                            part_id: id.into(),
                            tool: tool_name.into(),
                            status: crate::harness::ToolStatus::Pending,
                            title: tool_name.into(),
                            file_path: String::new(),
                            diff: None,
                            numstat: None,
                            is_error: false,
                            error_preview: String::new(),
                            details: ToolDetails::default(),
                            state_sig: None,
                        };
                        if let Some(state) = part.get("state") {
                            apply_tool_state(state, &mut tool);
                            apply_tool_metadata(state, &mut tool);
                            use std::hash::{Hash, Hasher};
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            state.hash(&mut hasher);
                            tool.state_sig = Some(hasher.finish());
                        }
                        if tool_name == "todowrite" {
                            todos = todos_from_part(part);
                        }
                        self.items.push(Arc::new(ChatItem::Tool(tool)));
                    }
                    "file" => {
                        if let Some(url) = part.get("url").and_then(serde_json::Value::as_str) {
                            let file_name = part
                                .get("filename")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("image.png");
                            match decode_data_url(url) {
                                Some(png) => self.items.push(Arc::new(ChatItem::Image {
                                    key: id.into(),
                                    file_name: file_name.into(),
                                    png: Arc::new(png),
                                    created_ms: msg.created_ms,
                                })),
                                None => self.items.push(Arc::new(ChatItem::SystemNote {
                                    key: *next_key,
                                    text: format!("Attachment: {file_name}"),
                                    is_error: false,
                                })),
                            }
                            *next_key += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(todos) = todos {
            self.tasks.extend(todos);
        }
        self.update_context_text();
    }
}

/// Turn a stored `file` part into the attachment chip the user bubble draws.
/// A data URL supplies both bytes and media type; any other URL still keeps
/// the file's name visible (an empty byte buffer means "no preview").
fn user_attachment(part: &serde_json::Value, key: usize) -> Option<AttachmentItem> {
    let url = part.get("url").and_then(serde_json::Value::as_str)?;
    let file_name = part
        .get("filename")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("attachment")
        .to_string();
    let (mime, data) = decode_attachment_data_url(url)
        .unwrap_or_else(|| ("application/octet-stream".to_string(), Vec::new()));
    Some(AttachmentItem {
        file_name,
        mime,
        data: Arc::new(data),
        key,
    })
}

#[cfg(test)]
mod tool_part_tests {
    use super::*;
    use serde_json::json;

    /// The live `todo.updated` frame writes typed task rows, so the flyout's
    /// progress count and spinner read the enum the harness's word parsed into.
    #[test]
    fn a_live_todo_batch_writes_typed_task_rows() {
        let mut tile = ChatTile::new("tile".into(), None, None, None);
        let spring = tile.on_todos_updated(&json!({
            "todos": [
                { "content": "write the test", "status": "in_progress" },
                { "content": "land the change", "status": "completed" },
                { "content": "drop the stale plan", "status": "cancelled" },
                { "content": "read the diff", "status": "blocked" },
            ],
        }));
        assert!(spring, "a non-empty live batch springs the flyout");
        let statuses: Vec<TaskStatus> = tile.tasks.iter().map(|task| task.status).collect();
        assert_eq!(
            statuses,
            vec![
                TaskStatus::InProgress,
                TaskStatus::Completed,
                TaskStatus::Cancelled,
                TaskStatus::Pending,
            ],
            "every wire word lands on its typed variant, unknown ones as pending"
        );
        assert_eq!(
            tile.tasks_progress(),
            "2/4",
            "the header counts the completed and the cancelled task as done"
        );
    }

    #[test]
    fn a_fresh_todo_batch_springs_once_per_arrival() {
        let mut tile = ChatTile::new("tile".into(), None, None, None);
        tile.on_todos_updated(&json!({
            "todos": [
                { "content": "write the test", "status": "in_progress" },
                { "content": "land the change", "status": "pending" },
            ]
        }));
        assert_eq!(
            tile.flyout_spring, 1,
            "the first live batch bumps the spring"
        );
        // A status-only update of the same list leaves the spring untouched.
        tile.on_todos_updated(&json!({
            "todos": [
                { "content": "write the test", "status": "completed" },
                { "content": "land the change", "status": "in_progress" },
            ]
        }));
        assert_eq!(tile.flyout_spring, 1, "status-only ticks do not re-spring");
        // An empty batch followed by a fresh list springs again.
        tile.on_todos_updated(&json!({ "todos": [] }));
        tile.on_todos_updated(&json!({
            "todos": [{ "content": "write the test", "status": "pending" }]
        }));
        assert_eq!(tile.flyout_spring, 2, "a fresh batch springs again");
    }
}

#[cfg(test)]
mod context_limit_tests {
    use super::*;

    #[test]
    fn a_late_model_catalog_unlocks_the_context_percentage() {
        let mut tile = ChatTile::new("t1".to_string(), None, None, None);
        tile.last_used_model = Some("anthropic/claude-late".to_string());
        tile.tokens_by_message.insert("m1".into(), 100_000);
        tile.token_order.push("m1".into());

        let mut empty_limits = HashMap::new();
        tile.apply_context_limit(&empty_limits);
        assert_eq!(tile.context_text.as_deref(), Some("100.0k tok"));

        empty_limits.insert("anthropic/claude-late".to_string(), 200_000);
        tile.apply_context_limit(&empty_limits);
        assert_eq!(tile.context_limit, 200_000);
        assert!((tile.context_frac - 0.5).abs() < 0.001);
        assert!(
            tile.context_text
                .as_deref()
                .is_some_and(|text| text.starts_with("50%")),
            "the readout carries the percentage once the limit is known: {:?}",
            tile.context_text
        );
    }
}
