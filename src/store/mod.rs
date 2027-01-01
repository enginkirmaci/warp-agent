//! The full application state: workspaces, servers, the shared tile grid,
//! transcripts, queues, permissions, questions and subagent tracking. A 1:1
//! port of MainViewModel + ChatTileViewModel + the ChatItems model.

use crate::harness::{HarnessId, TaskStatus, ToolStatus};
use crate::oc::{self, CommandInfo, ModelInfo, StoredMessage};
// the store's event intake is public, so its event type is reachable from here
pub use crate::oc::UiEvent;
use crate::settings::{AppSettings, SessionComposerChoice, UiState, WorkspaceState};
// the stage's arrangement is read through the store, so its type travels with
// the module that answers it
pub use crate::settings::ChatLayout;
mod flow;
// the impl Store continuation modules, one per section
mod alerts;
mod chat_flow;
mod events;
mod items;
mod notes;
mod parsing;
mod permissions;
mod prompt_optimize;
mod prompt_optimize_worker;
mod prompt_template_worker;
mod runs;
mod runtime;
mod sessions;
mod sidebar;
#[cfg(test)]
mod stream_tests;
mod streaming;
mod tile;
mod worktree_worker;
use crate::theme::{self, AccentColors, FontTokens};
use chrono::{Local, TimeZone};
pub use flow::*;
use gpui::prelude::*;
use gpui::{App, Context, Entity};
pub use items::*;
use items::{MAX_AUTO_RETRY, PromptPayload, retry_backoff};
use parsing::fork_transcript;
pub use parsing::*;
pub use sidebar::*;
use sidebar::{session_recency, sort_workspaces, workspace_order_key};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
pub use tile::*;
use warpui_kit_platform::config::KeyMap;

pub(crate) use warp_agent_core::variant_rank;

pub const DEFAULT_MODEL_ENTRY: &str = "(server default)";
pub const DEFAULT_VARIANT_ENTRY: &str = "(default)";
pub const DEFAULT_AGENT_ENTRY: &str = "(default build)";
pub const DRAFT_TITLE: &str = "New chat";

/// What the composer's worktree toggle and restore affordance read for a
/// tile. The branch name is carried for restore and probes; the composer
/// never displays it.
#[derive(Clone, Debug, Default)]
pub struct WorktreeView {
    pub visible: bool,
    pub enabled: bool,
    pub branch: String,
    pub locked: bool,
    pub creating: bool,
    /// The checkout's folder is gone: the chat offers a restore instead of
    /// sending.
    pub missing: bool,
}

/// One linked worktree of a repository, as the sidebar nests it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub folder: String,
    pub branch: String,
}

/// Where a chat runs when its workspace is a linked worktree: the repository
/// it belongs to, the branch checked out there, and the worktree's folder.
/// The tile head names this instead of the workspace name, and a click copies
/// `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeIdentity {
    pub repo: String,
    pub branch: String,
    pub path: String,
}

/// What the Settings server row reads for one harness: the runtime owns the
/// process, so the GUI shows its reported state and never an adapter of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessServerView {
    /// The runtime reports the harness ready.
    pub live: bool,
    /// A start/stop request is in flight or the runtime reports it starting.
    pub connecting: bool,
    /// The word the row shows: ready, starting, stopped, unavailable, disabled.
    pub state: String,
    /// The runtime's last named failure for this harness, if any.
    pub error: Option<String>,
}

/// One harness row from the runtime status snapshot.
#[derive(Clone, Debug, Default)]
struct RuntimeHarness {
    state: String,
}

/// The title a draft's branch name derives from: the chat's own title when it
/// has one, else the first line the user typed.
fn draft_title(tile: &ChatTile) -> String {
    let title = tile.title.trim();
    if !title.is_empty() && title != DRAFT_TITLE {
        return title.to_string();
    }
    tile.input.lines().next().unwrap_or("").trim().to_string()
}

/// The repository a checkout sits in: the nearest ancestor that still exists
/// and carries a `.git`. The checkout itself is gone whenever this runs.
fn repository_of(folder: &str) -> Option<std::path::PathBuf> {
    std::path::Path::new(folder)
        .ancestors()
        .skip(1)
        .find(|ancestor| ancestor.join(".git").exists())
        .map(|ancestor| ancestor.to_path_buf())
}

/// Minimum spacing between stream-driven repaints; 10 fps is plenty for
/// streaming text and keeps a busy turn off the compositor's frame rate.
const STREAM_REPAINT_INTERVAL: Duration = Duration::from_millis(100);

/// How many parent links a subagent lineage walk follows before treating the
/// chain as malformed. A real tree is shallow; a cycle must not hang the store.
const MAX_LINEAGE_DEPTH: usize = 64;

/// ["(default)"] plus the model's variants — a tile's picker list. Stays at
/// the bare sentinel until the server's model list lands (ModelsLoaded) or
/// the model is a real key present in `variants_by_model`.
fn variant_list_for(
    variants_by_model: &HashMap<String, Vec<String>>,
    model: &Option<String>,
) -> Vec<String> {
    let mut variants = vec![DEFAULT_VARIANT_ENTRY.to_string()];
    if let Some(m) = model
        && let Some(vs) = variants_by_model.get(m)
    {
        variants.extend(vs.iter().cloned());
    }
    variants
}

/// A session's own model + variant, read from its last assistant message —
/// an old chat reopens with these instead of the global seeds. None when the
/// chat has no assistant reply yet (or the message predates model metadata).
fn session_chat_settings(messages: &[StoredMessage]) -> Option<(String, Option<String>)> {
    let info = &messages.iter().rev().find(|m| m.role == "assistant")?.info;
    let provider = info.get("providerID").and_then(serde_json::Value::as_str)?;
    let model = info.get("modelID").and_then(serde_json::Value::as_str)?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let variant = info
        .get("variant")
        .and_then(serde_json::Value::as_str)
        .map(String::from);
    Some((format!("{provider}/{model}"), variant))
}

/// The model's top-tier variant, for the "always highest variant" default.
fn highest_variant(variants: &[String]) -> Option<String> {
    variants.iter().max_by_key(|v| variant_rank(v)).cloned()
}

/// The variants one harness/model pair reports; empty until that harness's
/// catalog lands (or when the model has no tiers).
fn variants_for_entry(model_infos: &[ModelInfo], harness: &HarnessId, model: &str) -> Vec<String> {
    model_infos
        .iter()
        .find(|entry| &entry.harness == harness && entry.key == model)
        .map(|entry| entry.variants.clone())
        .unwrap_or_default()
}

/// The tile's `@`-mention token: the last `@` that starts a token (text start
/// or right after whitespace) with no whitespace between it and the end.
/// Returns the byte index of the `@` and the query typed after it.
pub fn at_token_start(text: &str) -> Option<(usize, String)> {
    let byte_at = text.rfind('@')?;
    if text.is_char_boundary(byte_at) {
        let prev = text[..byte_at].chars().next_back();
        if prev.is_none_or(|c| c.is_whitespace())
            && !text[byte_at + 1..].chars().any(char::is_whitespace)
        {
            return Some((byte_at, text[byte_at + 1..].to_string()));
        }
    }
    None
}

/// `/name args` → `(name, args)` when `name` matches a server command or
/// skill. The template expansion is the server's job (POST
/// /session/{id}/command), so the composer, history and transcript keep the
/// short `/name args` form — no whole skill files pasted into prompts.
pub fn parse_slash_command(text: &str, commands: &[CommandInfo]) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(pos) => (&rest[..pos], rest[pos..].trim()),
        None => (rest, ""),
    };
    // Match a command by `name` first, then a skill by its `name` or its
    // harness skill `id` (so `/my-skill` works even when its display name is
    // "My Skill" or differs from the id).
    if let Some(entry) = commands.iter().find(|c| c.name == name) {
        Some((entry.name.clone(), args.to_string()))
    } else if commands
        .iter()
        .any(|c| c.source == "skill" && c.skill_id.as_deref() == Some(name))
    {
        Some((name.to_string(), args.to_string()))
    } else {
        None
    }
}

pub fn format_tokens(tokens: i64) -> String {
    if tokens < 1000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{:.1$}k", tokens as f64 / 1000.0, 1)
            .trim_end_matches(".0")
            .to_string()
    } else {
        let v = tokens as f64 / 1_000_000.0;
        if (v * 100.0).fract().abs() < f64::EPSILON {
            format!("{:.2}M", v)
                .trim_end_matches("00")
                .trim_end_matches('.')
                .to_string()
        } else {
            format!("{:.2}M", v).trim_end_matches('0').to_string()
        }
    }
}

pub fn format_percent(value: f64) -> String {
    if value >= 10.0 {
        format!("{:.0}", value)
    } else {
        let s = format!("{:.1}", value);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn format_duration(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if secs < 1.0 {
        format!("{} ms", elapsed.as_millis())
    } else if secs < 60.0 {
        format!("{:.0}s", secs)
    } else {
        format!("{}m {:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
    }
}

pub fn from_ms(ms: i64) -> Option<chrono::DateTime<Local>> {
    if ms > 0 {
        Local.timestamp_millis_opt(ms).single()
    } else {
        None
    }
}

pub fn message_time_label(created_ms: i64) -> String {
    from_ms(created_ms)
        .map(|at| {
            if at.date_naive() == Local::now().date_naive() {
                at.format("%H:%M").to_string()
            } else {
                at.format("%d %b %H:%M").to_string()
            }
        })
        .unwrap_or_default()
}

/// The local calendar day a stamp falls on, keyed for grouping: two stamps
/// answer the same key exactly when they are the same day. A missing stamp (see
/// [`ChatItem::created_ms`]) answers `None`, so it never opens a day.
pub fn local_day(ms: i64) -> Option<String> {
    from_ms(ms).map(|at| at.format("%Y-%m-%d").to_string())
}

/// The label a transcript's day rule draws: "Today", "Yesterday", or the date.
pub fn day_label(ms: i64) -> String {
    let Some(at) = from_ms(ms) else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let day = at.date_naive();
    if day == today {
        "Today".into()
    } else if today.pred_opt() == Some(day) {
        "Yesterday".into()
    } else if at.format("%Y").to_string() == Local::now().format("%Y").to_string() {
        at.format("%-d %B").to_string()
    } else {
        at.format("%-d %B %Y").to_string()
    }
}

pub fn relative_time_label(updated_ms: i64) -> String {
    let Some(at) = from_ms(updated_ms) else {
        return String::new();
    };
    let now = Local::now();
    let span = now.signed_duration_since(at);
    if span.num_minutes() < 1 {
        "now".into()
    } else if span.num_hours() < 1 {
        format!("{}m", span.num_minutes())
    } else if span.num_days() < 1 {
        format!("{}h", span.num_hours())
    } else if span.num_days() < 7 {
        format!("{}d", span.num_days())
    } else if span.num_days() < 30 {
        format!("{}w", span.num_days() / 7)
    } else if span.num_days() < 365 {
        format!("{}mo", span.num_days() / 30)
    } else {
        format!("{}y", span.num_days() / 365)
    }
}

// ---- the store -----------------------------------------------------------

struct WorkspaceRuntime {
    /// live state of the workspace's event pump: drives the tile
    /// "reconnecting" pill and the amber gauge leg
    stream_status: oc::StreamStatus,
    /// latest /global/health answer; None until the first poll lands
    /// (salmon gauge leg while Some(false))
    healthy: Option<bool>,
}

#[derive(Clone)]
pub struct SubagentInfo {
    pub parent_session_id: String,
    pub agent: String,
}

/// A subagent chat the session list named. The sidebar lists only top-level
/// chats, so a parent's Agents section is where a finished subagent transcript
/// stays reachable; this row carries the ordering the listing gave it.
#[derive(Clone, Debug)]
pub struct SubagentChat {
    pub session_id: String,
    pub parent_session_id: String,
    pub updated_ms: i64,
}

/// One live chat in the title bar's running panel, worded for display. The
/// chip shows the only job's title when one runs; the panel lists every job
/// in started order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningJob {
    /// Stable id for the row (also the probe selector): "chat:<session id>".
    pub key: String,
    /// The chat's title, e.g. "Fix the login bug".
    pub title: String,
    /// The workspace the chat belongs to.
    pub detail: Option<String>,
}

/// One row of the title bar's running panel: a live chat, or a run under it.
/// The panel and the flyout draw the same tree; only the root differs, so a
/// nested run is never invisible from the one surface a person can find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelRow {
    /// "chat:<id>" or "run:<id>": also the row's probe selector.
    pub key: String,
    pub title: String,
    /// The workspace, when the window holds more than one.
    pub detail: Option<String>,
    /// How far under the chat the row sits; 0 is the chat itself.
    pub depth: usize,
    /// Running / Needs you / Done, the design's word for the state.
    pub status: String,
    pub is_subagent: bool,
    pub needs_attention: bool,
}

pub struct Store {
    pub settings: AppSettings,
    pub ui: UiState,
    pub accent: AccentColors,
    pub fonts: FontTokens,
    pub tool_tips_visible: bool,
    /// warp-flow's door as the Flow sheet sees it: the board, the moving runs
    /// and this person's answers and run actions. Fed through the app's own
    /// Flow event pump by the GUI's own Flow runtime; the sheet only reads it.
    pub flow: FlowData,

    pub workspaces: Vec<WorkspaceItem>,
    pub selected_workspace: Option<String>, // folder path
    pub sessions: Vec<SessionItem>,         // the selected workspace's sidebar mirror
    pub models: Vec<String>,
    pub agents: Vec<String>,
    pub running_agents: Vec<RunningAgentItem>,

    pub open_tiles: Vec<ChatTile>,
    pub focused_tile: Option<String>, // tile key
    /// Monotonic counter claimed whenever a tile or window popover opens:
    /// tiles compare it against the epoch they last saw so one popover opening
    /// closes every other tile's picker/flyout.
    pub overlay_epoch: u64,

    pub is_server_running: bool,
    pub auto_allow: bool,
    pub is_settings_open: bool,
    /// The rail's About section: the family table, not a chat surface.
    pub is_about_open: bool,
    /// the destructive menu row the user armed; the window shows Confirm
    pub menu_armed: Option<String>,
    pub show_restore_prompt: bool,
    pub restore_prompt_text: String,
    /// A door client asked warp-agent to come forward (Warp Station's
    /// worktree "Chat here", "Open in Warp", a second launch). The window
    /// takes the request once and clears it.
    focus_requested: bool,

    pub sidebar_shown_width: f32,
    pub sidebar_visible: bool,

    pub next_key: usize,
    pub next_tile_key: usize,

    // event handling maps (MainViewModel fields)
    /// The GUI-owned worker for repository probes and git worktrees.
    worktree_tx: async_channel::Sender<worktree_worker::WorktreeCommand>,
    /// The GUI-owned worker for the Settings prompt-template manager.
    prompt_template_tx: async_channel::Sender<prompt_template_worker::PromptTemplateCommand>,
    /// The settled prompt-template state the Settings skill manager reads.
    prompt_template_loaded: Option<prompt_template_worker::PromptTemplateLoaded>,
    /// Active composer prompt optimizations, keyed by tile key.
    prompt_optimizes: HashMap<String, PendingPromptOptimize>,
    /// Monotonic token for one optimizer request; late outcomes compare it.
    next_prompt_optimize: u64,
    /// Runtime-reported harness metadata (status snapshot `harnesses`): the GUI
    /// reads Start/Stop state from here, never from an in-process adapter.
    runtime_harnesses: BTreeMap<HarnessId, RuntimeHarness>,
    /// Harnesses with a start/stop request in flight, plus the runtime's last
    /// named failure for one.
    harness_pending: HashSet<HarnessId>,
    harness_errors: BTreeMap<HarnessId, String>,
    client: Option<crate::client::ClientSender>,
    client_runtime: Option<crate::client::ClientRuntime>,
    runtime_tx: async_channel::Sender<RuntimeOutcome>,
    runtime_rx: async_channel::Receiver<RuntimeOutcome>,
    runtime_runs: HashMap<String, RuntimeRun>,
    runtime_tile_runs: HashMap<String, String>,
    runtime_latest_run_by_tile: HashMap<String, String>,
    runtime_session_runs: HashMap<String, String>,
    runtime_session_workspace: HashMap<String, String>,
    /// Workspaces/sessions previously named by a runtime status snapshot (or
    /// runtime run mapping). Only these are pruned when a later snapshot omits
    /// them; pure GUI presentation workspaces (General/ui.json/open-workspace)
    /// stay until a runtime snapshot has actually owned them.
    runtime_origin_workspaces: HashSet<String>,
    runtime_origin_sessions: HashSet<String>,
    /// Sessions the runtime snapshot marked external (Flow); their events are
    /// filtered out of the GUI chat/run stream while the Flow sheet owns them.
    runtime_external_sessions: HashSet<String>,
    /// External sessions explicitly opened as debug tiles through the door's
    /// `open-session` command. They keep their external ownership and stay out
    /// of the sidebar and persisted open-session restore, but their live
    /// harness events reach the open tile.
    revealed_external_sessions: HashSet<String>,
    /// Unexpected-loss recovery: ensure the headless host (production: shared
    /// kit companion ensure; probes inject a closure).
    runtime_ensure: Option<RuntimeEnsure>,
    runtime_ensuring: bool,
    runtime_ensure_attempts: u32,
    /// Graceful host shutdown is intentional and must never be auto-restarted.
    runtime_intentional_shutdown: bool,
    /// Recovered terminal runs already surfaced (once per durable run id).
    runtime_recovered_runs: HashSet<String>,
    /// Recovered terminal notes waiting for an open chat's transcript tile.
    /// Each note keeps its durable run id so it is persisted as handled only
    /// once the note is actually applied to that tile.
    runtime_recovered_notes: HashMap<String, Vec<RecoveredNote>>,
    /// Durable run ids whose terminal outcome was already observed/applied
    /// (terminal run-state or an applied recovery detail). Active runs and
    /// transcript loads never mark a run seen, so a run active at disconnect
    /// can still recover when its terminal snapshot arrives.
    runtime_seen_runs: HashSet<String>,
    /// Sessions whose runtime transcript request is already in flight.
    runtime_opening_sessions: HashSet<String>,
    runtime_attached: bool,
    /// Snapshot reconciliation gate: live Push and Ask events are buffered in
    /// wire order until the fresh settings/status/asks/runs (fast state)
    /// snapshot is applied, then replayed (never dropped/reordered). The
    /// models/agents catalogues are deliberately outside this gate: they are
    /// fetched afterwards on their own worker.
    runtime_reconciling: bool,
    runtime_pending_events: Vec<RuntimeBufferedEvent>,
    runtime_replaying_pushes: bool,
    /// The independent initial catalogue fetch (models then agents) is in
    /// flight; its two answers are tracked so a probe can wait for a
    /// deterministic attach. Never gates live events.
    runtime_catalogs_in_flight: bool,
    runtime_catalogs_models: bool,
    runtime_catalogs_agents: bool,
    /// Last runtime settings/ask failure, surfaced by the UI/tests.
    pub last_runtime_error: Option<String>,
    /// The UI's end of the Flow client on the GUI's own background runtime.
    /// Commands are non-blocking sends; every answer comes back on the Flow
    /// event lane, never through the agent `UiEvent` pump.
    flow_tx: crate::flow::FlowSender,
    /// The GUI-owned Flow runtime while the app runs; probes that drive their
    /// own client leave it absent.
    flow_runtime: Option<crate::flow_runtime::FlowRuntime>,
    runtimes: HashMap<String, WorkspaceRuntime>,
    workspace_by_session: HashMap<String, String>,
    title_by_session: HashMap<String, String>,
    pending_by_session: HashMap<String, Vec<PermissionItem>>,
    pending_questions_by_session: HashMap<String, Vec<QuestionItem>>,
    tile_by_session: HashMap<String, String>, // session id → tile key
    turn_start_by_session: HashMap<String, Instant>,
    user_stopped_by_session: HashSet<String>,
    /// Sessions whose current turn the person stopped or steered: the
    /// harness's own abort error ("Aborted", "Step interrupted") is expected
    /// chatter, not a transcript error. Cleared when a new prompt dispatches.
    quiet_stop_by_session: HashSet<String>,
    /// last prompt per session, replayed when a turn dies retryable
    last_prompt_by_session: HashMap<String, PromptPayload>,
    /// Draft tiles whose first prompt is on the wire before any run-state has
    /// named its session. A second Enter keeps its text in the composer while
    /// the flag is set instead of starting a second session.
    prompt_in_flight: HashSet<String>,
    /// Accepted draft prompts still waiting for run-state to name their
    /// session, keyed by durable run id. A terminal run that never named a
    /// session rolls the draft back from here and clears the in-flight flag.
    pending_draft_runs: HashMap<String, PendingPrompt>,
    /// Run ids a newer prompt dispatch has already superseded: a late
    /// terminal/idle frame for them must not clear the new prompt's run state
    /// or drain the next queued entry.
    runtime_superseded_runs: HashSet<String>,
    /// Prompts whose `run-prompt` answer was lost with the connection.
    unconfirmed_prompts: Vec<PendingPrompt>,
    /// Open transcripts missed events and are re-read with the next snapshot.
    runtime_refresh_due: bool,
    runtime_resync_scheduled: bool,
    /// Saved open chats this launch has not tiled yet. They stay saved: the
    /// grid being empty so far is not the person having closed them.
    unrestored_sessions: HashSet<String>,
    /// Restore was pressed: the last launch's chats open as they turn up.
    restore_accepted: bool,
    /// Chats a removed workspace is deleting. They stay out of every snapshot
    /// unless their delete fails.
    removing_sessions: HashSet<String>,
    /// The MCP master switch as the running servers last saw it.
    mcp_master_applied: bool,
    /// Chats whose current turn reported an error nothing will retry.
    failed_turns: HashSet<String>,
    /// Sessions whose queue an explicit plain Stop parked. Only an explicit
    /// Steer (or the next user send) resumes automatic draining.
    drain_parked_by_session: HashSet<String>,
    /// Sessions being cancelled on behalf of Steer rather than plain Stop;
    /// their completion drains the steered front entry.
    steer_requested_by_session: HashSet<String>,
    /// A terminal run-state consumed the user-stop flag before the harness
    /// idle arrived; the later turn-duration note still says "stopped in".
    stopped_note_by_session: HashSet<String>,
    /// sessions whose turn died retryable; their next session.idle re-sends
    retry_due_by_session: HashSet<String>,
    /// Chats whose automatic resend is waiting out its pause, with the timer's
    /// token: a timer whose token is gone was cancelled.
    retry_timer_by_session: HashMap<String, usize>,
    /// The one evolving "connection lost" note per workspace: (tile key, note
    /// key, last event). Drops within oc::RECONNECT_RESET_AFTER of the last
    /// event update that note in place (its count climbs) instead of stacking
    /// a new card per drop.
    reconnect_notes: HashMap<String, (String, usize, Instant)>,
    pub queue: Vec<QueueEntry>,
    running_by_session: HashSet<String>,
    /// The start order behind the title bar's running panel: session id →
    /// the sequence the chat began its run in. A key already live keeps its
    /// original position, so rows never reshuffle while a run is on.
    running_order: HashMap<String, u64>,
    running_seq: u64,
    /// Every catalog entry with its harness, including the two harnesses'
    /// same-named models; `models` stays the de-duplicated picker list.
    model_infos: Vec<ModelInfo>,
    /// Harnesses whose catalog came from a live server this session. A
    /// cache-loaded list still answers one door request with a refresh, so
    /// clients see real variants instead of the cache's empty ones.
    models_live: HashSet<HarnessId>,
    /// The harness whose settings refresh is waiting on `ModelsLoaded`; the
    /// Chat defaults refresh control spins until the event clears it.
    pub models_refreshing: Option<HarnessId>,
    variants_by_model: HashMap<String, Vec<String>>,
    context_limit_by_model: HashMap<String, i64>,
    subagent_by_session: HashMap<String, SubagentInfo>,
    /// parent session id → its known subagent chats, newest first. Kept from
    /// `session/list` (which still names children after they finish) so an
    /// open parent can offer them even though the sidebar cannot.
    subagent_chats: HashMap<String, Vec<SubagentChat>>,
    /// The composer's ↑ history, oldest first; one global list seeded from
    /// `prompt_history.jsonl` and appended there on every send (never written
    /// to `ui.json`).
    prompt_history: Vec<String>,
    /// Whether a workspace folder is a git repository, for the worktree
    /// toggle's visibility: filled by the worktree worker, cached per folder.
    repository_probes: HashMap<String, bool>,
    /// Folders with a repository probe in flight.
    repository_probing: HashSet<String>,
    /// The branch checked out at a probed workspace folder when that folder
    /// is in a repository's main checkout. A linked worktree keeps its own
    /// branch on [`WorktreeIdentity`]; a detached HEAD or plain folder has
    /// no entry here.
    branch_by_folder: HashMap<String, String>,
    /// Linked worktrees by their repository's main checkout, branch-sorted.
    worktrees_by_parent: HashMap<String, Vec<WorktreeEntry>>,
    /// Every linked-worktree folder: its own row is hidden, and it never
    /// offers a worktree of its own.
    worktree_folders: HashSet<String>,
    /// when the last coalesced stream repaint ran; None = never
    stream_repaint_last: Option<Instant>,
    /// a deferred stream repaint is already scheduled
    stream_repaint_scheduled: bool,
    /// tiles whose transcript changed since the last stream flush; flushed
    /// as per-tile revision bumps, never as a store-level notify
    stream_dirty: Vec<String>,
    /// reused checkout dummy for `with_tile` — hot stream events would
    /// otherwise build a throwaway ChatTile each
    tile_placeholder: Option<ChatTile>,
    /// A message with no tile to land in (a launch-time error, a note for a
    /// workspace whose chat never opened), held for the window to draw as a
    /// banner. `(text, is_error)`; the window takes and clears it.
    pending_banner: Option<(String, bool)>,
    /// A press on a transcript picture: `(file name, png)` for the window to
    /// draw at full size. A one-shot like the banner — the opened view belongs
    /// to the window, not here, and the bytes are the tile's own `Arc`, so the
    /// press copies nothing.
    pending_image_preview: Option<(String, Arc<Vec<u8>>)>,
    /// The silent-agent alert service: the toast stack (newest last, capped;
    /// the window overlay renders it and the per-second tick expires it) plus
    /// the desktop/chime routing. `push_alert` calls into it.
    pub notices: crate::notices::Notices,
    /// Last focus state the 1 Hz tick observed, for the alert gate; `None`
    /// before the first observation reads as focused, so a launch that starts
    /// on screen does not open with bubbles and bells.
    window_focused: Option<bool>,

    // ---- composer suggestions (/commands, @files) ----
    /// The workspace's server commands + skills, keyed by workspace folder
    /// path; filled from the runtime and refreshed when a slash menu opens.
    pub commands: HashMap<String, Vec<CommandInfo>>,
    /// Workspace keys whose command list is in flight (the menu says loading
    /// until the answer lands, instead of the false "no server commands").
    commands_loading: HashSet<String>,
    /// Draft tiles whose first runtime-owned session is being created for a
    /// slash-command catalog or a draft slash command.
    runtime_draft_creating: HashSet<String>,
    /// Draft slash command waiting for that session: tile key → (name, args).
    runtime_pending_draft_command: HashMap<String, (String, String)>,
    /// The workspace's configured MCP server names, keyed by workspace folder
    /// path; filled from the runtime's `mcp_list` answer. Drives the composer's
    /// MCP toggle.
    pub mcp_names: HashMap<String, Vec<String>>,
    /// Workspace folder paths whose MCP servers the user keeps disconnected;
    /// re-asserted with runtime disconnects after every server (re)start.
    pub mcp_disabled: HashSet<String>,
    /// Latest @-mention filename search answer (last request wins); the query
    /// rides along so a tile can tell stale answers from its current token.
    pub file_results: Option<FileSuggest>,
}

/// A live runtime event buffered while snapshot reconciliation is in flight.
pub enum RuntimeBufferedEvent {
    Push(serde_json::Value),
    Ask {
        action: String,
        frame: serde_json::Value,
    },
}

/// The fast half of the protocol-4 snapshots, fetched on one worker: settings
/// then status (so external ownership is known before filtering), subscribe
/// before the asks/runs fetches, and runs last (newest-first). Live Push/Ask
/// events are buffered by the Store until this bundle is applied. The models
/// and agents catalogues are deliberately absent: they are fetched afterwards
/// on an independent worker and delivered as
/// `RuntimeOutcome::Models`/`Agents`, so a cold or failing harness cannot hold
/// this state hostage.
pub struct RuntimeSnapshots {
    pub subscribe: Result<serde_json::Value, crate::client::ClientError>,
    pub settings: Result<serde_json::Value, crate::client::ClientError>,
    pub status: Result<serde_json::Value, crate::client::ClientError>,
    pub asks: Result<serde_json::Value, crate::client::ClientError>,
    pub runs: Result<serde_json::Value, crate::client::ClientError>,
}

/// Headless-host ensure used after unexpected CLI loss.
pub type RuntimeEnsure = std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// One runtime prompt currently mapped from tile -> durable run and session.
#[derive(Clone, Debug, Default)]
struct RuntimeRun {
    tile_key: String,
    session: Option<String>,
    workspace: Option<String>,
    /// The durable run has reported (or was snapshotted as) a terminal state.
    terminal: bool,
}

/// One recovered terminal note queued for a closed-but-visible chat. It is
/// consumed when the chat's tile loads; only then does its run become
/// durably handled, so quitting with the chat still closed recovers it again.
#[derive(Clone, Debug)]
struct RecoveredNote {
    text: String,
    failed: bool,
    run: Option<String>,
}

/// The optimistic facts one `run-prompt` dispatch produced, carried on the
/// outcome lane so a rejection can roll the tile back to its pre-send state.
#[derive(Clone)]
struct PendingPrompt {
    /// The request as it was first sent, key included: an answer lost with the
    /// connection is asked for again, never submitted as a new turn.
    request: crate::client::RunPrompt,
    resends: u8,
    tile_key: String,
    session: Option<String>,
    user_key: Option<usize>,
    payload: PromptPayload,
    /// The payload and turn start a still-running session already had before
    /// this optimistic dispatch replaced them.
    prior_payload: Option<PromptPayload>,
    prior_turn_start: Option<Instant>,
    /// A queued entry was drained into this dispatch: a concurrent-busy
    /// rejection puts it back at the front of that session's queue.
    from_queue: bool,
    /// The run this dispatch replaced on the tile. A busy refusal must undo
    /// its superseded marker so the older run's terminal frame still drains
    /// the queue.
    previous_run: Option<String>,
    /// This dispatch came from an explicit Steer: a busy refusal restores the
    /// user-drain intent so the prompt is retried as soon as the turn ends.
    steer: bool,
}

/// One active composer prompt optimization.
struct PendingPromptOptimize {
    token: u64,
    draft: String,
    target: warp_agent_core::prompt_optimize::PromptTarget,
    config: prompt_optimize_worker::OptimizerRunConfig,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

/// One asynchronous protocol-4 result delivered back to the GPUI store.
#[allow(clippy::large_enum_variant)]
enum RuntimeOutcome {
    /// A removed workspace's chats were deleted; the ones that were not.
    WorkspaceChatsDeleted {
        path: String,
        deleted: Vec<String>,
        failed: Vec<(String, String)>,
    },
    /// An open chat's transcript, re-read after events were missed.
    TranscriptRefresh {
        session_id: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Prompt {
        prompt: PendingPrompt,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Settings {
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Models {
        result: Result<serde_json::Value, crate::client::ClientError>,
        /// Part of the attach/reconnect catalogue fetch rather than an
        /// explicit refresh: it must not clear or overwrite a refresh the
        /// person started while it was in flight.
        initial: bool,
    },
    Agents {
        result: Result<serde_json::Value, crate::client::ClientError>,
        /// Set alongside the models outcome's `initial` flag: part of the
        /// attach/reconnect catalogue fetch, not a person's explicit refresh.
        initial: bool,
    },
    AskReply {
        kind: &'static str,
        id: String,
        is_auto: bool,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Cancelled {
        run: String,
        session: Option<String>,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Interrupted {
        session: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Transcript {
        session_id: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Deleted {
        session_id: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    RunDetail {
        run: String,
        session: String,
        state: String,
        fallback_error: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Snapshots {
        snapshots: RuntimeSnapshots,
    },
    Ensure {
        result: Result<(), String>,
    },
    /// One GUI-owned worker result (currently the worktree worker) applied on
    /// the UI thread like any other store event.
    UiEvent(UiEvent),
    /// One composer prompt-optimizer worker result.
    PromptOptimize {
        tile_key: String,
        token: u64,
        outcome: prompt_optimize_worker::PromptOptimizeOutcome,
    },
    /// The prompt-template worker settled a read/write/reset/open.
    PromptTemplateLoaded {
        id: String,
        content: String,
        customized: bool,
    },
    /// The prompt-template worker could not finish an operation.
    PromptTemplateFailed {
        error: String,
    },
    /// One protocol-4 harness/catalog/control call's answer.
    Call {
        call: RuntimeCall,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
}

/// Which store action one protocol-4 call answers. Carried back on the outcome
/// lane so the UI thread applies the answer (never on the worker thread).
enum RuntimeCall {
    Rename {
        session_id: String,
        title: String,
    },
    Commands {
        ws_key: String,
    },
    FindFiles {
        ws_key: String,
        query: String,
    },
    Compact {
        session_id: String,
    },
    Command {
        session_id: String,
    },
    McpNames {
        ws_key: String,
    },
    McpToggle {
        ws_key: String,
        disabling: bool,
    },
    HarnessStart {
        harness: HarnessId,
    },
    HarnessStop {
        harness: HarnessId,
    },
    DraftSession {
        tile_key: String,
        harness: HarnessId,
        workspace: Option<String>,
    },
}

/// A /find/file answer as delivered to the @ mention menu.
pub struct FileSuggest {
    pub ws_key: String,
    pub query: String,
    pub paths: Vec<String>,
}

impl Store {
    fn build(cx: &mut App, flow_tx: crate::flow::FlowSender) -> Entity<Self> {
        // The protocol-4 snapshot fills settings/models immediately after
        // attach: the GUI reads no settings.json and no local model cache.
        let settings = AppSettings::default();
        let mut ui = UiState::load();
        let fonts = theme::active_tokens();
        let auto_allow = settings.auto_allow_always.unwrap_or(true);

        if ui.workspaces.is_empty()
            && let Some(folder) = ui.folder.clone().filter(|f| !f.trim().is_empty())
        {
            ui.workspaces.insert(
                0,
                WorkspaceState {
                    path: normalize_dir(&folder),
                    ..Default::default()
                },
            );
        }

        let mut startup_models = vec![DEFAULT_MODEL_ENTRY.to_string()];
        let model_infos = Vec::new();
        let (runtime_tx_init, runtime_rx_init) = async_channel::unbounded();
        let worktree_tx = worktree_worker::spawn(runtime_tx_init.clone());
        let prompt_template_tx = prompt_template_worker::spawn(runtime_tx_init.clone());
        let variants_by_model = HashMap::new();
        let context_limit_by_model = HashMap::new();
        if let Some(model) = settings
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            && !startup_models.iter().any(|known| known == model)
        {
            startup_models.push(model.to_string());
        }

        let mut store = Self {
            settings: settings.clone(),
            ui: ui.clone(),
            accent: theme::accent_colors(),
            fonts,
            tool_tips_visible: settings.show_tooltips,
            flow: FlowData::default(),
            workspaces: Vec::new(),
            selected_workspace: None,
            sessions: Vec::new(),
            models: startup_models,
            agents: vec![DEFAULT_AGENT_ENTRY.into()],
            running_agents: Vec::new(),
            open_tiles: Vec::new(),
            focused_tile: None,
            overlay_epoch: 0,
            is_server_running: false,
            auto_allow,
            is_settings_open: false,
            is_about_open: false,
            menu_armed: None,
            show_restore_prompt: false,
            restore_prompt_text: String::new(),
            focus_requested: false,
            sidebar_shown_width: ui
                .sidebar_width
                .unwrap_or(theme::SIDEBAR_DEFAULT_WIDTH as f64)
                .clamp(
                    theme::SIDEBAR_MIN_WIDTH as f64,
                    theme::SIDEBAR_MAX_WIDTH as f64,
                ) as f32,
            sidebar_visible: ui.sidebar_visible.unwrap_or(true),
            next_key: 1,
            next_tile_key: 1,
            worktree_tx,
            prompt_template_tx,
            prompt_template_loaded: None,
            prompt_optimizes: HashMap::new(),
            next_prompt_optimize: 1,
            runtime_harnesses: BTreeMap::new(),
            harness_pending: HashSet::new(),
            harness_errors: BTreeMap::new(),
            client: None,
            client_runtime: None,
            runtime_tx: runtime_tx_init,
            runtime_rx: runtime_rx_init,
            runtime_runs: HashMap::new(),
            runtime_tile_runs: HashMap::new(),
            runtime_latest_run_by_tile: HashMap::new(),
            runtime_session_runs: HashMap::new(),
            runtime_session_workspace: HashMap::new(),
            runtime_origin_workspaces: HashSet::new(),
            runtime_origin_sessions: HashSet::new(),
            runtime_external_sessions: HashSet::new(),
            revealed_external_sessions: HashSet::new(),
            runtime_ensure: None,
            runtime_ensuring: false,
            runtime_ensure_attempts: 0,
            runtime_intentional_shutdown: false,
            runtime_recovered_runs: HashSet::new(),
            runtime_recovered_notes: HashMap::new(),
            // Runs already handled by an earlier GUI process must not be
            // announced again as recovered results on this launch.
            runtime_seen_runs: ui.handled_runs.iter().cloned().collect(),
            runtime_opening_sessions: HashSet::new(),
            runtime_attached: false,
            runtime_reconciling: false,
            runtime_pending_events: Vec::new(),
            runtime_replaying_pushes: false,
            runtime_catalogs_in_flight: false,
            runtime_catalogs_models: false,
            runtime_catalogs_agents: false,
            last_runtime_error: None,
            flow_tx,
            flow_runtime: None,
            runtimes: HashMap::new(),
            workspace_by_session: HashMap::new(),
            title_by_session: HashMap::new(),
            pending_by_session: HashMap::new(),
            pending_questions_by_session: HashMap::new(),
            tile_by_session: HashMap::new(),
            turn_start_by_session: HashMap::new(),
            user_stopped_by_session: HashSet::new(),
            quiet_stop_by_session: HashSet::new(),
            last_prompt_by_session: HashMap::new(),
            prompt_in_flight: HashSet::new(),
            pending_draft_runs: HashMap::new(),
            runtime_superseded_runs: HashSet::new(),
            unconfirmed_prompts: Vec::new(),
            runtime_refresh_due: false,
            runtime_resync_scheduled: false,
            unrestored_sessions: HashSet::new(),
            restore_accepted: false,
            removing_sessions: HashSet::new(),
            mcp_master_applied: settings.mcp_disabled,
            failed_turns: HashSet::new(),
            drain_parked_by_session: HashSet::new(),
            steer_requested_by_session: HashSet::new(),
            stopped_note_by_session: HashSet::new(),
            retry_due_by_session: HashSet::new(),
            retry_timer_by_session: HashMap::new(),
            reconnect_notes: HashMap::new(),
            queue: Vec::new(),
            running_by_session: HashSet::new(),
            running_order: HashMap::new(),
            running_seq: 0,
            model_infos,
            models_live: HashSet::new(),
            models_refreshing: None,
            variants_by_model,
            context_limit_by_model,
            subagent_by_session: HashMap::new(),
            subagent_chats: HashMap::new(),
            prompt_history: crate::prompt_history::load(
                &crate::paths::AppPaths::prompt_history_file(),
            ),
            repository_probes: HashMap::new(),
            repository_probing: HashSet::new(),
            branch_by_folder: HashMap::new(),
            worktrees_by_parent: HashMap::new(),
            worktree_folders: HashSet::new(),
            stream_repaint_last: None,
            stream_repaint_scheduled: false,
            stream_dirty: Vec::new(),
            tile_placeholder: None,
            pending_banner: None,
            pending_image_preview: None,
            notices: crate::notices::Notices::default(),
            window_focused: None,
            commands: HashMap::new(),
            commands_loading: HashSet::new(),
            runtime_draft_creating: HashSet::new(),
            runtime_pending_draft_command: HashMap::new(),
            file_results: None,
            mcp_names: HashMap::new(),
            mcp_disabled: ui.mcp_disabled_workspaces.iter().cloned().collect(),
        };

        // normalize stored workspace paths: fs::canonicalize can leak the
        // Windows verbatim `\\?\` prefix into stored workspaces, which explorer
        // and Windows Terminal reject
        for ws in &mut store.ui.workspaces {
            ws.path = normalize_dir(&ws.path);
        }

        // ensure the General workspace exists and leads the list
        let general_path = crate::paths::AppPaths::general_workspace_path()
            .to_string_lossy()
            .to_string();
        if !store.ui.workspaces.iter().any(|w| w.path == general_path) {
            store.ui.workspaces.insert(
                0,
                WorkspaceState {
                    path: general_path.clone(),
                    ..Default::default()
                },
            );
        } else if store.ui.workspaces[0].path != general_path {
            let index = store
                .ui
                .workspaces
                .iter()
                .position(|w| w.path == general_path)
                .unwrap();
            let general = store.ui.workspaces.remove(index);
            store.ui.workspaces.insert(0, general);
        }
        // favorites are workspace paths only (chats use pins), so drop
        // everything that is not a known workspace path
        let workspace_paths: HashSet<String> =
            store.ui.workspaces.iter().map(|w| w.path.clone()).collect();
        store
            .ui
            .favorites
            .retain(|key, _| workspace_paths.contains(key));

        sort_workspaces(&mut store.ui.workspaces, &store.ui.favorites);

        // saved open-tile ids of chats that no longer exist could never restore
        for ws in &mut store.ui.workspaces {
            ws.open_sessions.retain(|id| ws.sessions.contains(id));
        }
        store.unrestored_sessions = store
            .ui
            .workspaces
            .iter()
            .flat_map(|w| w.open_sessions.iter().cloned())
            .collect();

        store.workspaces = store
            .ui
            .workspaces
            .clone()
            .into_iter()
            .map(|state| WorkspaceItem::new(state, &store.ui.favorites))
            .collect();
        // Every launch starts with the sections folded: an open section is a
        // transient view choice (and auto-connects its server), never a
        // startup state, so a saved flag is ignored here.
        for ws in &mut store.workspaces {
            ws.set_expanded(false);
        }
        for ws in &store.workspaces {
            for sid in &ws.state.sessions {
                store
                    .workspace_by_session
                    .insert(sid.clone(), ws.folder_path().to_string());
            }
        }

        // Seed the Settings skill manager with the on-disk template state.
        store.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Read);
        cx.new(|_| store)
    }

    /// A store with no attached runtime: source unit tests drive the state
    /// machine through the production event handlers without starting any
    /// runtime, door or network lane.
    #[cfg(test)]
    pub(crate) fn new_unattached_for_test(
        cx: &mut App,
        flow_tx: crate::flow::FlowSender,
    ) -> Entity<Self> {
        Self::build(cx, flow_tx)
    }

    // ---- seeds / persistence ----

    pub fn seed_model(&self) -> Option<String> {
        self.ui
            .model
            .clone()
            .or_else(|| self.settings.default_model.clone())
    }

    /// The model keys one harness lists, in load order. The settings picker
    /// scopes its rows to the harness the segmented control shows; the
    /// merged `models` list cannot distinguish the two catalogs.
    pub fn model_keys_for(&self, harness: &HarnessId) -> Vec<String> {
        if !self.harness_enabled(harness) {
            return Vec::new();
        }
        self.model_infos
            .iter()
            .filter(|model| &model.harness == harness)
            .map(|model| model.key.clone())
            .collect()
    }

    /// The selectable model keys for a harness in the picker's order: provider
    /// then name, case-folded, deduped. The composer's model picker and the
    /// wheel's step read this one list, so a click and a tick can never land
    /// on different catalog entries.
    pub fn model_choices_for(&self, harness: &HarnessId) -> Vec<String> {
        let mut models: Vec<String> = self
            .model_keys_for(harness)
            .into_iter()
            .filter(|model| {
                let model = model.trim();
                !model.is_empty() && !model.starts_with('(')
            })
            .collect();
        models.sort_by(|a, b| {
            warpui_kit_picker::model_provider(a)
                .to_lowercase()
                .cmp(&warpui_kit_picker::model_provider(b).to_lowercase())
                .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
        });
        models.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        models
    }

    /// The variants one harness/model pair reports. Empty until that
    /// harness's catalog lands (or when the model has no tiers), which the
    /// settings Variant picker explains instead of showing an empty list.
    pub fn variants_for(&self, harness: &HarnessId, model: &str) -> Vec<String> {
        if !self.harness_enabled(harness) {
            return Vec::new();
        }
        variants_for_entry(&self.model_infos, harness, model)
    }

    /// Whether this session read a harness's catalog from its backend, as
    /// opposed to replaying the on-disk cache. The settings Variant picker
    /// uses it to tell "this model has no tiers" apart from "the catalog has
    /// not been read yet" — a cache entry written by an older backend keeps
    /// its empty variant list until a live load replaces it.
    pub fn models_are_live(&self, harness: &HarnessId) -> bool {
        self.models_live.contains(harness)
    }

    pub fn seed_variant(&self) -> Option<String> {
        // the composer's last pick outranks the Settings default, exactly as
        // `seed_agent` below works: writing `ui.variant` on every pick and
        // never reading it meant the chosen tier silently reverted to the
        // Settings default on the next launch
        self.ui
            .variant
            .clone()
            .or_else(|| self.settings.default_variant.clone())
    }
    pub fn seed_agent(&self) -> Option<String> {
        self.ui
            .agent
            .clone()
            .or_else(|| self.settings.default_agent.clone())
    }

    pub fn save_state(&mut self) {
        self.ui.active_workspace = self.selected_workspace.clone();
        self.ui.mcp_disabled_workspaces = {
            let mut paths: Vec<String> = self.mcp_disabled.iter().cloned().collect();
            paths.sort();
            paths
        };
        self.persist_tiles();
        self.persist_drafts();
        // persist_tiles (and most mutations) write the runtime WorkspaceItems;
        // ui.workspaces is the mirror that actually gets serialized, so copy
        // the persisted fields back before saving
        // a folder the host named is kept like one opened here, or its star and
        // open chats would not survive a relaunch
        for item in &self.workspaces {
            if !self
                .ui
                .workspaces
                .iter()
                .any(|ws| ws.path == item.folder_path())
            {
                self.ui.workspaces.push(item.state.clone());
            }
        }
        for ws in &mut self.ui.workspaces {
            if let Some(item) = self.workspaces.iter().find(|i| i.folder_path() == ws.path) {
                ws.sessions = item.state.sessions.clone();
                ws.active_session = item.state.active_session.clone();
                ws.open_sessions = item.state.open_sessions.clone();
                ws.collapsed = item.state.collapsed;
            }
        }
        self.ui.save();
    }

    /// Merge open tiles' composer text over the saved draft map. Closing a
    /// tile keeps its draft (the chat lives on in the sidebar); drafts for
    /// sessions that no longer exist anywhere are dropped.
    fn persist_drafts(&mut self) {
        for tile in &self.open_tiles {
            let Some(sid) = &tile.session_id else {
                continue;
            };
            if tile.input.trim().is_empty() {
                self.ui.drafts.remove(sid);
            } else {
                self.ui.drafts.insert(sid.clone(), tile.input.clone());
            }
        }
        self.ui.drafts.retain(|sid, _| {
            self.tile_by_session.contains_key(sid)
                || self
                    .workspaces
                    .iter()
                    .any(|w| w.state.sessions.contains(sid))
        });
    }

    fn persist_tiles(&mut self) {
        for ws in &mut self.workspaces {
            let mut ids: Vec<String> = self
                .open_tiles
                .iter()
                // a background run's chat is never a tile the next launch
                // should restore
                .filter(|t| !t.background)
                .filter(|t| {
                    t.session_id
                        .as_ref()
                        .is_none_or(|sid| !self.revealed_external_sessions.contains(sid))
                })
                .filter_map(|t| t.session_id.clone())
                .filter(|sid| {
                    self.workspace_by_session
                        .get(sid)
                        .map(|p| p == ws.folder_path())
                        .unwrap_or(false)
                })
                .collect();
            for id in &ws.state.open_sessions {
                if self.unrestored_sessions.contains(id) && !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            ws.state.open_sessions = ids;
        }
        if let Some(focus_key) = self.focused_tile.clone() {
            let focus_session = self
                .tile_by_key(&focus_key)
                .and_then(|t| t.session_id.clone());
            if let Some(sid) = focus_session
                && !self.revealed_external_sessions.contains(&sid)
            {
                let owner = self.workspace_by_session.get(&sid).cloned();
                if let Some(ws) = self.selected_workspace_mut()
                    && owner.as_deref() == Some(ws.folder_path())
                {
                    ws.state.active_session = Some(sid);
                }
            }
        }
    }

    fn composer_choice(tile: &ChatTile) -> SessionComposerChoice {
        SessionComposerChoice {
            model: tile.selected_model.clone(),
            variant: tile.selected_variant.clone(),
            agent: tile.selected_agent.clone(),
        }
    }

    pub fn persist_composer(&mut self) {
        let focused = self.focused_tile.clone();
        self.persist_composer_for(focused.as_deref());
    }

    /// Writes the app-wide seeds from the focused tile (exactly as before) and
    /// the target tile's picks under its bound session id. `tile_key` can be a
    /// hovered tile whose picker changed without it holding focus.
    pub(super) fn persist_composer_for(&mut self, tile_key: Option<&str>) {
        let target_choice = tile_key
            .and_then(|key| self.tile_by_key(key))
            .map(Self::composer_choice);
        let (model, variant, agent) = {
            let tile = self.focused_tile();
            (
                tile.and_then(|t| t.selected_model.clone())
                    .filter(|m| m != DEFAULT_MODEL_ENTRY),
                tile.and_then(|t| t.selected_variant.clone())
                    .filter(|v| v != DEFAULT_VARIANT_ENTRY),
                tile.and_then(|t| t.selected_agent.clone())
                    .filter(|a| a != DEFAULT_AGENT_ENTRY),
            )
        };
        let mut changed =
            self.ui.model != model || self.ui.variant != variant || self.ui.agent != agent;
        self.ui.model = model;
        self.ui.variant = variant;
        self.ui.agent = agent;
        if let Some(choice) = target_choice
            && let Some(session) = tile_key
                .and_then(|key| self.tile_by_key(key))
                .and_then(|tile| tile.session_id.clone())
            && self.ui.composer_by_session.get(&session) != Some(&choice)
        {
            self.ui.composer_by_session.insert(session, choice);
            changed = true;
        }
        if changed {
            self.ui.save();
        }
    }

    /// Snapshots a bound tile's current composer picks under its session. Used
    /// when a draft first becomes a session and on a bound send, so a choice
    /// made before the session existed still survives the next relaunch.
    pub(super) fn remember_session_composer(&mut self, session: &str) {
        let Some(tile_key) = self.tile_by_session.get(session).cloned() else {
            return;
        };
        let Some(choice) = self.tile_by_key(&tile_key).map(Self::composer_choice) else {
            return;
        };
        if self.ui.composer_by_session.get(session) != Some(&choice) {
            self.ui
                .composer_by_session
                .insert(session.to_string(), choice);
            self.ui.save();
        }
    }

    /// Persists one durable run id whose recovered note reached an open tile
    /// (or whose terminal frame was observed live), so a later GUI process
    /// seeds it as already seen.
    pub(super) fn persist_handled_run(&mut self, run: &str) {
        if self.ui.remember_handled_run(run) {
            self.ui.save();
        }
    }

    // ---- composer suggestions (/commands, @files) ----

    /// Slash commands for the workspace a tile talks to (its own session's
    /// server, else the selected one). Empty when the server has none.
    pub fn tile_commands(&self, tile_key: &str) -> &[CommandInfo] {
        self.tile_net_key_or(tile_key)
            .and_then(|ws| self.commands.get(&ws).map(Vec::as_slice))
            .unwrap_or(&[])
    }

    /// Fire a /command refresh for the tile's workspace (menu open).
    pub fn refresh_commands(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        self.runtime_refresh_commands(tile_key, cx);
    }

    /// opencode's `/compact` is a TUI command, not part of `GET /command`.
    /// Keep it in the display list so the menu has it before the server
    /// answers; a server-provided `compact` (custom config) wins.
    fn ensure_local_opencode_commands(&mut self, ws: &str) {
        let entry = self.commands.entry(ws.to_string()).or_default();
        if !entry.iter().any(|command| command.name == "compact") {
            entry.push(CommandInfo {
                name: "compact".into(),
                name_lower: "compact".into(),
                description: "Compact older conversation history".into(),
                source: "local".into(),
                skill_id: None,
            });
        }
    }

    /// True while the tile's command list is still on the wire; the menu shows
    /// a loading row instead of claiming the server has none.
    pub fn tile_commands_loading(&self, tile_key: &str) -> bool {
        self.tile_net_key_or(tile_key)
            .is_some_and(|ws| self.commands_loading.contains(&ws))
    }

    /// opencode's on-demand compaction. The route needs a real model and a
    /// session with history; both are checked here so an empty chat never
    /// spends a model turn on a summary of nothing.
    pub(super) fn compact_opencode_session(
        &mut self,
        session_id: &str,
        args: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(tile_key) = self.tile_by_session.get(session_id).cloned() else {
            return;
        };
        if !args.is_empty() {
            self.tile_note(&tile_key, "Usage: /compact (no arguments)", true, cx);
            return;
        }
        let busy = self.running_by_session.contains(session_id);
        let (history, model) = match self.tile_by_key(&tile_key) {
            Some(tile) => (
                tile.items.iter().any(|item| {
                    matches!(
                        item.as_ref(),
                        ChatItem::UserMessage { .. } | ChatItem::AssistantText { .. }
                    )
                }),
                tile.selected_model
                    .clone()
                    .filter(|model| model != DEFAULT_MODEL_ENTRY)
                    .or_else(|| tile.last_used_model.clone()),
            ),
            None => return,
        };
        if busy {
            self.tile_note(&tile_key, "Wait for the current turn to finish.", true, cx);
            return;
        }
        if !history {
            self.tile_note(
                &tile_key,
                "Nothing to compact yet — send a message first.",
                true,
                cx,
            );
            return;
        }
        if model.is_none() {
            self.tile_note(&tile_key, "Pick a model before compacting.", true, cx);
            return;
        }
        self.runtime_compact_session(session_id, cx);
    }

    /// Fire a filename search for the tile's workspace (@ menu keystroke).
    pub fn search_files(&mut self, tile_key: &str, query: &str) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let harness = tile
            .session_id
            .as_deref()
            .map(|session| self.session_harness(session))
            .unwrap_or_else(|| tile.harness.clone());
        if let Some(ws) = self.tile_ws_key(tile_key) {
            self.runtime_find_files(ws, harness, query.to_string());
        }
    }

    /// The file-search answer a tile's menu should show right now: only when
    /// it answers this workspace's exact query (older answers don't count).
    pub fn file_results_for(&self, tile_key: &str, query: &str) -> Option<&Vec<String>> {
        let result = self.file_results.as_ref()?;
        if result.query == query
            && self.tile_ws_key(tile_key).as_deref() == Some(result.ws_key.as_str())
        {
            Some(&result.paths)
        } else {
            None
        }
    }

    /// Which workspace's server a tile talks to: its own session's workspace,
    /// or the selected one for drafts.
    pub fn tile_ws_key(&self, tile_key: &str) -> Option<String> {
        self.tile_by_key(tile_key)
            .and_then(|t| t.session_id.clone())
            .and_then(|sid| self.workspace_by_session.get(&sid).cloned())
            .or_else(|| self.draft_parent_workspace(tile_key))
    }

    /// The workspace an unsent draft will create its session on: its
    /// worktree once there is one, else the folder it was opened in.
    fn draft_workspace(&self, tile_key: &str) -> Option<String> {
        self.tile_by_key(tile_key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .or_else(|| self.draft_parent_workspace(tile_key))
    }

    /// The workspace a draft is filed under, before any worktree exists: the
    /// one it was opened in. The selection answers only for a draft older than
    /// any selection.
    fn draft_parent_workspace(&self, tile_key: &str) -> Option<String> {
        self.tile_by_key(tile_key)
            .and_then(|tile| tile.workspace.clone())
            .or_else(|| self.selected_workspace.clone())
    }

    /// What the composer's worktree toggle and restore affordance read for a
    /// tile. The branch name is carried for restore and probes; the composer
    /// never displays it.
    pub fn worktree_view(&self, tile_key: &str) -> WorktreeView {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return WorktreeView::default();
        };
        let parent_is_repository = self.draft_parent_workspace(tile_key).is_some_and(|folder| {
            self.repository_probes
                .get(&folder)
                .copied()
                .unwrap_or(false)
                // a linked worktree is not a place for another worktree
                && !self.worktree_folders.contains(&folder)
        });
        let worktree = tile.worktree.clone().unwrap_or_default();
        // offered on a draft in a repository, and kept afterwards so the chat
        // still shows where it runs
        let visible = worktree.enabled
            || worktree.folder.is_some()
            || (tile.session_id.is_none() && parent_is_repository);
        WorktreeView {
            visible,
            enabled: worktree.enabled || worktree.folder.is_some(),
            branch: worktree.branch,
            // once the worktree exists the choice is spent: the chat runs there
            locked: tile.session_id.is_some() || worktree.creating || worktree.folder.is_some(),
            creating: worktree.creating,
            missing: worktree.missing,
        }
    }

    /// The composer's worktree toggle: only a draft whose workspace is a git
    /// repository can turn it on.
    pub fn toggle_worktree(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(parent) = self.draft_parent_workspace(tile_key) else {
            return;
        };
        if !self
            .repository_probes
            .get(&parent)
            .copied()
            .unwrap_or(false)
        {
            return;
        }
        if self.worktree_folders.contains(&parent) {
            return;
        }
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        if tile.session_id.is_some()
            || tile
                .worktree
                .as_ref()
                .is_some_and(|worktree| worktree.creating || worktree.folder.is_some())
        {
            return;
        }
        let Some(tile) = self.tile_by_key_mut(tile_key) else {
            return;
        };
        let mut worktree = tile.worktree.clone().unwrap_or_default();
        worktree.enabled = !worktree.enabled;
        // the name is not asked for here: the first send derives it from the
        // prompt, and the kit appends a suffix when it is already taken
        tile.worktree = Some(worktree);
        self.repaint(cx);
    }

    /// Probes a folder once: the worktree toggle is hidden until the answer
    /// says the folder is a repository.
    fn probe_repository(&mut self, folder: &str) {
        if folder.trim().is_empty()
            || self.repository_probes.contains_key(folder)
            || !self.repository_probing.insert(folder.to_string())
        {
            return;
        }
        let _ = self
            .worktree_tx
            .try_send(worktree_worker::WorktreeCommand::Probe {
                folder: folder.to_string(),
            });
    }

    fn probe_selected_repository(&mut self) {
        if let Some(folder) = self.selected_workspace.clone() {
            self.probe_repository(&folder);
        }
    }

    /// The linked worktrees of a repository, branch-sorted: the sidebar nests
    /// their chats under the repository's row.
    pub fn worktrees_of(&self, parent: &str) -> Vec<WorktreeEntry> {
        self.worktrees_by_parent
            .get(parent)
            .cloned()
            .unwrap_or_default()
    }

    /// True once the folder's repository probe has answered (either way): the
    /// composer's worktree toggle waits for this rather than guessing.
    pub fn repository_known(&self, folder: &str) -> bool {
        self.repository_probes.contains_key(folder)
    }

    /// Whether the last repository probe found a git repository for the
    /// folder (false until it answers, and for a plain folder).
    pub fn is_repository_folder(&self, folder: &str) -> bool {
        self.repository_probes.get(folder).copied().unwrap_or(false)
    }

    /// Whether a folder is a linked worktree: its own row stays hidden.
    pub fn is_worktree_workspace(&self, folder: &str) -> bool {
        self.worktree_folders.contains(folder)
    }

    /// Starts a chat in a worktree the sidebar shows: the folder becomes a
    /// workspace first when nobody opened it yet.
    pub fn new_chat_in_folder(&mut self, folder: &str, cx: &mut Context<Self>) {
        if !self
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == folder)
        {
            self.install_workspace(folder, cx);
        }
        self.new_chat_for_workspace(folder, cx);
    }

    /// Restores a chat's missing checkout: the same branch at the same path,
    /// which is the one place an existing branch is attached.
    pub fn recreate_worktree(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let Some(worktree) = tile.worktree.clone() else {
            return;
        };
        let Some(folder) = worktree.folder.clone() else {
            return;
        };
        let Some(repo) = repository_of(&folder) else {
            self.tile_note(
                tile_key,
                "Could not find the repository this worktree belongs to.",
                true,
                cx,
            );
            return;
        };
        let _ = self
            .worktree_tx
            .try_send(worktree_worker::WorktreeCommand::Attach {
                tile_key: tile_key.to_string(),
                repo: repo.to_string_lossy().into_owned(),
                folder,
                branch: worktree.branch.clone(),
            });
        self.tile_note(
            tile_key,
            &format!("Restoring the worktree {}…", worktree.branch),
            false,
            cx,
        );
        self.repaint(cx);
    }

    /// A worktree chat needs its repository's row to sit under: install the
    /// main checkout when a linked worktree is already an open workspace.
    fn install_missing_repository(&mut self, root: &str, cx: &mut Context<Self>) {
        if self
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == root)
        {
            return;
        }
        let wants_parent = self.worktrees_by_parent.get(root).is_some_and(|children| {
            children.iter().any(|child| {
                self.workspaces
                    .iter()
                    .any(|workspace| workspace.folder_path() == child.folder)
            })
        });
        if wants_parent {
            self.install_workspace(root, cx);
        }
    }

    /// The MCP toggle's state for a tile: `(has servers, enabled)` — `has` is
    /// false when the workspace's server is down or has no `mcp` config, and
    /// the button renders dimmed. The settings master switch overrides.
    pub fn mcp_state(&self, tile_key: &str) -> (bool, bool) {
        let Some(ws_key) = self.tile_ws_key(tile_key) else {
            return (false, false);
        };
        let has = self
            .mcp_names
            .get(&ws_key)
            .is_some_and(|names| !names.is_empty());
        let on = has && !self.settings.mcp_disabled && !self.mcp_disabled.contains(&ws_key);
        (has, on)
    }

    /// The composer's MCP toggle: runtime-disconnects (or reconnects) every
    /// configured MCP server of the tile's workspace. Instant, touches no
    /// config file; the choice persists in ui.json and is re-asserted after
    /// every server (re)start. The settings master switch wins over it.
    pub fn toggle_mcp(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(ws_key) = self.tile_ws_key(tile_key) else {
            return;
        };
        if self.settings.mcp_disabled {
            self.announce("MCP is disabled for all workspaces in Settings.", true, cx);
            return;
        }
        let names = self.mcp_names.get(&ws_key).cloned().unwrap_or_default();
        if names.is_empty() {
            self.announce("No MCP servers configured for this workspace.", true, cx);
            return;
        }
        let disabling = !self.mcp_disabled.contains(&ws_key);
        let harness = self
            .tile_by_key(tile_key)
            .map(|tile| tile.harness.clone())
            .unwrap_or_else(|| self.settings.default_harness_id());
        if disabling {
            self.mcp_disabled.insert(ws_key.clone());
        } else {
            self.mcp_disabled.remove(&ws_key);
        }
        self.runtime_mcp_toggle(&ws_key, &harness, disabling);
        tracing::info!(
            "mcp {} for {ws_key}",
            if disabling { "disabled" } else { "enabled" }
        );
        self.save_state();
        self.repaint(cx);
    }

    // ---- lookups ----

    pub fn selected_workspace(&self) -> Option<&WorkspaceItem> {
        self.selected_workspace
            .as_deref()
            .and_then(|path| self.workspaces.iter().find(|w| w.folder_path() == path))
    }

    pub fn selected_workspace_mut(&mut self) -> Option<&mut WorkspaceItem> {
        let path = self.selected_workspace.clone()?;
        self.workspaces.iter_mut().find(|w| w.folder_path() == path)
    }

    pub fn workspace_by_path_mut(&mut self, path: &str) -> Option<&mut WorkspaceItem> {
        self.workspaces.iter_mut().find(|w| w.folder_path() == path)
    }

    pub fn tile_by_key(&self, key: &str) -> Option<&ChatTile> {
        self.open_tiles.iter().find(|t| t.key == key)
    }

    /// Claims a new popover-opening epoch so sibling tiles' overlays close.
    pub fn claim_overlay_epoch(&mut self) -> u64 {
        self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
        self.overlay_epoch
    }

    pub fn tile_by_key_mut(&mut self, key: &str) -> Option<&mut ChatTile> {
        self.open_tiles.iter_mut().find(|t| t.key == key)
    }

    /// Bump one tile's revision: its cached view re-renders (via its own
    /// observer) while every other tile keeps its recycled subtree. Fires no
    /// store-level notify — use `repaint` when global chrome changed too.
    pub fn touch_tile(&self, key: &str, cx: &mut Context<Self>) {
        if let Some(rev) = self.tile_by_key(key).and_then(|t| t.rev.clone()) {
            rev.update(cx, |(), cx| cx.notify());
        }
    }

    /// Bump every open tile's revision (settings/accent/global-state style
    /// changes that all tiles render).
    pub fn touch_all_tiles(&self, cx: &mut Context<Self>) {
        for rev in self.open_tiles.iter().filter_map(|t| t.rev.clone()) {
            rev.update(cx, |(), cx| cx.notify());
        }
    }

    /// The full-store repaint: sidebar/titlebar chrome AND every tile view.
    /// The default for store notifications; the hot stream path touches
    /// single tiles instead.
    pub fn repaint(&self, cx: &mut Context<Self>) {
        self.touch_all_tiles(cx);
        cx.notify();
    }

    /// Takes a pending "bring the window forward" request from the door; the
    /// window activates itself and clears it.
    pub fn take_focus_request(&mut self) -> bool {
        std::mem::take(&mut self.focus_requested)
    }

    /// Seeds one open chat tile and its session mapping for a real-view probe.
    /// It does not focus the tile and sends nothing on the net channel.
    #[doc(hidden)]
    pub fn seed_probe_tile(
        &mut self,
        workspace: &str,
        session_id: &str,
        title: &str,
        items: Vec<ChatItem>,
        running: bool,
        cx: &mut Context<Self>,
    ) -> String {
        let key = format!("chat:{session_id}");
        let mut tile = ChatTile::new(key.clone(), None, None, None);
        tile.session_id = Some(session_id.to_string());
        tile.title = title.to_string();
        tile.items = items.into_iter().map(Arc::new).collect();
        tile.rev = Some(cx.new(|_| ()));
        self.workspace_by_session
            .insert(session_id.to_string(), workspace.to_string());
        self.tile_by_session
            .insert(session_id.to_string(), key.clone());
        self.open_tiles.retain(|tile| tile.key != key);
        self.open_tiles.push(tile);
        if running {
            self.begin_running(session_id);
            self.running_by_session.insert(session_id.to_string());
            self.sync_run_rows();
        }
        self.repaint(cx);
        key
    }

    pub fn focused_tile(&self) -> Option<&ChatTile> {
        self.focused_tile
            .as_deref()
            .and_then(|key| self.tile_by_key(key))
    }

    /// The focused tile's own key, for a surface that addresses a tile view
    /// rather than its chat.
    pub fn focused_tile_key(&self) -> Option<String> {
        self.focused_tile.clone()
    }

    pub fn tile_for_session(&self, session_id: &str) -> Option<&ChatTile> {
        self.tile_by_session
            .get(session_id)
            .and_then(|key| self.tile_by_key(key))
    }

    pub fn has_runtime(&self, session_id: &str) -> bool {
        let harness = self.session_harness(session_id);
        // An app-scoped harness (opencode v2's attached service) has no
        // per-workspace entry in `runtimes`; its status-snapshot row is the
        // one connection fact. Without this a ready chat reads as
        // disconnected, so a queued follow-up never drains and Steer's queued
        // prompt stays parked.
        if crate::harness::app_scope(&harness)
            && self
                .runtime_harnesses
                .get(&harness)
                .is_some_and(|runtime| runtime.state == "ready")
        {
            return true;
        }
        self.net_key_for_session(session_id)
            .map(|p| self.runtimes.contains_key(&p))
            .unwrap_or(false)
    }

    /// Whether a tile's composer has a live runtime to send to or optimize for.
    ///
    /// A bound chat follows its session's runtime. A fresh draft follows its
    /// harness: an app-scoped harness (opencode v2's attached service) has no
    /// per-workspace `runtimes` entry, so its ready status row is the
    /// connection fact; a workspace-scoped draft follows the selected
    /// workspace's runtime.
    pub fn tile_connected(&self, tile: &ChatTile) -> bool {
        if let Some(session_id) = tile.session_id.as_deref() {
            return self.has_runtime(session_id);
        }
        if crate::harness::app_scope(&tile.harness) {
            return self.harness_server(&tile.harness).live;
        }
        self.is_server_running
    }

    /// The workspace folder a session belongs to, following its subagent
    /// lineage; None when nothing recorded one.
    pub fn workspace_for_session(&self, session_id: &str) -> Option<String> {
        self.effective_workspace_path(session_id)
    }

    /// Whether this session's workspace event stream is currently reconnecting.
    /// A session without a workspace (fresh draft) falls back to the selected
    /// workspace; a stopped workspace has no runtime and never reads true.
    pub fn stream_reconnecting(&self, session_id: Option<&str>) -> bool {
        self.stream_status_for(session_id)
            .is_some_and(|status| matches!(status, oc::StreamStatus::Reconnecting { .. }))
    }

    /// Whether this session's workspace event stream has no live connection at
    /// all — the pump is either retrying at its capped backoff or has stopped.
    /// The chat head draws this as "stream down" rather than "reconnecting":
    /// the health poll can still answer ready while no token can arrive.
    pub fn stream_down(&self, session_id: Option<&str>) -> bool {
        self.stream_status_for(session_id)
            .is_some_and(|status| matches!(status, oc::StreamStatus::Failed))
    }

    fn stream_status_for(&self, session_id: Option<&str>) -> Option<oc::StreamStatus> {
        let path = session_id
            .and_then(|id| self.net_key_for_session(id))
            .or_else(|| self.selected_workspace.clone())?;
        self.runtimes.get(&path).map(|rt| rt.stream_status)
    }

    /// Gauge inputs over every running workspace; any reconnecting server
    /// outranks a merely unhealthy one (checked first at the call site).
    pub fn any_stream_reconnecting(&self) -> bool {
        self.runtimes
            .values()
            .any(|rt| matches!(rt.stream_status, oc::StreamStatus::Reconnecting { .. }))
    }

    /// Any workspace whose event stream has no live connection. The title
    /// bar's gauge takes this leg ahead of the HTTP-health one: the process
    /// can answer health while the stream is gone.
    pub fn any_stream_down(&self) -> bool {
        self.runtimes
            .values()
            .any(|rt| matches!(rt.stream_status, oc::StreamStatus::Failed))
    }

    pub fn any_stream_unhealthy(&self) -> bool {
        self.runtimes.values().any(|rt| rt.healthy == Some(false))
    }

    pub fn is_busy(&self, session_id: &str) -> bool {
        self.running_by_session.contains(session_id)
    }

    /// Seeds one subagent run under a chat for a real-view probe: the parent
    /// link and the running flag, exactly as a stream's `session.updated`
    /// would land them. Nothing is sent on the net channel.
    #[doc(hidden)]
    pub fn seed_probe_run(&mut self, parent: &str, session_id: &str, agent: &str) {
        self.track_session_info(Some(session_id), Some(parent), Some(agent), None);
        self.begin_running(session_id);
        self.running_by_session.insert(session_id.to_string());
        self.sync_run_rows();
        self.refresh_tile_agents();
    }

    /// Running chats the sidebar shows. A background run's chat stays hidden
    /// until its run retires it, so it does not count: the door client owns
    /// that result and no row spins for it. A subagent run is never a chat
    /// here — the chip and the OS title count chats, not runs.
    pub fn running_chats(&self) -> usize {
        self.live_chats().len()
    }

    /// The chats that count as live: one whose own turn runs, or one with a
    /// live run anywhere beneath it. A chat whose own turn ended but whose
    /// subagent still works is still doing something a person waits on.
    pub(super) fn live_chats(&self) -> Vec<String> {
        let mut chats: Vec<String> = self
            .running_by_session
            .iter()
            .filter(|id| self.is_app_session(id))
            .filter(|id| !self.subagent_by_session.contains_key(*id))
            .cloned()
            .collect();
        for run in &self.running_by_session {
            if !self.subagent_by_session.contains_key(run) {
                continue;
            }
            let Some(root) = self.lineage(run).last().cloned() else {
                continue;
            };
            if self.is_app_session(&root)
                && !self.subagent_by_session.contains_key(&root)
                && !chats.contains(&root)
            {
                chats.push(root);
            }
        }
        chats
    }

    /// Every live chat, in the order it started. The title bar's chip counts
    /// this list and its panel draws it; one caller owns both so the count
    /// and the rows can never disagree. The same hidden filter as
    /// [Self::running_chats] keeps the panel off the door's background runs,
    /// and a subagent run never becomes a chat row of its own.
    pub fn running_jobs(&self) -> Vec<RunningJob> {
        let mut jobs: Vec<(u64, RunningJob)> = Vec::new();
        for id in self.live_chats() {
            let seq = self.running_order.get(&id).copied().unwrap_or(u64::MAX);
            let workspace = self.workspace_name_for(&id);
            jobs.push((
                seq,
                RunningJob {
                    key: format!("chat:{id}"),
                    title: self.job_title(&id),
                    detail: (!workspace.is_empty()).then_some(workspace),
                },
            ));
        }
        jobs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.key.cmp(&b.1.key)));
        jobs.into_iter().map(|(_, job)| job).collect()
    }

    /// The running panel's rows: every live chat followed by its live runs,
    /// indented by depth, from the same tree the flyouts read. A chat is listed
    /// when it or any run beneath it is live, so a root whose own turn ended
    /// while a child works stays in the panel.
    pub fn panel_rows(&self) -> Vec<PanelRow> {
        let mut rows: Vec<PanelRow> = Vec::new();
        for root in &self.running_agents {
            let live_below = self.running_agents.iter().any(|row| {
                row.is_running && self.lineage(&row.session_id).contains(&root.session_id)
            });
            if !live_below {
                continue;
            }
            rows.push(PanelRow {
                key: if root.is_subagent {
                    format!("run:{}", root.session_id)
                } else {
                    format!("chat:{}", root.session_id)
                },
                title: if root.is_subagent {
                    root.title.clone()
                } else {
                    self.job_title(&root.session_id)
                },
                detail: (!root.workspace.is_empty() && self.multiple_workspaces())
                    .then(|| root.workspace.clone()),
                depth: root.depth,
                status: root.status_word().to_string(),
                is_subagent: root.is_subagent,
                needs_attention: root.needs_attention,
            });
        }
        rows
    }

    /// A chat's visible name: the tile's title (a rename reaches it at once),
    /// or the session registry when no tile is open.
    fn job_title(&self, session_id: &str) -> String {
        self.tile_for_session(session_id)
            .map(|tile| tile.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| self.title_for(session_id))
    }

    /// What the title bar says, from the same list the running panel draws.
    pub fn activity(&self) -> Option<String> {
        match self.running_jobs().as_slice() {
            [] => None,
            [job] => Some(job.title.clone()),
            jobs => Some(format!("{} running", jobs.len())),
        }
    }

    /// Records the sequence a chat's run began in; a session already live
    /// keeps its original position.
    pub(super) fn begin_running(&mut self, session_id: &str) {
        if !self.running_order.contains_key(session_id) {
            self.running_seq += 1;
            self.running_order
                .insert(session_id.to_string(), self.running_seq);
        }
    }

    pub(super) fn end_running(&mut self, session_id: &str) {
        self.running_order.remove(session_id);
    }

    /// The grid's column count, derived from the visible tile count alone.
    ///
    /// The count is the only input on purpose. A window-derived rule gave up
    /// columns as the window narrowed and ended at one, which stacked every
    /// chat vertically — a tiled client that stops tiling exactly when space
    /// is short. A narrow window now narrows the tiles instead
    /// ([`crate::ui::tile::TileDensity`]) and never removes a track, so this
    /// answer is a constant for a given number of chats:
    ///
    /// | visible chats | columns |
    /// |---|---|
    /// | 0–1 | 1 |
    /// | 2–4 | 2 |
    /// | 5–9 | 3 |
    /// | 10+ | 4 |
    ///
    /// The ladder is `ceil(sqrt(n))` flattened into tiles a person can still
    /// read: it grows at the same place (4 → 5, 9 → 10) and stops at four, so
    /// a busy grid gains rows rather than slivers. Never zero, so
    /// `div_ceil` at the call site cannot divide by zero on a first frame.
    pub fn tile_columns(&self) -> usize {
        let visible = self.open_tiles.iter().filter(|t| !t.background).count();
        match visible {
            0..=1 => 1,
            2..=4 => 2,
            5..=9 => 3,
            _ => 4,
        }
    }

    /// The stage's arrangement, from the settings that own it. The view never
    /// keeps a second copy: a switch writes settings and the next frame reads
    /// this, so the two cannot disagree.
    pub fn chat_layout(&self) -> crate::settings::ChatLayout {
        self.settings.chat_layout
    }

    /// Switches the stage's arrangement. One writer for the settings control
    /// and the title bar's cycle button, so a title-bar press and a Settings
    /// pick cannot disagree; the next frame reads [`Self::chat_layout`].
    pub fn set_chat_layout(&mut self, layout: crate::settings::ChatLayout, cx: &mut Context<Self>) {
        if self.settings.chat_layout == layout {
            return;
        }
        self.settings.chat_layout = layout;
        self.save_settings(cx);
        self.repaint(cx);
    }

    /// The title bar's one button: the next arrangement in the published
    /// order, wrapping at the end.
    pub fn cycle_chat_layout(&mut self, cx: &mut Context<Self>) {
        self.set_chat_layout(self.settings.chat_layout.next(), cx);
    }

    /// The chat the focus layout shows: the focused tile when it is still
    /// open, else the first visible one. `None` only when no chat is open, so
    /// the caller draws its empty state instead of a focus pane with no chat.
    pub fn focus_layout_tile_key(&self) -> Option<String> {
        let visible = || self.open_tiles.iter().filter(|t| !t.background);
        self.focused_tile
            .as_deref()
            .filter(|key| visible().any(|t| t.key == *key))
            .map(str::to_string)
            .or_else(|| visible().next().map(|t| t.key.clone()))
    }

    /// Whether the focus layout draws its strip: the strip has a row when a
    /// chat is open beside the focused one. With no other chat the column
    /// would be an empty frame, so the layout drops it and the focus pane
    /// keeps the whole stage. The renderer draws exactly the rows this counts,
    /// so the column's presence and the density ladder's room cannot disagree.
    pub fn focus_strip_shown(&self) -> bool {
        let Some(focus) = self.focus_layout_tile_key() else {
            return false;
        };
        self.open_tiles
            .iter()
            .filter(|tile| !tile.background)
            .any(|tile| tile.key != focus)
    }

    /// The title a tile draws, including a draft's placeholder. Public so the
    /// focus layout's strip names a chat the same way its head does.
    pub fn title_for_tile(&self, tile_key: &str) -> String {
        match self.tile_by_key(tile_key) {
            Some(tile) if !tile.title.trim().is_empty() => tile.title.clone(),
            Some(tile) => tile
                .session_id
                .as_deref()
                .map(|session| self.title_for(session))
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| "New chat".to_string()),
            None => String::new(),
        }
    }

    pub fn has_tiles(&self) -> bool {
        self.open_tiles.iter().any(|t| !t.background)
    }

    pub fn has_no_workspace(&self) -> bool {
        self.workspaces.is_empty()
    }

    pub fn multiple_workspaces(&self) -> bool {
        self.workspaces.len() > 1
    }

    pub fn has_agents(&self) -> bool {
        self.agents.len() > 1
    }

    pub fn has_attention_needed(&self) -> bool {
        self.tiles_waiting() > 0 || self.running_agents.iter().any(|r| r.needs_attention)
    }

    /// Open chats that hold a card only a person can answer. Background
    /// runs stay out: their client cannot answer a card, and an invisible
    /// tile must not light the attention badge.
    pub fn tiles_waiting(&self) -> usize {
        self.open_tiles
            .iter()
            .filter(|tile| !tile.background && tile.is_waiting())
            .count()
    }

    /// Whether this chat is waiting on a person: it has a pending permission
    /// or question card, drawn in an open tile or parked for its closed chat.
    pub fn session_waiting(&self, session_id: &str) -> bool {
        self.session_has_pending_ask(session_id)
    }

    /// Whether this session is a subagent's own chat rather than a person's.
    ///
    /// The transcript reads differently when it is: a subagent does not talk
    /// *to* the person, it works for the parent chat, so its replies carry a
    /// recessed fill and never take the raised step a prompt takes.
    pub fn session_is_subagent(&self, session_id: &str) -> bool {
        self.subagent_by_session.contains_key(session_id)
    }

    /// Mark `session_id` as a subagent of `parent` — the lineage a real event
    /// builds, written directly. `pub` only for `tests/bubble_layout_probe.rs`,
    /// which cannot raise a live harness event to say so.
    #[doc(hidden)]
    pub fn seed_probe_subagent(&mut self, session_id: &str, parent: &str) {
        self.subagent_by_session.insert(
            session_id.to_string(),
            SubagentInfo {
                parent_session_id: parent.to_string(),
                agent: String::new(),
            },
        );
    }

    fn effective_workspace_path(&self, session_id: &str) -> Option<String> {
        lineage_workspace_path(
            session_id,
            &self.workspace_by_session,
            &self.subagent_by_session,
        )
    }

    /// Which backend a session runs on. Sessions predate per-chat harnesses,
    /// so anything unrecorded follows its owning chat; a tree with no recorded
    /// harness either is opencode.
    pub fn session_harness(&self, session_id: &str) -> HarnessId {
        lineage_harness(
            session_id,
            &self.ui.harness_by_session,
            &self.subagent_by_session,
        )
    }

    /// The net-thread key a session's server lives on: the workspace folder
    /// for a per-workspace harness, the harness id for an app-wide one.
    fn net_key_for_session(&self, session_id: &str) -> Option<String> {
        self.effective_workspace_path(session_id)
    }

    /// Same for a tile: an existing chat routes by its session; a draft by
    /// the harness pill the composer is showing.
    fn tile_net_key_or(&self, tile_key: &str) -> Option<String> {
        if let Some(tile) = self.tile_by_key(tile_key)
            && let Some(sid) = &tile.session_id
        {
            return self.net_key_for_session(sid);
        }
        self.tile_ws_key(tile_key)
    }

    pub fn harness_enabled(&self, harness: &HarnessId) -> bool {
        self.settings.harness_enabled(harness.as_str())
    }

    pub fn harness_id_enabled(&self, id: &str) -> bool {
        self.settings.harness_enabled(id)
    }

    /// The one harness enabled in Settings, when exactly one is. With a
    /// single harness there is nothing for the selector to switch to, so its
    /// name is noise in the composer and the sidebar.
    pub fn single_enabled_harness(&self) -> Option<HarnessId> {
        let enabled = self.settings.enabled_harness_ids();
        if enabled.len() != 1 {
            return None;
        }
        HarnessId::from_wire(&enabled[0])
    }

    /// Whether this harness name may be withheld: it is the only enabled
    /// harness and the tile or session using it is that same backend. A chat
    /// bound to a different (even disabled) harness keeps its label so the
    /// backend it runs on stays visible.
    pub fn harness_label_redundant(&self, harness: &HarnessId) -> bool {
        self.single_enabled_harness().as_ref() == Some(harness)
    }

    /// The next enabled harness after `current`, for the composer pill.
    pub fn next_enabled_harness(&self, current: &HarnessId) -> Option<HarnessId> {
        let all = HarnessId::all();
        let start = all
            .iter()
            .position(|harness| harness == current)
            .map(|index| index + 1)
            .unwrap_or(0);
        for offset in 0..all.len() {
            let harness = &all[(start + offset) % all.len()];
            if harness != current && self.harness_enabled(harness) {
                return Some(harness.clone());
            }
        }
        None
    }

    /// Whether a running turn belongs to this harness.
    pub fn harness_has_running_turn(&self, id: &str) -> bool {
        self.running_by_session
            .iter()
            .any(|session| self.session_harness(session).as_str() == id)
    }

    /// Enable or disable one harness. Disabling a managed harness stops its
    /// processes; the last enabled harness cannot be disabled, and the default
    /// falls back to another enabled one. Re-enabling refreshes the catalog.
    pub fn set_harness_enabled(
        &mut self,
        id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if crate::harness::HarnessRegistry::builtin()
            .resolve(id)
            .is_err()
        {
            return Err(format!("unknown harness: {id}"));
        }
        if self.settings.harness_enabled(id) == enabled {
            return Ok(());
        }
        if !enabled {
            // v2 cannot be the default until the registry-fed default lands;
            // counting only the enum-backed harnesses keeps a usable backend.
            let enabled_count = HarnessId::all()
                .iter()
                .filter(|harness| self.harness_enabled(harness))
                .count();
            if enabled_count <= 1 {
                return Err("The last enabled harness cannot be disabled.".into());
            }
        }
        let executable = self.settings.harness_executable(id);
        self.settings
            .harnesses
            .entry(id.to_string())
            .or_insert(crate::settings::HarnessEntry::new(enabled, executable))
            .enabled = enabled;
        if !enabled {
            let harness = HarnessId::from(id);
            // the runtime owns every harness process: disabling a live one
            // asks the runtime to stop it and keeps its reported state in step
            if self.runtime_harnesses.contains_key(&harness)
                || self.harness_pending.contains(&harness)
            {
                self.stop_harness(&harness, cx);
            }
            if self.settings.default_harness.as_str() == id {
                self.settings.default_harness = self.settings.default_harness_id();
            }
            // rows the disabled harness owned leave the sidebar now; the
            // runtime's next status snapshot filters the same records
            self.prune_disabled_harness_chats(&harness, cx);
        }
        self.save_settings(cx);
        self.save_state();
        if enabled && let Some(harness) = HarnessId::from_wire(id) {
            self.refresh_catalog(harness, cx);
        }
        self.repaint(cx);
        Ok(())
    }

    /// Re-reads one harness's settings catalogs: models (and their variants)
    /// and the agent presets. Starts the backend when it is not up; a managed
    /// server answers with `ModelsLoaded`/`AgentsLoaded`, while an attached
    /// adapter (opencode v2) loads both synchronously once it is in. opencode
    /// uses the built-in General workspace, the same place the door's first
    /// models request goes.
    pub fn refresh_catalog(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        // Runtime owns models/harness startup; a refresh is a protocol-4
        // models request (plus the agent presets), never a GUI-side start.
        self.models_refreshing = Some(harness.clone());
        self.runtime_refresh_models(harness);
        self.repaint(cx);
    }

    fn workspace_name_for(&self, session_id: &str) -> String {
        self.effective_workspace_path(session_id)
            .and_then(|path| {
                self.workspaces
                    .iter()
                    .find(|w| w.folder_path() == path)
                    .map(|w| w.name.clone())
            })
            .unwrap_or_default()
    }

    /// The workspace name a tile's head shows under the chat's title: the
    /// session's own workspace, or for a draft the one it will send into (its
    /// worktree, else the selected folder). A worktree is named by the
    /// workspace it belongs to, not by its branch-minted folder, so the head
    /// says `warp-station` rather than a temp directory. Empty when the chat
    /// has no workspace at all — the head then draws only the title.
    pub fn tile_workspace_name(&self, tile_key: &str) -> String {
        let Some(tile) = self.tile_by_key(tile_key) else {
            return String::new();
        };
        match tile.session_id.as_deref() {
            Some(session_id) => self.workspace_name_for(session_id),
            None => tile
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.folder.as_deref())
                .and_then(|folder| self.workspace_name_of_folder(folder))
                .or_else(|| {
                    self.draft_parent_workspace(tile_key)
                        .and_then(|folder| self.workspace_name_of_folder(&folder))
                })
                .unwrap_or_default(),
        }
    }

    /// The branch checked out for a chat running in a repository's main
    /// checkout, shown beside the workspace name in the tile head. A linked
    /// worktree already carries its own branch on [`WorktreeIdentity`], and a
    /// draft with the worktree choice on is about to run in one, so both read
    /// None here; so does a plain folder or a probe that has not answered.
    pub fn tile_workspace_branch(&self, tile_key: &str) -> Option<String> {
        let tile = self.tile_by_key(tile_key)?;
        if self.tile_worktree_identity(tile_key).is_some() {
            return None;
        }
        if tile
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.enabled || worktree.folder.is_some())
        {
            return None;
        }
        let folder = match tile.session_id.as_deref() {
            Some(session) => self.effective_workspace_path(session)?,
            None => tile
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.folder.clone())
                .or_else(|| self.draft_parent_workspace(tile_key))?,
        };
        self.branch_by_folder.get(&folder).cloned()
    }

    /// The linked worktree a tile runs in, when its workspace is one. A chat
    /// started through Warp Station's "Chat here" has no `WorktreeDraft`, so
    /// the folder comes from the session's workspace and the branch from the
    /// repository's probe; a worktree this app just created falls back to its
    /// draft branch while the probe is still catching up. None means the tile
    /// is not in a known worktree and the head keeps the workspace name.
    pub fn tile_worktree_identity(&self, tile_key: &str) -> Option<WorktreeIdentity> {
        let tile = self.tile_by_key(tile_key)?;
        let folder = tile
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.folder.clone())
            .or_else(|| match tile.session_id.as_deref() {
                Some(session) => self.effective_workspace_path(session),
                None => self.draft_workspace(tile_key),
            })?;
        let (root, branch) = match self.worktree_entry_of(&folder) {
            Some((root, branch)) => (root.to_string(), branch),
            None => {
                // a worktree this app just created carries its branch before
                // the repository probe answers; the folder's ancestors still
                // find the main checkout
                let worktree = tile.worktree.as_ref()?;
                let branch = worktree.branch.trim();
                if branch.is_empty() {
                    return None;
                }
                let root = repository_of(&folder)?;
                (root.to_string_lossy().into_owned(), branch.to_string())
            }
        };
        let repo = self
            .workspace_name_of_folder(&root)
            .or_else(|| {
                std::path::Path::new(&root)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| root.clone());
        Some(WorktreeIdentity {
            repo,
            branch,
            path: folder,
        })
    }

    /// The workspace name a folder belongs to. A linked worktree resolves to
    /// the workspace that owns it (its parent folder), because the worktree's
    /// own row is hidden from the list and its folder name is git's, not the
    /// person's.
    fn workspace_name_of_folder(&self, folder: &str) -> Option<String> {
        self.workspaces
            .iter()
            .find(|w| w.folder_path() == folder)
            .map(|w| w.name.clone())
            .or_else(|| {
                let parent = self.worktree_parent_of(folder)?;
                self.workspaces
                    .iter()
                    .find(|w| w.folder_path() == parent)
                    .map(|w| w.name.clone())
            })
    }

    /// The repository a linked worktree belongs to, from the last probe. A
    /// folder that is not a worktree has no parent here.
    fn worktree_parent_of(&self, folder: &str) -> Option<&str> {
        self.worktrees_by_parent
            .iter()
            .find(|(_, children)| children.iter().any(|entry| entry.folder == folder))
            .map(|(root, _)| root.as_str())
    }

    /// The parent checkout and branch of a linked worktree from the last
    /// probe, or None when the folder is not (or not yet) known as one.
    fn worktree_entry_of(&self, folder: &str) -> Option<(&str, String)> {
        self.worktrees_by_parent
            .iter()
            .find_map(|(root, children)| {
                children
                    .iter()
                    .find(|entry| entry.folder == folder)
                    .map(|entry| (root.as_str(), entry.branch.clone()))
            })
    }

    fn title_for(&self, session_id: &str) -> String {
        self.title_by_session
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| {
                let mut cut = session_id.len().min(8);
                while cut > 0 && !session_id.is_char_boundary(cut) {
                    cut -= 1;
                }
                format!("agent {}", &session_id[..cut])
            })
    }

    fn is_app_session(&self, session_id: &str) -> bool {
        self.workspace_by_session.contains_key(session_id)
    }

    /// The chat a session's asks belong to: the session itself, or the root chat
    /// that spawned it (a nested subagent climbs to its top-level parent).
    fn owner_session_id(&self, session_id: &str) -> String {
        let mut current = session_id.to_string();
        for _ in 0..MAX_LINEAGE_DEPTH {
            match self.subagent_by_session.get(&current) {
                Some(sub) if sub.parent_session_id.as_str() != current => {
                    current = sub.parent_session_id.clone();
                }
                _ => break,
            }
        }
        current
    }

    // ---- workspaces ----

    pub fn add_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.install_workspace(path, cx) {
            return;
        }
        let normalized = normalize_dir(path);
        self.select_workspace(&normalized, cx);
    }

    /// Adds a workspace to the lists without selecting it: the shared body of
    /// [`add_workspace`]. A background door run needs the workspace's server,
    /// but the user's sidebar selection must stay where it was. False when
    /// the folder is missing, empty, or already a workspace.
    fn install_workspace(&mut self, path: &str, cx: &mut Context<Self>) -> bool {
        if path.trim().is_empty() {
            return false;
        }
        let normalized = normalize_dir(path);
        if !std::path::Path::new(&normalized).exists() {
            self.announce(&format!("Folder does not exist: {normalized}"), true, cx);
            return false;
        }
        if self
            .workspaces
            .iter()
            .any(|w| w.folder_path() == normalized)
        {
            self.announce("That folder is already a workspace.", false, cx);
            return false;
        }
        let state = WorkspaceState {
            path: normalized.clone(),
            ..Default::default()
        };
        self.ui
            .removed_workspaces
            .retain(|path| *path != normalized);
        self.ui.workspaces.push(state.clone());
        let item = WorkspaceItem::new(state, &self.ui.favorites);
        self.workspaces.push(item);
        sort_workspaces(&mut self.ui.workspaces, &self.ui.favorites);
        self.workspaces
            .sort_by_key(|w| workspace_order_key(w.folder_path(), &self.ui.favorites));
        self.save_state();
        self.probe_repository(&normalized);
        true
    }

    /// What removing a folder deletes: its chats, the pinned and the running
    /// ones among them. Another app's sessions are not listed and never counted.
    pub fn workspace_removal(&self, path: &str) -> (usize, usize, usize) {
        let sessions = self
            .workspaces
            .iter()
            .find(|workspace| workspace.folder_path() == path)
            .map(|workspace| workspace.state.sessions.as_slice())
            .unwrap_or_default();
        (
            sessions.len(),
            sessions
                .iter()
                .filter(|id| self.ui.pins.contains_key(*id))
                .count(),
            sessions.iter().filter(|id| self.is_busy(id)).count(),
        )
    }

    /// Removes a folder from the sidebar and deletes its chats for good,
    /// stopping the ones still working. The folder on disk is not touched.
    pub fn remove_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(index) = self.workspaces.iter().position(|w| w.folder_path() == path) else {
            return;
        };
        {
            let ws = &self.workspaces[index];
            if ws.is_general() {
                return; // built in, always there
            }
        }
        let session_ids: Vec<String> = self.workspaces[index].state.sessions.clone();
        if !self.runtime_delete_workspace_chats(path, &session_ids, cx) {
            return;
        }
        let was_selected = self.selected_workspace.as_deref() == Some(path);
        self.runtimes.remove(path);
        self.drop_subagent_rows(path);
        for sid in &session_ids {
            self.set_running(Some(sid), false);
        }
        self.drop_queue(&session_ids);
        self.drop_pending(&session_ids);
        self.drop_retries(&session_ids);
        for sid in &session_ids {
            self.workspace_by_session.remove(sid);
            self.title_by_session.remove(sid);
            self.turn_start_by_session.remove(sid);
            self.user_stopped_by_session.remove(sid);
            self.quiet_stop_by_session.remove(sid);
        }
        // only this workspace's tiles leave the grid; other workspaces' stay
        let tiles_to_remove: Vec<String> = self
            .open_tiles
            .iter()
            .filter(|t| match &t.session_id {
                Some(sid) => session_ids.contains(sid),
                None => t.workspace.as_deref() == Some(path),
            })
            .map(|t| t.key.clone())
            .collect();
        for key in tiles_to_remove {
            self.detach_tile(&key, cx);
        }
        for sid in &session_ids {
            self.unrestored_sessions.remove(sid);
        }
        self.ui.workspaces.retain(|w| w.path != path);
        if !self.ui.removed_workspaces.iter().any(|gone| gone == path) {
            self.ui.removed_workspaces.push(path.to_string());
        }
        self.workspaces.remove(index);
        // the folder is gone; its star would sort nothing
        self.ui.favorites.remove(path);
        if was_selected {
            let next = self.workspaces.first().map(|w| w.folder_path().to_string());
            self.selected_workspace = next.clone();
            if next.is_none() {
                self.is_server_running = false;
            }
            if let Some(next) = next {
                self.select_workspace(&next, cx);
            }
        }
        self.refresh_restore_prompt();
        self.save_state();
        self.repaint(cx);
    }

    pub fn shutdown(&mut self) {
        // The Flow client runs on the GUI's own background thread; stop it
        // with the rest of the app's workers (Drop is the same backstop).
        if let Some(mut runtime) = self.flow_runtime.take() {
            runtime.stop();
        }
        // Closing the GUI detaches only: stop our local client (which closes
        // its socket and never sends host shutdown) and keep the runtime/CLI
        // and its work alive. Only presentation state is saved.
        if let Some(mut runtime) = self.client_runtime.take() {
            runtime.stop();
        }
        self.runtimes.clear();
        self.prompt_in_flight.clear();
        self.pending_draft_runs.clear();
        self.drain_parked_by_session.clear();
        self.steer_requested_by_session.clear();
        self.quiet_stop_by_session.clear();
        self.stopped_note_by_session.clear();
        self.save_state();
    }

    pub fn select_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.selected_workspace.as_deref() == Some(path) {
            return;
        }
        self.selected_workspace = Some(path.to_string());
        self.probe_selected_repository();
        // The mirror follows the selection at once: a pin or rename before the
        // next snapshot writes it back over the section.
        self.sessions = self
            .selected_workspace()
            .map(|w| w.chats.clone())
            .unwrap_or_default();
        self.update_sidebar_selection();
        let running = self
            .selected_workspace()
            .map(|w| self.runtimes.contains_key(w.folder_path()))
            .unwrap_or(false);
        self.is_server_running = running;
        // the runtime owns the workspace's sessions and MCP configuration;
        // selecting a folder only reads what the GUI needs to draw
        self.runtime_refresh_mcp_names(path, cx);
        let _ = cx;
    }

    /// Expanding a workspace's chat list re-reads the runtime's authoritative
    /// workspaces/sessions snapshot.
    pub fn connect_expanded_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        // Runtime sessions come from the protocol-4 snapshots; expanding a
        // workspace re-reads them.
        let _ = path;
        self.request_runtime_snapshots(cx);
    }

    /// Whether `data` still fits the one door line a prompt travels on with
    /// what is already attached (base64, with room for the text). A file that
    /// does not fit is named on the tile instead of failing at send.
    fn attachment_fits(
        &mut self,
        tile_key: &str,
        name: &str,
        data: &[u8],
        cx: &mut Context<Self>,
    ) -> bool {
        const TEXT_ROOM: usize = 1024 * 1024;
        let encoded = |bytes: usize| bytes.div_ceil(3) * 4;
        let attached: usize = self.tile_by_key_mut(tile_key).map_or(0, |tile| {
            tile.attachments
                .iter()
                .map(|item| encoded(item.data.len()))
                .sum()
        });
        let limit = warpui_kit_platform::door::MAX_LINE - TEXT_ROOM;
        if attached + encoded(data.len()) <= limit {
            return true;
        }
        self.tile_note(
            tile_key,
            &format!("{name} does not fit: one message carries about 5 MB of files — skipped."),
            true,
            cx,
        );
        false
    }

    /// A pasted picture, sent as the format the clipboard held: a model told
    /// "PNG" about a JPEG refuses it.
    pub fn attach_image(
        &mut self,
        tile_key: &str,
        mime: &str,
        data: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if !self.attachment_fits(tile_key, "The pasted image", &data, cx) {
            return;
        }
        let akey = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            let count = tile.attachments.len() + 1;
            tile.attachments.push(AttachmentItem {
                file_name: format!(
                    "paste-{count}.{}",
                    mime.trim_start_matches("image/").trim_end_matches("+xml")
                ),
                mime: mime.into(),
                data: Arc::new(data),
                key: akey,
            });
        }
    }

    pub fn attach_file(
        &mut self,
        tile_key: &str,
        file_name: String,
        mime: String,
        data: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if !self.attachment_fits(tile_key, &file_name, &data, cx) {
            return;
        }
        let akey = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.attachments.push(AttachmentItem {
                file_name,
                mime,
                data: Arc::new(data),
                key: akey,
            });
        }
    }

    /// Files dragged onto the composer from the file manager; mirrors the
    /// picker path (directories skipped, over-512 KB announced and skipped).
    pub fn attach_paths(
        &mut self,
        tile_key: &str,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        for path in paths {
            if path.is_dir() {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string());
            let Ok(data) = std::fs::read(path) else {
                self.tile_note(
                    tile_key,
                    &format!("{name} could not be read — skipped."),
                    true,
                    cx,
                );
                continue;
            };
            if data.len() > 512 * 1024 {
                self.tile_note(
                    tile_key,
                    &format!("{name} is over 512 KB — skipped."),
                    true,
                    cx,
                );
                continue;
            }
            let mime = crate::ui::mime_for_path(&name);
            self.attach_file(tile_key, name, mime.into(), data, cx);
        }
        self.repaint(cx);
    }

    pub fn remove_attachment(
        &mut self,
        tile_key: &str,
        attachment_key: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.attachments.retain(|a| a.key != attachment_key);
        }
        self.repaint(cx);
    }

    // ---- composer pickers ----

    pub fn set_tile_model(&mut self, tile_key: &str, model: Option<String>) {
        self.cancel_prompt_optimize_for(tile_key);
        let variants_by_model = self.variants_by_model.clone();
        let highest = if self.settings.default_variant_highest {
            model
                .as_ref()
                .and_then(|m| variants_by_model.get(m))
                .and_then(|vs| highest_variant(vs))
        } else {
            None
        };
        let Some(tile) = self.tile_by_key_mut(tile_key) else {
            return;
        };
        tile.selected_model = model;
        tile.variants = variant_list_for(&variants_by_model, &tile.selected_model);
        tile.selected_variant = highest.or_else(|| Some(DEFAULT_VARIANT_ENTRY.into()));
        self.persist_composer_for(Some(tile_key));
    }

    pub fn set_tile_variant(&mut self, tile_key: &str, variant: Option<String>) {
        self.cancel_prompt_optimize_for(tile_key);
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_variant = variant;
        }
        self.persist_composer_for(Some(tile_key));
    }

    pub fn set_tile_agent(&mut self, tile_key: &str, agent: Option<String>) {
        self.cancel_prompt_optimize_for(tile_key);
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_agent = agent;
        }
        self.persist_composer_for(Some(tile_key));
    }

    // ---- sidebar geometry ----

    pub fn set_sidebar_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.sidebar_visible == visible {
            return;
        }
        self.sidebar_visible = visible;
        self.ui.sidebar_visible = Some(visible);
        self.ui.save();
        self.repaint(cx);
    }

    /// Persists the dragged sidebar width after a resize gesture ends.
    pub fn commit_sidebar_width(&mut self) {
        self.ui.sidebar_width = Some(self.sidebar_shown_width as f64);
        self.ui.save();
    }

    /// The text size or the desktop text scaling moved: re-reads the ladder
    /// and re-maps the kit, which sizes its own text in rem off the theme's
    /// font_size.
    pub fn rescale_fonts(&mut self, cx: &mut Context<Self>) {
        self.fonts = theme::active_tokens();
        self.accent = theme::accent_colors();
        theme::apply_kit_theme(self.accent, &self.fonts, cx);
        crate::ui::tooltip::sync_settings(cx, self.tool_tips_visible, self.fonts.font_meta);
        cx.notify();
    }

    /// The composer shield's switch. It writes the one owner, the Settings
    /// key, and persists it, so both switches and every later settings save
    /// read the same value.
    pub fn set_auto_allow(&mut self, allowed: bool, cx: &mut Context<Self>) {
        self.auto_allow = allowed;
        self.settings.auto_allow_always = Some(allowed);
        self.save_settings(cx);
        self.repaint(cx);
    }

    /// The Settings page's "Allow immediately" switch, beside the shield's own
    /// switch in the Permissions section. It writes the setting the page and
    /// the permission path read, so the toggle and every later save agree.
    pub fn set_auto_allow_instant(&mut self, instant: bool, cx: &mut Context<Self>) {
        self.settings.auto_allow_instant = instant;
        self.save_settings(cx);
        self.repaint(cx);
    }

    /// Apply runtime/persisted settings to live presentation (theme, motion,
    /// tooltip, fonts) without persisting anything. Each save path still calls
    /// `save_settings`; this helper is the shared presentation half.
    pub fn apply_settings_presentation(&mut self, cx: &mut Context<Self>) {
        self.auto_allow = self.settings.auto_allow_always.unwrap_or(true);
        self.fonts = theme::active_tokens();
        self.accent = theme::accent_colors();
        self.tool_tips_visible = self.settings.show_tooltips;
        // re-map the kit theme so input selection/ring/primary follow the preset
        theme::apply_kit_theme(self.accent, &self.fonts, cx);
        warpui_kit_core::motion::set_reduced(
            self.settings.reduce_motion || warpui_kit_core::motion::system_prefers_reduced(),
        );
        crate::ui::tooltip::sync_settings(cx, self.tool_tips_visible, self.fonts.font_meta);
        cx.notify();
    }

    /// Settings page applied: pushes persisted values back into live state.
    pub fn apply_saved_settings(&mut self, cx: &mut Context<Self>) {
        // settings.auto_allow_always owns the switch; the live flag only ever
        // mirrors it, so a settings save cannot re-enable what the composer
        // turned off
        self.apply_settings_presentation(cx);
        // push the MCP master switch into running servers when it moved:
        // disable severs every configured server, re-enabling reconnects all
        // but the folders toggled off here (best-effort, ignores 404). Any
        // other setting leaves the servers alone: another client may have
        // switched some off.
        let moved = self.mcp_master_applied != self.settings.mcp_disabled;
        self.mcp_master_applied = self.settings.mcp_disabled;
        let mcp: Vec<String> = self
            .mcp_names
            .iter()
            .filter(|(_, names)| moved && !names.is_empty())
            .map(|(ws_key, _)| ws_key.clone())
            .collect();
        for ws_key in mcp {
            let disabled = self.settings.mcp_disabled || self.mcp_disabled.contains(&ws_key);
            let harness = self.default_workspace_harness(&ws_key);
            self.runtime_mcp_toggle(&ws_key, &harness, disabled);
        }
        self.save_settings(cx);
        self.save_state();
        self.repaint(cx);
    }
}

// extra helpers: the placeholder pattern lets tile methods borrow &Store while
// the tile itself is checked out of the vec
impl Store {
    fn placeholder_tile() -> ChatTile {
        ChatTile::new("::placeholder".into(), None, None, None)
    }

    /// Checks a tile out of the grid, runs `f` with shared store access, then puts it back.
    /// The checkout dummy is recycled across calls: message/part events hit
    /// this at token rate.
    pub fn with_tile<R>(
        &mut self,
        key: &str,
        f: impl FnOnce(&mut ChatTile, &Store, &mut usize) -> R,
    ) -> Option<R> {
        let index = self.open_tiles.iter().position(|t| t.key == key)?;
        let mut tile = std::mem::replace(
            &mut self.open_tiles[index],
            self.tile_placeholder
                .take()
                .unwrap_or_else(Self::placeholder_tile),
        );
        let mut next_key = self.next_key;
        let result = f(&mut tile, self, &mut next_key);
        self.next_key = next_key;
        self.tile_placeholder = Some(std::mem::replace(&mut self.open_tiles[index], tile));
        Some(result)
    }
}

fn read_session_id(data: &serde_json::Value) -> Option<&str> {
    data.get("sessionID").and_then(serde_json::Value::as_str)
}

fn read_status(data: &serde_json::Value) -> String {
    match data.get("status") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Object(_)) => data
            .pointer("/status/type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// (message, retryable) from a session.error payload. `retryable` mirrors the
/// AI SDK's own flag on the error — true for connection failures, false for
/// real API errors (auth, quota, bad request) which must not be re-sent.
fn read_error_info(data: &serde_json::Value) -> (String, bool) {
    let retryable = data
        .pointer("/error/data/isRetryable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    (read_error(data), retryable)
}

fn read_error(data: &serde_json::Value) -> String {
    if let Some(error) = data.get("error").filter(|e| e.is_object()) {
        let name = error
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if name.to_lowercase().contains("abort") {
            return "Turn stopped.".into();
        }
        // API errors carry the human message nested in data; everything else is transport noise
        let mut message = String::new();
        if let Some(inner) = error
            .pointer("/data/message")
            .and_then(serde_json::Value::as_str)
            && !inner.is_empty()
        {
            message = inner.to_string();
        }
        if message.is_empty()
            && let Some(outer) = error.get("message").and_then(serde_json::Value::as_str)
            && !outer.is_empty()
        {
            message = outer.to_string();
        }
        if message.is_empty() && !name.is_empty() {
            message = name.to_string();
        }
        if message.is_empty() {
            message = "Session error.".into();
        }
        let trimmed = message.trim();
        if trimmed.len() >= 2
            && trimmed.starts_with('"')
            && trimmed.ends_with('"')
            && let Ok(unwrapped) = serde_json::from_str::<String>(trimmed)
            && !unwrapped.trim().is_empty()
        {
            message = unwrapped;
        }
        if message.contains("Failed to buffer the request body: length limit exceeded") {
            message = format!(
                "{message} — model provider rejected the request body size; reduce image sizes/count or compact the session and retry"
            );
        }
        let text = if message.starts_with("Error:") {
            message
        } else {
            format!("Error: {message}")
        };
        return if text.len() > 600 {
            // cut on a char boundary — byte 600 can split a multibyte char
            let mut cut = 600;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            format!("{}…", &text[..cut])
        } else {
            text
        };
    }
    "Session error.".into()
}

fn build_question_item(request: &oc::QuestionRequestInfo, next_key: &mut usize) -> QuestionItem {
    let _ = next_key;
    QuestionItem {
        id: request.id.clone(),
        session_id: request.session_id.clone(),
        questions: request
            .questions
            .clone()
            .into_iter()
            .map(|q| QuestionEntry {
                field_id: q.id.clone(),
                question: q.question,
                header: q.header,
                multiple: q.multiple,
                options: q
                    .options
                    .into_iter()
                    .map(|o| QuestionOptionItem {
                        label: o.label,
                        description: o.description,
                        is_selected: false,
                    })
                    .collect(),
                custom_text: String::new(),
                locked: false,
            })
            .collect(),
        resolution: None,
    }
}

fn normalize_dir(path: &str) -> String {
    let trimmed = path.trim();
    let full = std::fs::canonicalize(trimmed)
        .map(|full| {
            crate::services::plain_path(&full)
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|_| trimmed.to_string());
    #[cfg(windows)]
    let full = full.trim_end_matches(['/', '\\']).to_string();
    #[cfg(not(windows))]
    let full = full.trim_end_matches('/').to_string();
    // a bare drive ("C:") points at the drive's forgotten current directory;
    // keep its root form
    if cfg!(windows) && full.len() == 2 && full.as_bytes()[1] == b':' {
        format!("{full}\\")
    } else {
        full
    }
}

/// The folder a session's harness runs in: its own workspace entry, else the
/// nearest ancestor's. A subagent session usually has no entry of its own, so
/// a nested run climbs to the chat that spawned it; the depth cap keeps a
/// malformed parent cycle from looping forever.
fn lineage_workspace_path(
    session_id: &str,
    workspaces: &HashMap<String, String>,
    subagents: &HashMap<String, SubagentInfo>,
) -> Option<String> {
    let mut current = session_id;
    for _ in 0..=MAX_LINEAGE_DEPTH {
        if let Some(path) = workspaces.get(current) {
            return Some(path.clone());
        }
        match subagents.get(current) {
            Some(sub) if sub.parent_session_id.as_str() != current => {
                current = sub.parent_session_id.as_str();
            }
            _ => return None,
        }
    }
    None
}

/// The harness a session runs on: its own recorded harness, else the nearest
/// ancestor's. A tree with no recorded harness is opencode, the pre-harness
/// default. Same depth cap as the workspace walk.
fn lineage_harness(
    session_id: &str,
    harnesses: &KeyMap<HarnessId>,
    subagents: &HashMap<String, SubagentInfo>,
) -> HarnessId {
    let mut current = session_id;
    for _ in 0..=MAX_LINEAGE_DEPTH {
        if let Some(kind) = harnesses.get(current) {
            return kind.clone();
        }
        match subagents.get(current) {
            Some(sub) if sub.parent_session_id.as_str() != current => {
                current = sub.parent_session_id.as_str();
            }
            _ => break,
        }
    }
    crate::harness::workspace_harness().unwrap_or_default()
}

#[cfg(test)]
mod suggest_tests {
    use super::{at_token_start, parse_slash_command, read_error_info, session_chat_settings};
    use crate::oc::{CommandInfo, StoredMessage};
    use serde_json::json;

    fn cmd(name: &str) -> CommandInfo {
        CommandInfo {
            name_lower: name.to_lowercase(),
            name: name.into(),
            description: "".into(),
            source: "command".into(),
            skill_id: None,
        }
    }

    fn stored(id: &str, role: &str, info: serde_json::Value) -> StoredMessage {
        StoredMessage {
            id: id.into(),
            role: role.into(),
            created_ms: 0,
            info,
            parts: Vec::new(),
        }
    }

    #[test]
    fn at_token_positions() {
        assert_eq!(
            at_token_start("hello @src/ma"),
            Some(("hello ".len(), "src/ma".into()))
        );
        assert_eq!(at_token_start("@"), Some((0, "".into())));
        assert_eq!(at_token_start("mail me a@b.com"), None);
        assert_eq!(at_token_start("done @a b"), None);
        assert_eq!(at_token_start("plain"), None);
    }

    #[test]
    fn slash_parsing() {
        let commands = vec![cmd("init"), cmd("review")];
        assert_eq!(
            parse_slash_command("/init", &commands),
            Some(("init".into(), "".into()))
        );
        // args ride along, whitespace-normalized
        assert_eq!(
            parse_slash_command("/init fast", &commands),
            Some(("init".into(), "fast".into()))
        );
        assert_eq!(
            parse_slash_command("/review  the   diff ", &commands),
            Some(("review".into(), "the   diff".into()))
        );
        // unknown command and non-slash text are plain prompts
        assert_eq!(parse_slash_command("/nope", &commands), None);
        assert_eq!(parse_slash_command("plain text", &commands), None);
    }

    #[test]
    fn session_settings_come_from_last_assistant() {
        // the last assistant turn wins, even with later user messages
        let messages = vec![
            stored(
                "m1",
                "assistant",
                json!({"providerID": "a", "modelID": "old", "variant": "low"}),
            ),
            stored("m2", "user", json!({})),
            stored(
                "m3",
                "assistant",
                json!({"providerID": "a", "modelID": "new", "variant": "max"}),
            ),
            stored("m4", "user", json!({})),
        ];
        assert_eq!(
            session_chat_settings(&messages),
            Some(("a/new".into(), Some("max".into())))
        );
        // a model without a variant pick reads as the "(default)" sentinel case
        let messages = vec![stored(
            "m1",
            "assistant",
            json!({"providerID": "a", "modelID": "new"}),
        )];
        assert_eq!(
            session_chat_settings(&messages),
            Some(("a/new".into(), None))
        );
        // no assistant reply yet → keep the global seeds
        let messages = vec![stored("m1", "user", json!({}))];
        assert_eq!(session_chat_settings(&messages), None);
        assert_eq!(session_chat_settings(&[]), None);
        // malformed model fields fall back to the seeds too
        let messages = vec![stored(
            "m1",
            "assistant",
            json!({"providerID": "", "modelID": "new"}),
        )];
        assert_eq!(session_chat_settings(&messages), None);
    }

    #[test]
    fn error_reader_reports_retryable() {
        // real v1.19.4 shape: connection failures carry isRetryable in error.data
        let connection = json!({
            "sessionID": "s1",
            "error": {
                "name": "APIError",
                "data": {
                    "message": "Cannot connect to API: ECONNREFUSED: Unable to connect.",
                    "isRetryable": true,
                    "metadata": {"url": "http://127.0.0.1:1/v1/chat/completions"}
                }
            }
        });
        assert_eq!(
            read_error_info(&connection),
            (
                "Error: Cannot connect to API: ECONNREFUSED: Unable to connect.".into(),
                true
            )
        );
        // hard errors never retry, with or without the flag
        let quota = json!({"error": {"name": "APIError", "data": {"message": "quota exceeded", "isRetryable": false}}});
        assert!(!read_error_info(&quota).1);
        let auth = json!({"error": {"name": "ProviderAuthError", "message": "invalid api key"}});
        assert!(!read_error_info(&auth).1);
        assert!(!read_error_info(&json!({})).1);
    }

    #[test]
    fn body_limit_error_unwraps_quotes_and_explains_request_size() {
        let body_limit = json!({
            "error": {
                "name": "APIError",
                "data": {
                    "message": "\"Failed to buffer the request body: length limit exceeded\"",
                    "isRetryable": false
                }
            }
        });
        let (text, _) = read_error_info(&body_limit);
        assert!(
            text.starts_with("Error: Failed to buffer the request body")
                && !text.contains("\"Failed")
                && !text.ends_with('"'),
            "JSON-string quotes are unwrapped, not doubled: {text:?}"
        );
        assert!(
            text.contains("image") && text.contains("compact"),
            "body-limit hint points at large context/images and compaction: {text:?}"
        );
    }
}

#[cfg(test)]
mod time_tests {
    use super::relative_time_label;
    use chrono::Local;

    fn ago(days: i64) -> i64 {
        (Local::now() - chrono::Duration::days(days)).timestamp_millis()
    }

    #[test]
    fn ages_stay_relative() {
        assert_eq!(relative_time_label(ago(3)), "3d");
        assert_eq!(relative_time_label(ago(14)), "2w");
        assert_eq!(relative_time_label(ago(60)), "2mo");
        assert_eq!(relative_time_label(ago(400)), "1y");
    }
}

#[cfg(test)]
mod variant_lookup_tests {
    use super::{HarnessId, ModelInfo, variants_for_entry};

    fn info(key: &str, harness: HarnessId, variants: &[&str]) -> ModelInfo {
        ModelInfo {
            key: key.into(),
            harness,
            variants: variants.iter().map(|v| (*v).to_string()).collect(),
            context_limit: 0,
        }
    }

    /// The same model key exists in both catalogs; a variant pick must stay
    /// scoped to the harness the settings page is showing.
    #[test]
    fn variants_resolve_per_harness_and_model() {
        let infos = [
            info("zai/glm", HarnessId::from("opencode"), &["low", "max"]),
            info("zai/glm", HarnessId::from("opencode-v2"), &["max"]),
            info("no/tiers", HarnessId::from("opencode"), &[]),
        ];
        assert_eq!(
            variants_for_entry(&infos, &HarnessId::from("opencode"), "zai/glm"),
            ["low", "max"]
        );
        assert_eq!(
            variants_for_entry(&infos, &HarnessId::from("opencode-v2"), "zai/glm"),
            ["max"]
        );
        assert!(variants_for_entry(&infos, &HarnessId::from("opencode"), "no/tiers").is_empty());
        assert!(variants_for_entry(&infos, &HarnessId::from("opencode"), "missing").is_empty());
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    /// Tests that read or rewrite `HOME` take turns: the process environment
    /// is shared by every test in this binary.
    static HOME_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_home() -> MutexGuard<'static, ()> {
        HOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A store with no attached runtime for state-machine tests. It starts no
    /// runtime, door or network lane; events come in through the production
    /// runtime event handlers.
    pub(crate) fn test_store(cx: &mut gpui::TestAppContext) -> gpui::Entity<super::Store> {
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        cx.update(|cx| super::Store::new_unattached_for_test(cx, crate::flow::FlowSender(flow_tx)))
    }

    /// A scratch `HOME` for a test that reads or writes app state; pair it with
    /// [`lock_home`].
    pub(crate) struct HomeGuard {
        pub(crate) home: PathBuf,
        old_home: Option<OsString>,
        old_profile: Option<OsString>,
    }

    impl HomeGuard {
        pub(crate) fn new() -> Self {
            let home =
                std::env::temp_dir().join(format!("warp-agent-test-home-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).expect("scratch home");
            let old_home = std::env::var_os("HOME");
            let old_profile = std::env::var_os("USERPROFILE");
            // edition 2024 marks the process environment as unsafe to mutate
            unsafe {
                std::env::set_var("HOME", &home);
                std::env::set_var("USERPROFILE", &home);
            }
            Self {
                home,
                old_home,
                old_profile,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.old_home {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
                match &self.old_profile {
                    Some(value) => std::env::set_var("USERPROFILE", value),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }
}

#[cfg(test)]
mod command_flow_tests {
    use super::test_support::HomeGuard;
    use super::*;
    use serde_json::json;

    fn push_frame(
        store: &gpui::Entity<Store>,
        cx: &mut gpui::TestAppContext,
        frame: serde_json::Value,
    ) {
        store.update(cx, |store, cx| {
            store.on_runtime_event(
                crate::client::ClientEvent::Push {
                    subscription: None,
                    frame,
                },
                cx,
            );
        });
    }

    fn harness_event(
        harness: &str,
        session: &str,
        kind: &str,
        data: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "event": "harness-event",
            "harness": harness,
            "session": session,
            "type": kind,
            "data": data,
        })
    }

    fn status_frame(folder: &str, sessions: serde_json::Value) -> serde_json::Value {
        json!({
            "event": "status",
            "data": {
                "workspaces": [{
                    "path": folder,
                    "name": "workspace",
                    "general": false,
                    "connected": true,
                    "running": 0,
                    "sessions": sessions,
                }],
                "harnesses": [],
            },
        })
    }

    /// A title-only update arrives as a harness `session-changed` frame; the
    /// tile header and the sidebar row must both take the server's title,
    /// without waiting for a list refresh.
    #[gpui_kit::gpui::test]
    fn a_streamed_session_title_reaches_the_tile_and_the_sidebar(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        let key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                let key = store.seed_probe_tile(
                    &folder,
                    "probe-session",
                    DRAFT_TITLE,
                    Vec::new(),
                    false,
                    cx,
                );
                store.sessions.push(SessionItem {
                    id: "probe-session".into(),
                    title: DRAFT_TITLE.into(),
                    updated_ms: 1,
                    created_ms: 1,
                    is_pinned: false,
                    is_selected: false,
                    is_running: false,
                    is_editing: false,
                    draft_title: String::new(),
                });
                if let Some(ws) = store.workspace_by_path_mut(&folder) {
                    ws.state.sessions.push("probe-session".into());
                }
                store.sync_workspace_chats(cx);
                key
            })
        });

        push_frame(
            &store,
            cx,
            harness_event(
                "opencode",
                "probe-session",
                "session-changed",
                json!({"title": "Chat bubble polish"}),
            ),
        );

        store.read_with(cx, |store, _| {
            assert_eq!(
                store.tile_by_key(&key).expect("the tile is open").title,
                "Chat bubble polish"
            );
            assert_eq!(store.sessions[0].title, "Chat bubble polish");
            let ws = store
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == folder)
                .expect("the workspace exists");
            let chat = ws
                .chats
                .iter()
                .find(|chat| chat.id == "probe-session")
                .expect("the sidebar row exists");
            assert_eq!(chat.title, "Chat bubble polish");
        });
    }

    /// A subagent chat is not a top-level chat: the sidebar drops it and the
    /// parent's Agents section is what keeps it reachable, live or done.
    #[gpui_kit::gpui::test]
    fn a_subagent_chat_leaves_the_sidebar_but_stays_in_the_parent_agents(
        cx: &mut gpui::TestAppContext,
    ) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        let key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                if let Some(ws) = store.workspace_by_path_mut(&folder) {
                    // an earlier build persisted the child as a sidebar chat
                    ws.state.sessions.push("session-root".into());
                    ws.state.sessions.push("session-child".into());
                }
                store.seed_probe_tile(&folder, "session-root", "Root chat", Vec::new(), false, cx)
            })
        });

        // the runtime's status snapshot is the authoritative session list, so
        // the child is not a top-level row there ...
        push_frame(
            &store,
            cx,
            status_frame(
                &folder,
                json!([{
                    "id": "session-root",
                    "harness": "opencode",
                    "title": "Root chat",
                    "running": false,
                    "ownership": "runtime",
                }]),
            ),
        );
        // ... while the live harness event carries its parent link for the tree
        push_frame(
            &store,
            cx,
            harness_event(
                "opencode",
                "session-child",
                "session-created",
                json!({"title": "Child chat", "parent": "session-root"}),
            ),
        );

        store.read_with(cx, |store, _| {
            assert!(
                store.sessions.iter().all(|chat| chat.id != "session-child"),
                "the child is not a sidebar chat"
            );
            let ws = store
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == folder)
                .expect("workspace");
            assert!(
                !ws.state.sessions.iter().any(|id| id == "session-child"),
                "the status snapshot drops the child from the persisted list"
            );
            let tile = store.tile_by_key(&key).expect("parent tile");
            assert_eq!(tile.tile_agents.len(), 1, "the parent lists its child");
            assert_eq!(tile.tile_agents[0].session_id, "session-child");
            assert!(!tile.tile_agents[0].is_running);
            assert_eq!(tile.tile_agents_summary(), "1 done");
        });

        // the child's own status event turns its Agents row live
        push_frame(
            &store,
            cx,
            harness_event(
                "opencode",
                "session-child",
                "session-status",
                json!({"state": "busy"}),
            ),
        );
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("parent tile");
            assert!(tile.tile_agents.iter().all(|agent| agent.is_running));
            assert_eq!(tile.tile_agents_summary(), "1 running");
        });
    }

    #[gpui_kit::gpui::test]
    fn running_jobs_orders_chats_by_start_and_activity_follows(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            // the panel titles chats from their visible tile titles
            store.seed_probe_tile(&folder, "session-one", "First chat", Vec::new(), true, cx);
            store.seed_probe_tile(&folder, "session-two", "Second chat", Vec::new(), true, cx);

            let jobs = store.running_jobs();
            assert_eq!(
                jobs.iter()
                    .map(|job| job.title.as_str())
                    .collect::<Vec<_>>(),
                vec!["First chat", "Second chat"],
                "the panel lists chats in the order they started"
            );
            assert_eq!(
                jobs.iter()
                    .map(|job| job.detail.as_deref())
                    .collect::<Vec<_>>(),
                // the workspace name comes from the folder's basename
                vec![Some("workspace"), Some("workspace")],
            );
            // several jobs count; one names itself
            assert_eq!(store.activity().as_deref(), Some("2 running"));
            store.set_running(Some("session-one"), false);
            assert_eq!(store.activity().as_deref(), Some("Second chat"));
            assert_eq!(
                store.running_jobs()[0].title,
                "Second chat",
                "the surviving row keeps the list without reshuffling the gap"
            );
            store.set_running(Some("session-two"), false);
            assert_eq!(store.activity(), None);
        });
    }

    /// The plan's slice 3: a chat's flyout is its whole subtree in pre-order,
    /// so a depth ≥ 2 run appears under the chat that started it — not only
    /// under its direct parent — and a running root counts as one chat while
    /// its runs never inflate the title bar's count.
    #[gpui_kit::gpui::test]
    fn a_nested_run_shows_in_the_root_flyout_and_the_chat_count_stays_chats(
        cx: &mut gpui::TestAppContext,
    ) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        let key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                let key = store.seed_probe_tile(
                    &folder,
                    "session-root",
                    "Root chat",
                    Vec::new(),
                    true,
                    cx,
                );
                // a two-level run: root → child → grandchild
                store.track_session_info(
                    Some("session-child"),
                    Some("session-root"),
                    Some("Explore"),
                    None,
                );
                store.track_session_info(
                    Some("session-grandchild"),
                    Some("session-child"),
                    Some("Build"),
                    None,
                );
                store.set_running(Some("session-child"), true);
                store.set_running(Some("session-grandchild"), true);
                key
            })
        });

        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("root tile");
            let sessions: Vec<(&str, usize)> = tile
                .tile_agents
                .iter()
                .map(|row| (row.session_id.as_str(), row.depth))
                .collect();
            assert_eq!(
                sessions,
                vec![("session-child", 0), ("session-grandchild", 1)],
                "the root's flyout holds the whole subtree, indented"
            );
            assert!(
                store
                    .tile_by_key(&key)
                    .unwrap()
                    .tile_agents_summary()
                    .contains("2 running"),
                "the summary counts every live row"
            );
            // the chip and the OS title count chats, never runs
            assert_eq!(store.running_chats(), 1);
            assert_eq!(store.activity().as_deref(), Some("Root chat"));
            let panel = store.panel_rows();
            assert_eq!(
                panel
                    .iter()
                    .map(|row| (row.title.as_str(), row.depth))
                    .collect::<Vec<_>>(),
                vec![
                    ("Root chat", 0),
                    ("Explore → Root chat", 1),
                    ("Build → Explore", 2),
                ],
                "the panel hangs every run under its chat, one step per level"
            );
        });

        // the middle subagent's own chat sees its child, not its parent
        let child_key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.seed_probe_tile(
                    &folder,
                    "session-child",
                    "Explore → Root chat",
                    Vec::new(),
                    true,
                    cx,
                )
            })
        });
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.refresh_tile_agents();
                store.repaint(cx);
            })
        });
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&child_key).expect("child tile");
            assert_eq!(
                tile.tile_agents
                    .iter()
                    .map(|row| row.session_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["session-grandchild"],
                "a subagent chat lists its own subtree only"
            );
        });
    }

    /// Slice 3b: siblings under one parent come in start order, and a wide
    /// fan-out is a tree the flyout caps rather than a wall of rows.
    #[gpui_kit::gpui::test]
    fn sibling_runs_order_by_start_and_a_wide_fan_out_stays_a_tree(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                store.seed_probe_tile(&folder, "session-root", "Root chat", Vec::new(), true, cx);
                // two children started in this order, then one of them's own
                store.seed_probe_run("session-root", "session-a", "Explore");
                store.seed_probe_run("session-root", "session-b", "Build");
                store.seed_probe_run("session-a", "session-a2", "Test");
            });
        });

        store.read_with(cx, |store, _| {
            let tile = store.tile_for_session("session-root").expect("root tile");
            assert_eq!(
                tile.tile_agents
                    .iter()
                    .map(|row| (row.session_id.as_str(), row.depth))
                    .collect::<Vec<_>>(),
                vec![("session-a", 0), ("session-a2", 1), ("session-b", 0),],
                "pre-order: a child, its subtree, then the next sibling"
            );
            // every row carries the parent it hangs under, for its aria label
            assert_eq!(tile.tile_agents[1].parent_title, "Explore");
            assert_eq!(tile.tile_agents[2].parent_title, "Root chat");
            let rows = store.panel_rows();
            assert!(
                rows.iter().all(|row| row.status == "Running"),
                "a live run's row always carries a status word"
            );
        });
    }

    /// Slice 5b: a subagent's own chat never draws a permission or question
    /// card — every ask lands in the root chat of its lineage, and answering
    /// there replies with the asking session.
    #[gpui_kit::gpui::test]
    fn a_subagents_ask_lands_in_the_root_chat_not_its_own(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                store.seed_probe_tile(&folder, "session-root", "Root chat", Vec::new(), true, cx);
                store.seed_probe_run("session-root", "session-child", "Explore");
                store.seed_probe_run("session-child", "session-grandchild", "Build");
                // a tile of the grandchild's own, as a person would open it
                store.seed_probe_tile(
                    &folder,
                    "session-grandchild",
                    "Build chat",
                    Vec::new(),
                    true,
                    cx,
                );
                store.on_permission_asked(
                    &serde_json::json!({
                        "id": "perm-depth-2",
                        "sessionID": "session-grandchild",
                        "action": "bash",
                        "resources": ["run the tests"],
                    }),
                    true,
                    false,
                    cx,
                );
            });
        });

        store.read_with(cx, |store, _| {
            let root = store.tile_for_session("session-root").expect("root tile");
            assert!(
                root.items.iter().any(
                    |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-depth-2")
                ),
                "the ask lands in the root chat"
            );
            let own = store
                .tile_for_session("session-grandchild")
                .expect("the subagent's own chat");
            assert!(
                !own.items
                    .iter()
                    .any(|item| matches!(item.as_ref(), ChatItem::Permission(_))),
                "a subagent's own chat never draws the card"
            );
            let row = store
                .running_agents
                .iter()
                .find(|row| row.session_id == "session-grandchild")
                .expect("the asking run has a row");
            assert_eq!(row.status_word(), "Needs you");
        });
    }

    /// Slice 1: a `session/title` update carries no parent, and that must not
    /// read as "this session has no parent" — one title event used to wipe the
    /// mapping and the child's row.
    #[gpui_kit::gpui::test]
    fn a_parentless_title_update_keeps_the_subagent_mapping(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        store.update(cx, |store, cx| {
            store.track_session_info(
                Some("session-child"),
                Some("session-root"),
                Some("Explore"),
                None,
            );
            store.set_running(Some("session-child"), true);
            // the title fold: no parentID at all, only a title
            let kept = store.track_session_parent(Some("session-child"), None, false, None, None);
            assert!(!kept, "an unchanged event reports no change");
            assert_eq!(
                store
                    .subagent_by_session
                    .get("session-child")
                    .map(|info| info.parent_session_id.as_str()),
                Some("session-root"),
                "the parent survives a title update"
            );
            assert!(
                store
                    .running_agents
                    .iter()
                    .any(|row| row.session_id == "session-child"),
                "the child keeps its row"
            );

            // an event that explicitly says there is no parent still detaches
            let detached =
                store.track_session_parent(Some("session-child"), None, true, None, None);
            assert!(detached);
            assert!(!store.subagent_by_session.contains_key("session-child"));
            let _ = cx;
        });
    }

    /// The plan's slice 5: a card that is still pending when its chat closes
    /// goes back to the parked map, so reopening the chat brings it back once —
    /// A harness may have no pull that could restore a card the store dropped.
    #[gpui_kit::gpui::test]
    fn closing_a_chat_with_a_pending_card_parks_it_and_reopening_restores_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        let key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                // the ask comes from a grandchild: decision B keeps the card in
                // the root chat, and the run row marks the asking session
                store.track_session_info(
                    Some("session-child"),
                    Some("session-root"),
                    Some("Explore"),
                    None,
                );
                store.track_session_info(
                    Some("session-grandchild"),
                    Some("session-child"),
                    Some("Build"),
                    None,
                );
                let key = store.seed_probe_tile(
                    &folder,
                    "session-root",
                    "Root chat",
                    Vec::new(),
                    true,
                    cx,
                );
                // a blocked run is a running one: the card parks the turn
                store.set_running(Some("session-child"), true);
                store.set_running(Some("session-grandchild"), true);
                store.on_permission_asked(
                    &serde_json::json!({
                        "id": "perm-1",
                        "sessionID": "session-grandchild",
                        "action": "bash",
                        "resources": ["rm -rf build"],
                    }),
                    true,
                    false,
                    cx,
                );
                key
            })
        });

        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("root tile");
            assert!(
                tile.items.iter().any(
                    |item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-1")
                ),
                "the grandchild's card lands in the root chat"
            );
            let row = store
                .running_agents
                .iter()
                .find(|row| row.session_id == "session-grandchild")
                .expect("the grandchild has a row");
            assert!(row.needs_attention, "the asking run says Needs you");
            assert_eq!(row.status_word(), "Needs you");
        });

        // closing the chat parks the card instead of losing it
        cx.update(|cx| {
            store.update(cx, |store, cx| store.detach_tile(&key, cx));
        });
        store.read_with(cx, |store, _| {
            let parked = store
                .pending_by_session
                .get("session-root")
                .expect("the card is parked under its owner");
            assert_eq!(parked.len(), 1);
            assert_eq!(parked[0].id, "perm-1");
            assert!(store.tile_by_key(&key).is_none(), "the chat is closed");
        });

        // reopening restores exactly one card
        let reopened = cx.update(|cx| {
            store.update(cx, |store, cx| {
                let reopened = store.seed_probe_tile(
                    &folder,
                    "session-root",
                    "Root chat",
                    Vec::new(),
                    true,
                    cx,
                );
                store.flush_pending_permissions("session-root", cx);
                store.flush_pending_questions("session-root", cx);
                reopened
            })
        });
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&reopened).expect("reopened tile");
            let cards = tile
                .items
                .iter()
                .filter(|item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "perm-1"))
                .count();
            assert_eq!(cards, 1, "the reopened chat holds the card once");
            assert!(
                store
                    .pending_by_session
                    .get("session-root")
                    .is_none_or(|parked| parked.is_empty()),
                "the parked copy is spent"
            );
        });
    }
}

#[cfg(test)]
mod lineage_tests {
    use super::{
        HarnessId, HashMap, KeyMap, SubagentInfo, lineage_harness, lineage_workspace_path,
    };

    fn subagent(parent: &str) -> SubagentInfo {
        SubagentInfo {
            parent_session_id: parent.to_string(),
            agent: "Explore".to_string(),
        }
    }

    #[test]
    fn a_nested_subagent_climbs_to_the_root_workspace() {
        let mut workspaces = HashMap::new();
        workspaces.insert("session-root".to_string(), "/repo".to_string());
        let mut subagents = HashMap::new();
        subagents.insert("child".to_string(), subagent("session-root"));
        subagents.insert("grandchild".to_string(), subagent("child"));

        assert_eq!(
            lineage_workspace_path("grandchild", &workspaces, &subagents).as_deref(),
            Some("/repo"),
            "a depth-2 session answers with its root chat's folder"
        );
    }

    #[test]
    fn a_workspace_of_its_own_wins_over_the_lineage() {
        let mut workspaces = HashMap::new();
        workspaces.insert("session-root".to_string(), "/repo".to_string());
        workspaces.insert("child".to_string(), "/worktree".to_string());
        let mut subagents = HashMap::new();
        subagents.insert("child".to_string(), subagent("session-root"));

        assert_eq!(
            lineage_workspace_path("child", &workspaces, &subagents).as_deref(),
            Some("/worktree")
        );
    }

    #[test]
    fn an_unknown_session_has_no_folder() {
        assert_eq!(
            lineage_workspace_path("stray", &HashMap::new(), &HashMap::new()),
            None
        );
    }

    #[test]
    fn a_parent_cycle_stops_instead_of_looping() {
        let mut subagents = HashMap::new();
        subagents.insert("a".to_string(), subagent("b"));
        subagents.insert("b".to_string(), subagent("a"));

        assert_eq!(
            lineage_workspace_path("a", &HashMap::new(), &subagents),
            None,
            "the depth cap ends a malformed chain"
        );
    }

    #[test]
    fn a_subagent_inherits_its_owners_harness() {
        let mut harnesses = KeyMap::new();
        harnesses.insert("session-root".to_string(), HarnessId::from("opencode-v2"));
        let mut subagents = HashMap::new();
        subagents.insert("child".to_string(), subagent("session-root"));
        subagents.insert("grandchild".to_string(), subagent("child"));

        assert_eq!(
            lineage_harness("grandchild", &harnesses, &subagents),
            HarnessId::from("opencode-v2"),
            "an unmarked subagent follows the chat that spawned it"
        );
    }

    #[test]
    fn a_subagents_own_harness_wins_over_the_lineage() {
        let mut harnesses = KeyMap::new();
        harnesses.insert("session-root".to_string(), HarnessId::from("opencode-v2"));
        harnesses.insert("child".to_string(), HarnessId::from("opencode"));
        let mut subagents = HashMap::new();
        subagents.insert("child".to_string(), subagent("session-root"));

        assert_eq!(
            lineage_harness("child", &harnesses, &subagents),
            HarnessId::from("opencode")
        );
    }
}

#[cfg(test)]
mod stream_state_tests {
    use super::*;
    use crate::store::test_support::{HomeGuard, lock_home};
    use serde_json::json;

    fn push(cx: &mut gpui::TestAppContext, store: &gpui::Entity<Store>, frame: serde_json::Value) {
        store.update(cx, |store, cx| {
            store.on_runtime_event(
                crate::client::ClientEvent::Push {
                    subscription: None,
                    frame,
                },
                cx,
            );
        });
    }

    /// A ready app-scoped harness is a live runtime even though it has no
    /// per-workspace `runtimes` entry. Queued prompts and Steer use this fact.
    #[gpui_kit::gpui::test]
    fn a_ready_app_scoped_harness_reads_as_a_live_runtime(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        store.update(cx, |store, _| {
            store
                .ui
                .harness_by_session
                .insert("s-v2".into(), HarnessId::from("opencode-v2"));
            store.runtime_harnesses.insert(
                HarnessId::from("opencode-v2"),
                RuntimeHarness {
                    state: "ready".into(),
                },
            );
            assert!(store.has_runtime("s-v2"));
            store.runtime_harnesses.insert(
                HarnessId::from("opencode-v2"),
                RuntimeHarness {
                    state: "stopped".into(),
                },
            );
            assert!(
                !store.has_runtime("s-v2"),
                "a stopped managed harness is not a live runtime"
            );
        });
    }

    /// A stream that has no live connection must read as "down", not as
    /// "reconnecting": the health poll can still answer ready, and the head
    /// is the only place that difference is visible. Both states arrive as
    /// runtime harness frames.
    #[gpui_kit::gpui::test]
    fn a_failed_stream_reads_as_down_and_not_as_reconnecting(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
            });
        });
        // the runtime status snapshot makes the workspace live
        push(
            cx,
            &store,
            json!({
                "event": "status",
                "data": {
                    "workspaces": [{
                        "path": folder,
                        "name": "workspace",
                        "connected": true,
                        "running": 0,
                        "sessions": [],
                    }],
                    "harnesses": [],
                },
            }),
        );
        push(
            cx,
            &store,
            json!({
                "event": "harness-event",
                "harness": "opencode",
                "type": "disconnected",
                "data": {"reason": "stream gone"},
            }),
        );
        store.read_with(cx, |store, _| {
            assert!(store.stream_down(None));
            assert!(!store.stream_reconnecting(None));
            assert!(store.any_stream_down());
            assert!(!store.any_stream_reconnecting());
        });
        // a reconnecting stream is the other state, and neither claims the other
        push(
            cx,
            &store,
            json!({
                "event": "harness-event",
                "harness": "opencode",
                "type": "reconnecting",
                "data": {"attempt": 3},
            }),
        );
        store.read_with(cx, |store, _| {
            assert!(store.stream_reconnecting(None));
            assert!(!store.stream_down(None));
            assert!(!store.any_stream_down());
            assert!(store.any_stream_reconnecting());
        });
        // connected clears both
        push(
            cx,
            &store,
            json!({
                "event": "harness-event",
                "harness": "opencode",
                "type": "connected",
                "data": {},
            }),
        );
        store.read_with(cx, |store, _| {
            assert!(!store.stream_reconnecting(None));
            assert!(!store.stream_down(None));
            assert!(!store.any_stream_down());
        });
    }
}

#[cfg(test)]
mod harness_settings_tests {
    use super::*;
    use crate::store::test_support::{HomeGuard, lock_home};
    use serde_json::json;

    #[gpui_kit::gpui::test]
    fn disabling_a_harness_falls_back_the_default_and_keeps_one(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        store.update(cx, |store, cx| {
            store
                .set_harness_enabled("opencode-v2", true, cx)
                .expect("opencode-v2 can be enabled");
            store.settings.default_harness = HarnessId::from("opencode-v2");
        });
        store.update(cx, |store, cx| {
            store
                .set_harness_enabled("opencode", false, cx)
                .expect("opencode can be disabled while opencode-v2 is on");
        });
        store.read_with(cx, |store, _| {
            assert!(!store.harness_id_enabled("opencode"));
            assert_eq!(
                store.settings.default_harness,
                HarnessId::from("opencode-v2")
            );
        });
        store.update(cx, |store, cx| {
            assert!(store.set_harness_enabled("opencode-v2", false, cx).is_err());
            assert!(store.harness_id_enabled("opencode-v2"));
        });
    }

    /// The Settings server row reads the runtime's reported harness state, not
    /// an adapter the GUI owns.
    #[gpui_kit::gpui::test]
    fn the_harness_server_view_reads_the_runtime_status_snapshot(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        let attached = HarnessId::new("opencode-v2");
        store.read_with(cx, |store, _| {
            let view = store.harness_server(&attached);
            assert!(!view.live);
            assert!(!view.connecting);
            assert_eq!(view.state, "stopped");
        });
        store.update(cx, |store, cx| {
            store.on_runtime_event(
                crate::client::ClientEvent::Push {
                    subscription: None,
                    frame: json!({
                        "event": "status",
                        "data": {
                            "workspaces": [],
                            "harnesses": [
                                {"id": "opencode-v2", "state": "starting"},
                                {"id": "opencode", "state": "ready"},
                            ],
                        },
                    }),
                },
                cx,
            );
        });
        store.read_with(cx, |store, _| {
            let starting = store.harness_server(&attached);
            assert!(starting.connecting, "starting is the connecting state");
            assert!(!starting.live);
            let opencode = store.harness_server(&HarnessId::new("opencode"));
            assert!(opencode.live);
            assert!(!opencode.connecting);
            assert_eq!(opencode.state, "ready");
        });
    }

    #[gpui_kit::gpui::test]
    fn a_disabled_harness_refuses_sends_with_a_note(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        let key = store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            store.new_chat(cx);
            let key = store.focused_tile.clone().expect("draft");
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.harness = HarnessId::from("opencode-v2");
                tile.input = "hello".into();
            }
            if let Some(entry) = store.settings.harnesses.get_mut("opencode-v2") {
                entry.enabled = false;
            }
            store.send_from_tile(&key, cx);
            key
        });
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("draft");
            assert!(
                tile.items.iter().any(|item| matches!(
                    item.as_ref(),
                    ChatItem::SystemNote { text, is_error: true, .. }
                        if text.contains("is disabled")
                )),
                "the send is refused with a note"
            );
            assert_eq!(tile.input, "hello", "the text stays in the composer");
        });
    }

    /// A status snapshot that reports a session idle clears a run the store
    /// believed was still active (its idle event never arrived).
    #[gpui_kit::gpui::test]
    fn a_status_row_that_is_not_running_clears_a_stuck_run(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = super::test_support::test_store(cx);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            store.set_running(Some("session-stuck"), true);
            assert!(store.is_busy("session-stuck"));
            store.on_runtime_event(
                crate::client::ClientEvent::Push {
                    subscription: None,
                    frame: json!({
                        "event": "status",
                        "data": {
                            "workspaces": [{
                                "path": folder,
                                "name": "workspace",
                                "connected": true,
                                "running": 0,
                                "sessions": [{
                                    "id": "session-stuck",
                                    "harness": "opencode",
                                    "title": "Stuck",
                                    "running": false,
                                    "ownership": "runtime",
                                }],
                            }],
                            "harnesses": [],
                        },
                    }),
                },
                cx,
            );
        });
        store.read_with(cx, |store, _| {
            assert!(
                !store.is_busy("session-stuck"),
                "the status snapshot is the authority: a row that is not running clears the set"
            );
        });
    }

    /// A workspace-scoped draft must not inherit the remembered agent preset: its
    /// catalog never lists that name.
    #[gpui_kit::gpui::test]
    fn a_v1_draft_does_not_inherit_a_remembered_agent(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.settings.default_harness = HarnessId::from("opencode");
                store.ui.agent = Some("standard".into());
                let tile = store.create_tile(cx);
                assert_eq!(tile.harness, HarnessId::from("opencode"));
                assert!(
                    tile.selected_agent.is_none(),
                    "v1 must not carry the remembered agent"
                );
            });
        });
    }

    /// The attached v2 catalog has its own agents too; the remembered preset must
    /// not ride a v2 draft either.
    #[gpui_kit::gpui::test]
    fn a_v2_draft_does_not_inherit_a_remembered_agent(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = super::test_support::test_store(cx);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store
                    .set_harness_enabled("opencode-v2", true, cx)
                    .expect("v2 can be enabled");
                store
                    .set_harness_enabled("opencode", false, cx)
                    .expect("opencode-v2 keeps the app usable");
                store.settings.default_harness = HarnessId::from("opencode-v2");
                store.ui.agent = Some("standard".into());
                let tile = store.create_tile(cx);
                assert_eq!(tile.harness, HarnessId::from("opencode-v2"));
                assert!(
                    tile.selected_agent.is_none(),
                    "v2 must not carry the remembered agent"
                );
            });
        });
    }
}
