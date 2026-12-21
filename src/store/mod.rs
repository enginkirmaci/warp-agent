//! The full application state: workspaces, servers, the shared tile grid,
//! transcripts, queues, permissions, questions and subagent tracking. A 1:1
//! port of MainViewModel + ChatTileViewModel + the ChatItems model.

use crate::harness::{Harness, HarnessConfig, HarnessId, TaskStatus, ToolStatus};
use crate::oc::{self, ApiRequest, CommandInfo, ModelInfo, NetCommand, SessionInfo, StoredMessage};
// the store's event intake is public, so its event type is reachable from here
pub use crate::oc::UiEvent;
use crate::settings::{AppSettings, UiState, WorkspaceState};
// the stage's arrangement is read through the store, so its type travels with
// the module that answers it
pub use crate::settings::ChatLayout;
mod flow;
pub mod ipc;
// the impl Store continuation modules, one per section
mod alerts;
mod chat_flow;
mod events;
mod harness_events;
mod items;
mod notes;
mod parsing;
mod permissions;
mod runs;
mod runtime;
mod sessions;
mod sidebar;
mod streaming;
mod tile;
use crate::theme::{self, AccentColors, FontTokens};
use chrono::{Local, TimeZone, Timelike};
pub use flow::*;
use gpui::prelude::*;
use gpui::{App, Context, Entity};
pub use items::*;
use items::{
    CRASH_RESTART_RESET_AFTER, MAX_AUTO_RETRY, MAX_CRASH_RESTARTS, PromptPayload, retry_backoff,
};
pub use parsing::*;
use parsing::{fork_transcript, lookup_context_limit};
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
    if commands.iter().any(|c| c.name == name) {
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

    pub is_server_running: bool,
    pub auto_allow: bool,
    /// Whether the typed harness-event path is live; every adapter, managed or
    /// attached, feeds it.
    harness_ingest: bool,
    /// Attached harness adapters while the app has them, by registry id; each
    /// event stream is pumped into the typed store path by a spawned task.
    /// Managed harnesses live on the net thread's host instead.
    attached: BTreeMap<HarnessId, Box<dyn Harness>>,
    /// Attached harnesses whose `start()` is running on a background executor.
    ///
    /// `Harness::start` blocks — opencode v2 shells out to `service status`
    /// and polls up to 12.5 s, opencode v1 waits on `block_on` — so it must
    /// never run here. The entry is inserted before the work is sent and
    /// removed when its result lands, and its presence is what makes a second
    /// click during the boot a no-op instead of a second attach.
    ///
    /// The value is when the attach started, and it is what makes the entry
    /// **self-expiring**: [`Self::is_attaching`] reads a deadline off it, so
    /// the row stops saying "Connecting…" even if every timer that drains the
    /// answer lane was dropped. [`Store::expire_attaches`] turns such an entry
    /// into the same named failure a real `Err` produces.
    attaching: BTreeMap<HarnessId, AttachStamp>,
    /// The serial of the last attach any harness started; each start stamps
    /// its id with it, and an answer whose serial no longer matches is stale.
    attach_attempt: u64,
    /// How long one attach may stay in `attaching`. The longest boot the
    /// adapters can honestly run is opencode v1's 25 s launch timeout (or
    /// opencode v2's 12.5 s poll ladder after its `service start`); the
    /// deadline is set well past that so a slow but genuine boot is never cut
    /// off, and bounded so the row can never say "Connecting…" forever.
    attach_deadline: Duration,
    /// The lane a background attach answers on. Its sender is cloned into the
    /// background task; the store drains the receiver once a boot is in flight
    /// ([`Self::drain_attaches`]) and never blocks on it.
    attach_tx: async_channel::Sender<AttachOutcome>,
    attach_rx: async_channel::Receiver<AttachOutcome>,
    /// Last attach failure per attached harness, surfaced by settings/door.
    pub attached_status: BTreeMap<HarnessId, String>,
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
    net: crate::oc::NetSender,
    /// T22 runtime-client mode: production uses the protocol-4 adapter and a
    /// dummy net lane; legacy probes keep the old lane until T24 migrates them.
    runtime_mode: bool,
    /// T24 probe seam: a scenario probing the worktree UI state machine on the
    /// runtime store asks the legacy prepare step to run until T24b gives the
    /// GUI a runtime-safe worktree worker.
    probe_worktree_prepare: bool,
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
    runtime_recovered_notes: HashMap<String, Vec<(String, bool)>>,
    /// Durable run ids whose terminal outcome was already observed/applied
    /// (terminal run-state or an applied recovery detail). Active runs and
    /// transcript loads never mark a run seen, so a run active at disconnect
    /// can still recover when its terminal snapshot arrives.
    runtime_seen_runs: HashSet<String>,
    /// Sessions whose runtime transcript request is already in flight.
    runtime_opening_sessions: HashSet<String>,
    runtime_attached: bool,
    /// Snapshot reconciliation gate: live Push and Ask events are buffered in
    /// wire order until the fresh status/settings/runs snapshots are applied,
    /// then replayed (never dropped/reordered).
    runtime_reconciling: bool,
    runtime_pending_events: Vec<RuntimeBufferedEvent>,
    runtime_replaying_pushes: bool,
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
    /// last prompt per session, replayed when a turn dies retryable
    last_prompt_by_session: HashMap<String, PromptPayload>,
    /// sessions whose turn died retryable; their next session.idle re-sends
    retry_due_by_session: HashSet<String>,
    /// consecutive crash restarts per workspace, with the last crash time;
    /// the count decays after a long stable stretch
    crash_restarts: HashMap<String, (u32, Instant)>,
    /// The one evolving "connection lost" note per workspace: (tile key, note
    /// key, last event). Drops within oc::RECONNECT_RESET_AFTER of the last
    /// event update that note in place (its count climbs) instead of stacking
    /// a new card per drop.
    reconnect_notes: HashMap<String, (String, usize, Instant)>,
    pub queue: Vec<QueueEntry>,
    workspace_generation: u64,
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
    /// auto-allow countdowns keyed by permission id
    countdowns: HashMap<String, i64>,
    /// The composer's ↑ history, oldest first; one global list seeded from
    /// `ui.prompt_history` and mirrored back there on every send.
    prompt_history: Vec<String>,
    /// draft tiles whose session creation is in flight, with the send payload
    /// (text + attachments) stashed until the reply lands
    pending_sends: Vec<(String, String, Vec<AttachmentItem>)>,
    /// harness of each in-flight session create, FIFO-aligned with
    /// pending_sends so the create reply can record the right backend
    pending_create_harness: std::collections::VecDeque<(String, HarnessId)>,
    /// shared-server drafts parked while its process starts: (tile key, text,
    /// attachments, workspace folder). ServerStarted converts them into
    /// pending_sends + CreateSessionIn pairs.
    pending_shared_drafts: Vec<(String, String, Vec<AttachmentItem>, String)>,
    /// chat tiles whose send is parked on an attached harness's boot: `start`
    /// runs on a background executor, so the prompt stays in the tile until
    /// the adapter lands. The successful attach resumes it.
    pending_attached_sends: Vec<(String, HarnessId)>,
    /// chats clicked while their attached adapter was still booting: the read
    /// is the adapter's own, so it can only run once the attach lands.
    pending_attached_opens: Vec<(HarnessId, String)>,
    /// workspaces started by Restore whose open-tile lists reload on ServerStarted
    pending_restores: Vec<(String, Vec<String>)>,
    /// chats requested while their workspace server was still starting
    pending_opens: Vec<(String, String)>,
    /// sends parked because the chat's server had idled out; they flow when
    /// ServerStarted lands for their net key
    pending_session_sends: Vec<(String, String, String, Vec<AttachmentItem>)>,
    /// Whether a workspace folder is a git repository, for the worktree
    /// toggle's visibility: filled by the net thread, cached per folder.
    repository_probes: HashMap<String, bool>,
    /// Folders with a repository probe in flight.
    repository_probing: HashSet<String>,
    /// Linked worktrees by their repository's main checkout, branch-sorted.
    worktrees_by_parent: HashMap<String, Vec<WorktreeEntry>>,
    /// Every linked-worktree folder: its own row is hidden, and it never
    /// offers a worktree of its own.
    worktree_folders: HashSet<String>,
    /// last user/turn activity per net key; the idle sweep stops opencode
    /// servers that stay quiet past the configured minutes
    server_activity: HashMap<String, Instant>,
    /// last idle-server sweep, so the 1 Hz tick only runs it every 30 s
    last_idle_sweep: Option<Instant>,
    /// tile whose flyout should spring open after a live todo batch
    pub todos_spring: Option<String>,
    /// when the last coalesced stream repaint ran; None = never
    stream_repaint_last: Option<Instant>,
    /// a deferred stream repaint is already scheduled
    stream_repaint_scheduled: bool,
    /// tiles whose transcript changed since the last stream flush; flushed
    /// as per-tile revision bumps, never as a store-level notify
    stream_dirty: Vec<String>,
    /// one-shot prompts Warp Station runs through the warp-agent door, keyed by wire id
    ipc_runs: HashMap<u64, ipc::IpcRun>,
    /// Runs a door client cancelled before their session existed. The run's
    /// entry leaves `ipc_runs` at once — that is what answers "cancelled" —
    /// but the abort itself is only legal once the session exists and reads
    /// busy, so what the abort needs is latched here and honoured then.
    /// Without it a cancelled turn streams on with nothing watching it.
    ipc_cancel_pending: HashMap<u64, ipc::CancelledRun>,
    /// Sessions a background door run owns: never listed in a workspace's
    /// sidebar section even when a server session list names them (their
    /// list refresh races the run), and forgotten when the run retires.
    hidden_sessions: HashSet<String>,
    /// Chat ids the user deleted, persisted in ui.json. dsh's archive set is
    /// per-process, so its `session/list` can still name a deleted chat after
    /// the app restarts; these ids are filtered out of every list.
    deleted_sessions: HashSet<String>,
    /// the door's models command parked while a server spins up, with the
    /// harness it asked for (None = any)
    /// Door `models` requests parked on a server start or a refresh. A list,
    /// not a single slot: a second client (or the settings refresh while the
    /// page's first load is still in flight) must not drop the first reply.
    ipc_models_waiters: Vec<(Option<HarnessId>, crate::ipc::Reply)>,
    /// Door `harness` calls parked on a net-thread answer, keyed by call id;
    /// a timeout task sweeps one that the net thread never answers.
    ipc_harness_calls: std::collections::BTreeMap<u64, crate::ipc::Reply>,
    /// Door `harness start` calls parked on a ServerStarted fact:
    /// `(harness, call id in ipc_harness_calls)`.
    ipc_harness_start_calls: Vec<(HarnessId, u64)>,
    /// The next door harness call id.
    next_ipc_harness_call: u64,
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
    /// path; filled on ServerStarted and refreshed when a slash menu opens.
    pub commands: HashMap<String, Vec<CommandInfo>>,
    /// The attached harness's location-independent command/skill catalog;
    /// its slash menu is not tied to a workspace server key.
    pub attached_commands: BTreeMap<HarnessId, Vec<CommandInfo>>,
    /// Net keys whose command list is in flight (the menu says loading until
    /// the answer lands, instead of the false "no server commands").
    commands_loading: HashSet<String>,
    /// shared-server drafts whose slash menu asked for the agent-scoped catalog before
    /// the chat had a session; the session-create reply drains them.
    pending_command_tiles: HashSet<String>,
    /// The workspace's configured MCP server names, keyed by workspace folder
    /// path; filled on ServerStarted (GET /config "mcp" section). Drives the
    /// composer's MCP toggle.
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

/// Ordered protocol-4 snapshots fetched on one worker: status first (so
/// external ownership is known before filtering), subscribe before the slow
/// models/asks/runs fetches, and runs last (newest-first). Live Push/Ask
/// events are buffered by the Store until this bundle is applied.
pub struct RuntimeSnapshots {
    pub subscribe: Result<serde_json::Value, crate::client::ClientError>,
    pub settings: Result<serde_json::Value, crate::client::ClientError>,
    pub status: Result<serde_json::Value, crate::client::ClientError>,
    pub models: Result<serde_json::Value, crate::client::ClientError>,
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
}

/// One asynchronous protocol-4 result delivered back to the GPUI store.
#[allow(clippy::large_enum_variant)]
enum RuntimeOutcome {
    Prompt {
        tile_key: String,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Settings {
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Models {
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Agents {
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    AskReply {
        kind: &'static str,
        id: String,
        is_auto: bool,
        result: Result<serde_json::Value, crate::client::ClientError>,
    },
    Cancelled {
        run: String,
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
        result: Result<RuntimeSnapshots, String>,
    },
    Ensure {
        result: Result<(), String>,
    },
}

/// The answer one background attach sends back to the store.
///
/// `Harness::start` blocks (opencode v2 shells out and polls up to 12.5 s), so
/// the store never calls it inline. The adapter travels back here on success —
/// that is the only way a `Box<dyn Harness>` moves from a background thread
/// into the store — and [`Store::attached`] is filled from it, never before
/// it. A failure carries the reason the settings row and the door report.
///
/// `attempt` is the serial of the attach that produced this answer. The store
/// records the serial with the start, so an answer from an attach that already
/// expired (or that a newer click superseded) is recognised and dropped instead
/// of installing an adapter the current state did not ask for.
enum AttachOutcome {
    Ready {
        harness: HarnessId,
        attempt: u64,
        adapter: Box<dyn Harness>,
    },
    Failed {
        harness: HarnessId,
        attempt: u64,
        detail: String,
    },
}

/// How often a foreground attach drain wakes to look for an answer.
const ATTACH_POLL: Duration = Duration::from_millis(50);

/// One attach in flight: when it started and which serial it carries.
#[derive(Clone, Copy, Debug)]
struct AttachStamp {
    started: Instant,
    attempt: u64,
}

/// How long one attach may stay in flight before the store retires it as
/// unanswered.
///
/// The longest honest boot is opencode v1's 25 s launch timeout, and opencode
/// v2's `service start` plus its 12.5 s poll ladder; 60 s is past all of them
/// with room for a machine under load, so no genuine boot is cut off. It is
/// deliberately not unlimited: both timers that read the answer lane are
/// best-effort (this gpui rev does not service cross-thread channel wakeups on
/// foreground tasks), and a row that says "Connecting…" forever is a lie the
/// settings page cannot correct from anywhere else.
const ATTACH_DEADLINE: Duration = Duration::from_secs(60);

/// Posts one attach outcome onto the store's lane.
///
/// A closure, not an `await`: the background task ends here, and the lane is
/// unbounded and drained every [`ATTACH_POLL`], so there is nothing to wait on.
fn send_attach(tx: &async_channel::Sender<AttachOutcome>, outcome: AttachOutcome) {
    if let Err(err) = tx.send_blocking(outcome) {
        tracing::warn!("attach lane closed: {err}");
    }
}

/// A /find/file answer as delivered to the @ mention menu.
pub struct FileSuggest {
    pub ws_key: String,
    pub query: String,
    pub paths: Vec<String>,
}

impl Store {
    pub fn new(
        cx: &mut App,
        net: crate::oc::NetSender,
        flow_tx: crate::flow::FlowSender,
    ) -> Entity<Self> {
        Self::build(cx, net, flow_tx, false)
    }

    fn build(
        cx: &mut App,
        net: crate::oc::NetSender,
        flow_tx: crate::flow::FlowSender,
        runtime_mode: bool,
    ) -> Entity<Self> {
        // Runtime mode starts from defaults: no settings.json/model-cache read
        // and no legacy startup side effects. The protocol-4 snapshot fills
        // settings/models immediately after attach.
        let settings = if runtime_mode {
            AppSettings::default()
        } else {
            AppSettings::load()
        };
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
        let mut model_infos = Vec::new();
        // one lane for every contested attach's answer: bounded only by how
        // many attached harnesses the registry has, and the store removes an
        // id from `attaching` the moment its answer lands
        let (attach_tx, attach_rx) = async_channel::unbounded();
        let (runtime_tx_init, runtime_rx_init) = async_channel::unbounded();
        let mut variants_by_model = HashMap::new();
        let mut context_limit_by_model = HashMap::new();
        let cached_models = if runtime_mode {
            Vec::new()
        } else {
            crate::settings::load_models_cache()
        };
        for model in cached_models {
            let key = model.key.trim().to_string();
            if key.is_empty() || key.starts_with('(') {
                continue;
            }
            if !startup_models.contains(&key) {
                startup_models.push(key.clone());
            }
            if !model.variants.is_empty() {
                variants_by_model.insert(key.clone(), model.variants.clone());
            }
            context_limit_by_model.insert(key, model.context_limit);
            model_infos.push(model);
        }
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
            is_server_running: false,
            auto_allow,
            harness_ingest: true,
            attached: BTreeMap::new(),
            attaching: BTreeMap::new(),
            attach_attempt: 0,
            attach_deadline: ATTACH_DEADLINE,
            attach_tx,
            attach_rx,
            attached_status: BTreeMap::new(),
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
            net,
            runtime_mode,
            probe_worktree_prepare: false,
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
            runtime_ensure: None,
            runtime_ensuring: false,
            runtime_ensure_attempts: 0,
            runtime_intentional_shutdown: false,
            runtime_recovered_runs: HashSet::new(),
            runtime_recovered_notes: HashMap::new(),
            runtime_seen_runs: HashSet::new(),
            runtime_opening_sessions: HashSet::new(),
            runtime_attached: false,
            runtime_reconciling: false,
            runtime_pending_events: Vec::new(),
            runtime_replaying_pushes: false,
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
            last_prompt_by_session: HashMap::new(),
            retry_due_by_session: HashSet::new(),
            crash_restarts: HashMap::new(),
            reconnect_notes: HashMap::new(),
            queue: Vec::new(),
            workspace_generation: 0,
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
            countdowns: HashMap::new(),
            prompt_history: chat_flow::seed_prompt_history(
                ui.prompt_history.clone(),
                chat_flow::PROMPT_HISTORY_CAP,
            ),
            pending_sends: Vec::new(),
            pending_create_harness: std::collections::VecDeque::new(),
            pending_shared_drafts: Vec::new(),
            pending_attached_sends: Vec::new(),
            pending_attached_opens: Vec::new(),
            pending_restores: Vec::new(),
            pending_opens: Vec::new(),
            pending_session_sends: Vec::new(),
            repository_probes: HashMap::new(),
            repository_probing: HashSet::new(),
            worktrees_by_parent: HashMap::new(),
            worktree_folders: HashSet::new(),
            server_activity: HashMap::new(),
            last_idle_sweep: None,
            todos_spring: None,
            stream_repaint_last: None,
            stream_repaint_scheduled: false,
            stream_dirty: Vec::new(),
            tile_placeholder: None,
            pending_banner: None,
            pending_image_preview: None,
            notices: crate::notices::Notices::default(),
            window_focused: None,
            ipc_runs: HashMap::new(),
            ipc_cancel_pending: HashMap::new(),
            hidden_sessions: HashSet::new(),
            deleted_sessions: ui.deleted_sessions.iter().cloned().collect(),
            ipc_models_waiters: Vec::new(),
            ipc_harness_calls: std::collections::BTreeMap::new(),
            ipc_harness_start_calls: Vec::new(),
            next_ipc_harness_call: 1,
            commands: HashMap::new(),
            attached_commands: BTreeMap::new(),
            commands_loading: HashSet::new(),
            pending_command_tiles: HashSet::new(),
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
        if !runtime_mode {
            let _ = std::fs::create_dir_all(&general_path);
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

        // A chat whose harness is disabled can never be listed again: the
        // server that would report it dead never starts, so the prune in
        // `apply_session_list` that drops vanished chats never runs for it and
        // the row survives every restart forever. A workspace that switched
        // from opencode v1 to dsh kept four such ghost chats in its sidebar.
        let disabled: Vec<String> = if runtime_mode {
            // Runtime settings are authoritative and not loaded yet: never
            // prune saved ui.json intentions against AppSettings::default.
            Vec::new()
        } else {
            store
                .ui
                .harness_by_session
                .iter()
                .filter(|(_, harness)| !store.settings.harness_enabled(harness.as_str()))
                .map(|(session, _)| session.clone())
                .collect()
        };
        if !disabled.is_empty() {
            for ws in &mut store.ui.workspaces {
                ws.sessions.retain(|id| !disabled.contains(id));
                ws.open_sessions.retain(|id| !disabled.contains(id));
            }
            store.deleted_sessions.extend(disabled.iter().cloned());
            for id in &disabled {
                store.ui.harness_by_session.remove(id);
                store.title_by_session.remove(id);
                store.workspace_by_session.remove(id);
            }
        }

        // saved open-tile ids of chats that no longer exist could never restore
        for ws in &mut store.ui.workspaces {
            ws.open_sessions.retain(|id| ws.sessions.contains(id));
        }
        let pending_tiles: usize = store
            .ui
            .workspaces
            .iter()
            .map(|w| w.open_sessions.len())
            .sum();
        store.restore_prompt_text = if pending_tiles == 1 {
            "1 chat was open last time".into()
        } else {
            format!("{pending_tiles} chats were open last time")
        };
        store.show_restore_prompt = pending_tiles > 0;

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

        // restore the last workspace selection but never auto-start a server
        let selected = store
            .workspaces
            .iter()
            .find(|w| Some(w.folder_path()) == store.ui.active_workspace.as_deref())
            .map(|w| w.folder_path().to_string())
            .or_else(|| {
                store
                    .workspaces
                    .first()
                    .map(|w| w.folder_path().to_string())
            });
        let entity = cx.new(|_| store);
        if !runtime_mode {
            entity.update(cx, |store, cx| {
                if let Some(path) = selected {
                    store.select_workspace(&path, cx);
                }
                // the sidebar nests worktree chats under their repository: ask
                // for every open workspace's worktree list once, off the UI thread
                let folders: Vec<String> = store
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.folder_path().to_string())
                    .collect();
                for folder in folders {
                    store.probe_repository(&folder);
                }
            });
        } else {
            let _ = selected;
        }
        entity
    }

    /// A store over a dead net channel: headless probes drive the real views
    /// without a backend. The receiver is dropped with this call, so any
    /// network command the probe causes is a no-op.
    #[doc(hidden)]
    pub fn for_probe(cx: &mut App) -> Entity<Self> {
        let (tx, _rx) = async_channel::unbounded();
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        Self::new(
            cx,
            crate::oc::NetSender(tx),
            crate::flow::FlowSender(flow_tx),
        )
    }

    /// The same dead store, with its net channel handed to the test: a probe
    /// that must read the commands a door call puts on the wire.
    #[doc(hidden)]
    pub fn for_probe_with_net(
        cx: &mut App,
    ) -> (Entity<Self>, async_channel::Receiver<crate::oc::NetCommand>) {
        let (tx, rx) = async_channel::unbounded();
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        (
            Self::new(
                cx,
                crate::oc::NetSender(tx),
                crate::flow::FlowSender(flow_tx),
            ),
            rx,
        )
    }

    /// A store whose Flow commands ride a channel the probe owns, so a real
    /// view's click can be driven through the real client against a fake door.
    #[doc(hidden)]
    pub fn for_probe_with_flow(
        cx: &mut App,
    ) -> (
        Entity<Self>,
        async_channel::Receiver<crate::flow::FlowCommand>,
    ) {
        let (tx, _rx) = async_channel::unbounded();
        let (flow_tx, flow_rx) = async_channel::unbounded();
        (
            Self::new(
                cx,
                crate::oc::NetSender(tx),
                crate::flow::FlowSender(flow_tx),
            ),
            flow_rx,
        )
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
        self.ui.deleted_sessions = {
            let mut ids: Vec<String> = self.deleted_sessions.iter().cloned().collect();
            ids.sort();
            ids
        };
        self.persist_tiles();
        self.persist_drafts();
        // persist_tiles (and most mutations) write the runtime WorkspaceItems;
        // ui.workspaces is the mirror that actually gets serialized, so copy
        // the persisted fields back before saving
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
            if !self.runtimes.contains_key(ws.folder_path()) {
                continue;
            }
            let ids: Vec<String> = self
                .open_tiles
                .iter()
                // a background run's chat is never a tile the next launch
                // should restore
                .filter(|t| !t.background)
                .filter_map(|t| t.session_id.clone())
                .filter(|sid| {
                    self.workspace_by_session
                        .get(sid)
                        .map(|p| p == ws.folder_path())
                        .unwrap_or(false)
                })
                .collect();
            ws.state.open_sessions = ids;
        }
        if let Some(focus_key) = self.focused_tile.clone() {
            let focus_session = self
                .tile_by_key(&focus_key)
                .and_then(|t| t.session_id.clone());
            if let Some(sid) = focus_session {
                let owner = self.workspace_by_session.get(&sid).cloned();
                if let Some(ws) = self.selected_workspace_mut()
                    && owner.as_deref() == Some(ws.folder_path())
                {
                    ws.state.active_session = Some(sid);
                }
            }
        }
    }

    pub fn persist_composer(&mut self) {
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
        self.ui.model = model;
        self.ui.variant = variant;
        self.ui.agent = agent;
        self.ui.save();
    }

    // ---- composer suggestions (/commands, @files) ----

    /// Slash commands for the workspace a tile talks to (its own session's
    /// server, else the selected one). Empty when the server has none.
    pub fn tile_commands(&self, tile_key: &str) -> &[CommandInfo] {
        if let Some(tile) = self.tile_by_key(tile_key)
            && crate::harness::attached(&tile.harness)
            && let Some(commands) = self.attached_commands.get(&tile.harness)
        {
            return commands;
        }
        self.tile_net_key_or(tile_key)
            .and_then(|ws| self.commands.get(&ws).map(Vec::as_slice))
            .unwrap_or(&[])
    }

    /// Fire a /command refresh for the tile's workspace (menu open). A dsh
    /// draft has no session yet, so ask for one first: both `commands/list`
    /// and `skills/list` are agent-scoped, and the menu would otherwise stay
    /// empty until the first message creates the session.
    pub fn refresh_commands(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(ws) = self.tile_net_key_or(tile_key) else {
            return;
        };
        self.commands_loading.insert(ws.clone());
        let tile = self.tile_by_key(tile_key);
        let harness = tile.map(|t| t.harness.clone()).unwrap_or_default();
        let session_id = tile.and_then(|t| t.session_id.clone());
        if crate::harness::workspace_scoped(&harness) {
            self.ensure_local_opencode_commands(&ws);
        }
        if crate::harness::shared_server(&harness) && session_id.is_none() {
            if self.pending_command_tiles.contains(tile_key) {
                // a create is already in flight; a second menu open must not
                // mint a second empty session
                self.repaint(cx);
                return;
            }
            self.pending_command_tiles.insert(tile_key.to_string());
            let shared = self.shared_key();
            if self.runtimes.contains_key(&shared) {
                self.create_command_session(tile_key, cx);
            } else {
                self.ensure_shared_server(cx);
            }
            self.repaint(cx);
            return;
        }
        let request = if crate::harness::shared_server(&harness) {
            ApiRequest::ListAgentCommands { session_id }
        } else {
            ApiRequest::ListCommands
        };
        self.net.send(NetCommand::Request {
            ws_key: ws,
            request,
        });
        self.repaint(cx);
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
            });
        }
    }

    /// True while the tile's command list is still on the wire; the menu shows
    /// a loading row instead of claiming the server has none.
    pub fn tile_commands_loading(&self, tile_key: &str) -> bool {
        self.tile_net_key_or(tile_key)
            .is_some_and(|ws| self.commands_loading.contains(&ws))
    }

    /// Opens the shared server's session a draft's slash menu needs. The first
    /// real send finds `session_id` set and reuses it, so it is not wasted.
    fn create_command_session(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        if self.tile_by_key(tile_key).is_none() {
            // the chat closed while waiting for the server
            self.pending_command_tiles.remove(tile_key);
            return;
        }
        let Some(folder) = self.tile_ws_key(tile_key) else {
            return;
        };
        let shared = self.shared_key();
        self.net.send(NetCommand::Request {
            ws_key: shared,
            request: ApiRequest::CreateCommandSession {
                tile_key: tile_key.to_string(),
                folder,
            },
        });
        let _ = cx;
    }

    /// Runs a listed shared-server command instead of sending it as a model
    /// prompt. The result comes back as `UiEvent::CommandExecuted`.
    pub(super) fn execute_harness_command(
        &mut self,
        session_id: &str,
        line: String,
        cx: &mut Context<Self>,
    ) {
        let shared = self.shared_key();
        self.net.send(NetCommand::Request {
            ws_key: shared,
            request: ApiRequest::ExecuteCommand {
                session_id: session_id.to_string(),
                line,
            },
        });
        self.repaint(cx);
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
        let Some(model) = model else {
            self.tile_note(&tile_key, "Pick a model before compacting.", true, cx);
            return;
        };
        let Some(ws) = self.net_key_for_session(session_id) else {
            return;
        };
        self.net.send(NetCommand::Request {
            ws_key: ws,
            request: ApiRequest::CompactSession {
                session_id: session_id.to_string(),
                model,
            },
        });
        self.repaint(cx);
    }

    /// Fire a filename search for the tile's workspace (@ menu keystroke).
    pub fn search_files(&mut self, tile_key: &str, query: &str) {
        if let Some(ws) = self.tile_net_key_or(tile_key) {
            self.net.send(NetCommand::Request {
                ws_key: ws,
                request: ApiRequest::FindFiles {
                    query: query.to_string(),
                },
            });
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
            .or_else(|| self.selected_workspace.clone())
    }

    /// The workspace an unsent draft will create its session on: the
    /// selected one, unless the draft belongs to a background door run —
    /// that run's own workspace, so a hidden send never rides the user's
    /// selection.
    fn draft_workspace(&self, tile_key: &str) -> Option<String> {
        self.tile_by_key(tile_key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .or_else(|| self.draft_parent_workspace(tile_key))
    }

    /// The workspace a draft is filed under, before any worktree exists: the
    /// selected one, unless the draft belongs to a background door run.
    fn draft_parent_workspace(&self, tile_key: &str) -> Option<String> {
        self.ipc_runs
            .values()
            .find(|run| run.tile_key == tile_key)
            .map(|run| run.workspace.clone())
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
        self.net.send(NetCommand::ProbeRepository {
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
        self.net.send(NetCommand::AttachWorktree {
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
        for name in names {
            self.net.send(NetCommand::Request {
                ws_key: ws_key.clone(),
                request: if disabling {
                    ApiRequest::McpDisconnect { name }
                } else {
                    ApiRequest::McpConnect { name }
                },
            });
        }
        if disabling {
            self.mcp_disabled.insert(ws_key.clone());
        } else {
            self.mcp_disabled.remove(&ws_key);
        }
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
        self.net_key_for_session(session_id)
            .map(|p| self.runtimes.contains_key(&p))
            .unwrap_or(false)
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
            .filter(|id| !self.hidden_sessions.contains(*id))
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
                && !self.hidden_sessions.contains(&root)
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
            if !root.is_subagent && self.hidden_sessions.contains(&root.session_id) {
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

    /// The registry's managed app-wide harness key (its id).
    pub fn shared_key(&self) -> String {
        crate::harness::shared_server_key()
    }

    /// Whether a net key names the shared app-wide server.
    pub fn is_shared_key(&self, key: &str) -> bool {
        crate::harness::is_shared_key(key)
    }

    /// Whether a session runs on the shared app-wide server.
    pub fn session_is_shared(&self, session_id: &str) -> bool {
        crate::harness::shared_server(&self.session_harness(session_id))
    }

    /// Whether a session runs on an attached harness (opencode v2).
    pub fn session_is_attached(&self, session_id: &str) -> bool {
        crate::harness::attached(&self.session_harness(session_id))
    }

    /// The net-thread key a session's server lives on: the workspace folder
    /// for a per-workspace harness, the harness id for a shared app-wide one.
    fn net_key_for_session(&self, session_id: &str) -> Option<String> {
        let harness = self.session_harness(session_id);
        if crate::harness::shared_server(&harness) {
            return Some(harness.as_str().to_string());
        }
        self.effective_workspace_path(session_id)
    }

    /// Same for a tile: an existing chat routes by its session; a draft by
    /// the harness pill the composer is showing.
    fn tile_net_key_or(&self, tile_key: &str) -> Option<String> {
        if let Some(tile) = self.tile_by_key(tile_key) {
            if crate::harness::shared_server(&tile.harness) {
                return Some(tile.harness.as_str().to_string());
            }
            if let Some(sid) = &tile.session_id {
                return self.net_key_for_session(sid);
            }
        }
        self.tile_ws_key(tile_key)
    }

    /// Starts the registry's shared app-wide server unless it is already up.
    /// Replies arrive as ServerStarted(its id); parked work drains there.
    pub fn ensure_shared_server(&mut self, cx: &mut Context<Self>) {
        if self.runtime_mode {
            return;
        }
        let Some(shared) = crate::harness::shared_server_id() else {
            return;
        };
        let key = shared.as_str().to_string();
        self.touch_server_activity(&key);
        if self.runtimes.contains_key(&key) {
            return;
        }
        let executable = self.settings.harness_executable(shared.as_str());
        tracing::info!("starting the shared {shared} server");
        self.net.send(NetCommand::StartServer {
            ws_key: key,
            harness: shared,
            executable,
            folder: ".".into(),
        });
        let _ = cx;
    }

    /// The attached harness adapter for an id, once connected.
    pub fn attached(&self, id: &HarnessId) -> Option<&dyn Harness> {
        self.attached.get(id).map(|adapter| adapter.as_ref())
    }

    /// The mutable attached harness adapter for an id, once connected.
    pub fn attached_mut(&mut self, id: &HarnessId) -> Option<&mut Box<dyn Harness>> {
        self.attached.get_mut(id)
    }

    /// The last attach failure for an attached harness.
    pub fn attached_status(&self, id: &HarnessId) -> Option<&String> {
        self.attached_status.get(id)
    }

    /// Whether an attach for this harness is still running on the background
    /// executor. The settings row reads it to say "Connecting…" instead of
    /// offering a Start that would be a no-op.
    ///
    /// This expires: once the deadline passes, the entry no longer counts as
    /// an attach in flight, so the row cannot lie indefinitely even if the
    /// lane's drain task was dropped. [`Self::expire_attaches`] is the writer
    /// that turns the expired entry into a named failure; the two read the
    /// same deadline, so they cannot disagree.
    pub fn is_attaching(&self, id: &HarnessId) -> bool {
        self.attaching
            .get(id)
            .is_some_and(|stamp| stamp.started.elapsed() < self.attach_deadline)
    }

    /// Retires an attach whose boot never answered.
    ///
    /// The 50 ms foreground drain and the 1 Hz tick are both best-effort: this
    /// gpui rev does not service a cross-thread channel wakeup on a foreground
    /// task, so an attach is only *read* when one of those two timers fires.
    /// If both were ever dropped (a detached task the runtime cancels, a
    /// window that stops ticking), the id would stay in `attaching` forever
    /// and the settings row would read "Connecting…" forever.
    ///
    /// The deadline is recorded here, at attach start, and this method is what
    /// closes the loop: past it the id leaves `attaching` with the same named
    /// failure a real `Err` writes, `attached_status` says "the connect did
    /// not answer", and every waiter (the door's `start`, the parked prompts,
    /// the settings spinner) is released rather than stranded. A late answer
    /// is recognised by its serial ([`AttachOutcome`]) and dropped, so it
    /// cannot install an adapter behind this failure.
    pub fn expire_attaches(&mut self, cx: &mut Context<Self>) -> bool {
        let expired: Vec<HarnessId> = self
            .attaching
            .iter()
            .filter(|(_, stamp)| stamp.started.elapsed() >= self.attach_deadline)
            .map(|(id, _)| id.clone())
            .collect();
        if expired.is_empty() {
            return false;
        }
        for harness in expired {
            self.attaching.remove(&harness);
            let detail = format!(
                "the connect did not answer within {} s, so {} is not attached",
                self.attach_deadline.as_secs(),
                crate::harness::label(&harness),
            );
            tracing::warn!("{harness} attach timed out: {detail}");
            self.set_attached_status(&harness, detail.clone());
            if self.models_refreshing.as_ref() == Some(&harness) {
                self.models_refreshing = None;
            }
            self.answer_attached_model_waiters(&harness, Some(detail.clone()));
            let parked: Vec<String> = self
                .pending_attached_sends
                .extract_if(.., |(_, waiting)| waiting == &harness)
                .map(|(tile_key, _)| tile_key)
                .collect();
            for tile_key in parked {
                self.tile_note(
                    &tile_key,
                    &format!(
                        "{} is unavailable: {detail}",
                        crate::harness::label(&harness)
                    ),
                    true,
                    cx,
                );
            }
            self.answer_attached_start(&harness, Some(detail));
        }
        self.repaint(cx);
        true
    }

    fn set_attached_status(&mut self, id: &HarnessId, detail: impl Into<String>) {
        self.attached_status.insert(id.clone(), detail.into());
    }

    /// Connects one attached harness through its registry factory on first
    /// use and pumps its typed event stream into the store. The adapter stays
    /// connected until the harness is disabled; it never stops the shared
    /// service.
    ///
    /// The call is asynchronous by design. `Harness::start` blocks — opencode
    /// v2 shells out to `service status`/`service start` and then polls up to
    /// 12.5 s, and opencode v1 waits on its runtime — and this method is
    /// reached from click handlers (`create_tile`, the settings Start row, the
    /// door's `start`). Running it here froze the window for the whole boot,
    /// so the attach is spawned on the background executor and its result
    /// arrives on [`Self::attach_rx`], drained by [`Self::drain_attaches`].
    /// `attached` therefore never holds an adapter that did not actually
    /// connect: [`Self::on_attach_outcome`]'s success arm is the only writer
    /// of a successful attach.
    ///
    /// A call while a boot is already in flight is a no-op ([`Self::attaching`]),
    /// which is what keeps a double click from starting the service twice.
    pub fn ensure_attached(&mut self, id: &HarnessId, cx: &mut Context<Self>) {
        if self.runtime_mode {
            // The CLI runtime owns every harness process/start; the GUI never
            // starts an adapter or spawns a child in runtime mode.
            return;
        }
        if !self.settings.harness_enabled(id.as_str()) {
            self.set_attached_status(id, format!("{} is disabled", crate::harness::label(id)));
            return;
        }
        if self.attached.contains_key(id) || self.is_attaching(id) {
            return;
        }
        let Some(descriptor) = crate::harness::registry().get(id) else {
            self.set_attached_status(id, format!("unknown harness: {id}"));
            return;
        };
        let Some(factory) = descriptor.factory else {
            self.set_attached_status(id, format!("{id} has no adapter"));
            return;
        };
        let executable = self.settings.harness_executable(id.as_str());
        // the deadline and the serial live beside the id from the start: every
        // reader of `attaching` asks the same clock, so a dropped timer can
        // never leave the row connecting past it, and the serial lets a late
        // answer tell "mine" from "a boot the store already gave up on"
        self.attach_attempt = self.attach_attempt.wrapping_add(1);
        let attempt = self.attach_attempt;
        self.attaching.insert(
            id.clone(),
            AttachStamp {
                started: Instant::now(),
                attempt,
            },
        );
        let started = id.clone();
        // The result comes back through the store's one attach channel, which
        // the store's pump drains like every other background lane: this gpui
        // rev does not service cross-thread channel wakeups on foreground
        // tasks, so the drain is a `select!` against a short timer, the shape
        // `warpui_kit_core::pump` documents for the app's net channel.
        let tx = self.attach_tx.clone();
        cx.background_executor()
            .spawn(async move {
                let mut adapter = factory(HarnessConfig::new(executable));
                let outcome = match adapter.start() {
                    Ok(()) => AttachOutcome::Ready {
                        harness: started,
                        attempt,
                        adapter,
                    },
                    Err(err) => AttachOutcome::Failed {
                        harness: started,
                        attempt,
                        detail: err.to_string(),
                    },
                };
                // bounded by the registry's attached-harness count: the store
                // removes the id from `attaching` as each answer lands
                crate::store::send_attach(&tx, outcome);
            })
            .detach();
        // a foreground drain so the row, the parked prompt and the door reply
        // follow the boot within a tick without any of them waiting on it;
        // the 1 Hz store tick is the backstop if this task is ever dropped
        cx.spawn(async move |store, cx| {
            loop {
                cx.background_executor().timer(ATTACH_POLL).await;
                let done = store
                    .update(cx, |store, cx| {
                        store.drain_attaches(cx);
                        // expires as well as drains: a boot whose answer never
                        // lands retires on its own deadline, and this loop
                        // stops rather than spinning on a stale entry
                        store.expire_attaches(cx);
                        store.attaching.is_empty()
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// Takes whatever one background attach has answered, if anything.
    ///
    /// Called from the store's 1 Hz tick and from the attach's own drain task:
    /// the answer is cheap to check and idempotent, so any number of callers
    /// is fine, and a boot that takes 12 s is not waited on by any of them.
    pub fn drain_attaches(&mut self, cx: &mut Context<Self>) {
        while let Ok(outcome) = self.attach_rx.try_recv() {
            self.on_attach_outcome(outcome, cx);
        }
        // the tick and the attach's drain both land here, so the deadline is
        // checked on every path that could notice a boot that never answered
        self.expire_attaches(cx);
    }

    /// Installs a started adapter, or records why it did not start.
    ///
    /// The success arm is the **only** writer of `self.attached`: an adapter
    /// is in the map because its `start()` returned `Ok`, never because a
    /// click asked for one. The failure arm keeps the last detail where the
    /// settings row and the door's `health` read it.
    ///
    /// An answer is only acted on while its serial is still the one recorded
    /// for that harness: an attach the deadline already retired has had its
    /// failure written and its waiters released, so installing the adapter now
    /// would report a success the row no longer asked for; a newer attempt's
    /// serial means this answer is an older boot the store has moved past. Both
    /// are dropped, and a ready adapter is stopped so a child process cannot
    /// outlive it.
    fn on_attach_outcome(&mut self, outcome: AttachOutcome, cx: &mut Context<Self>) {
        let (harness, attempt) = match &outcome {
            AttachOutcome::Ready {
                harness, attempt, ..
            }
            | AttachOutcome::Failed {
                harness, attempt, ..
            } => (harness.clone(), *attempt),
        };
        let current = self.attaching.get(&harness).map(|stamp| stamp.attempt);
        if current != Some(attempt) {
            tracing::debug!(
                "dropping a stale {harness} attach answer (attempt {attempt}, current {current:?})"
            );
            if let AttachOutcome::Ready { mut adapter, .. } = outcome {
                let _ = adapter.stop();
            }
            return;
        }
        match outcome {
            AttachOutcome::Ready {
                harness, adapter, ..
            } => {
                self.attaching.remove(&harness);
                // a disable that landed while the boot ran wins: the adapter
                // must not install itself behind the switch, and it is a live
                // adapter by now, so it has to be stopped rather than dropped
                if !self.settings.harness_enabled(harness.as_str()) {
                    let mut adapter = adapter;
                    let _ = adapter.stop();
                    self.attached_status.insert(
                        harness.clone(),
                        format!("{} is disabled", crate::harness::label(&harness)),
                    );
                    self.answer_attached_start(
                        &harness,
                        Some(format!(
                            "{} was disabled while connecting",
                            crate::harness::label(&harness)
                        )),
                    );
                    self.repaint(cx);
                    return;
                }
                self.harness_ingest = true;
                let events = adapter.events();
                self.attached.insert(harness.clone(), adapter);
                self.attached_status.remove(&harness);
                self.load_attached_catalog(&harness, cx);
                // the service is up for the first time: seed every section
                // with the chats its own store already holds, because no child
                // process will ever announce them
                self.refresh_attached_session_lists(None, cx);
                let id = harness.clone();
                cx.spawn(async move |store, cx| {
                    while let Ok(event) = events.recv().await {
                        let id = id.clone();
                        let _ = store.update(cx, |store, cx| {
                            store.on_harness_event(&id, None, event, cx);
                        });
                    }
                })
                .detach();
                // a door `harness start` parked on this attach answers now
                self.answer_attached_start(&harness, None);
                // prompts that arrived while the service booted: the tile
                // still holds its text, so the send runs now
                let parked: Vec<String> = self
                    .pending_attached_sends
                    .extract_if(.., |(_, waiting)| waiting == &harness)
                    .map(|(tile_key, _)| tile_key)
                    .collect();
                for tile_key in parked {
                    self.send_from_tile(&tile_key, cx);
                }
                // chats clicked while the service booted: the adapter can read
                // their history now
                let parked_opens: Vec<String> = self
                    .pending_attached_opens
                    .extract_if(.., |(waiting, _)| waiting == &harness)
                    .map(|(_, session_id)| session_id)
                    .collect();
                for session_id in parked_opens {
                    self.open_attached_session(&session_id, cx);
                }
                self.repaint(cx);
            }
            AttachOutcome::Failed {
                harness, detail, ..
            } => {
                self.attaching.remove(&harness);
                tracing::warn!("{harness} attach failed: {detail}");
                self.set_attached_status(&harness, detail.clone());
                // the settings refresh spinner is parked on this attach
                if self.models_refreshing.as_ref() == Some(&harness) {
                    self.models_refreshing = None;
                }
                // and so is any door `models` call: it parked because the
                // catalog could not be read without an adapter, and there is
                // no `ModelsLoaded` coming to answer it
                self.answer_attached_model_waiters(&harness, Some(detail.clone()));
                // the boot failed: the parked prompts are not sent, and each
                // tile says why instead of waiting for a service that is not
                // coming
                let parked: Vec<String> = self
                    .pending_attached_sends
                    .extract_if(.., |(_, waiting)| waiting == &harness)
                    .map(|(tile_key, _)| tile_key)
                    .collect();
                for tile_key in parked {
                    self.tile_note(
                        &tile_key,
                        &format!(
                            "{} is unavailable: {detail}",
                            crate::harness::label(&harness)
                        ),
                        true,
                        cx,
                    );
                }
                // no adapter will read these chats, so drop the parked clicks
                // rather than letting them wait on a service that is not coming
                self.pending_attached_opens
                    .retain(|(waiting, _)| waiting != &harness);
                if let Some(tile) = self.focused_tile.clone() {
                    self.tile_note(
                        &tile,
                        &format!(
                            "{} is unavailable: {detail}",
                            crate::harness::label(&harness)
                        ),
                        true,
                        cx,
                    );
                }
                self.answer_attached_start(&harness, Some(detail));
                self.repaint(cx);
            }
        }
    }

    pub(super) fn on_harness_event(
        &mut self,
        harness: &HarnessId,
        directory: Option<&str>,
        event: crate::harness::HarnessEvent,
        cx: &mut Context<Self>,
    ) {
        let directory = directory.map(std::path::Path::new);
        if let Err(err) = self.ingest_harness_event_from(harness, event, directory, cx) {
            tracing::warn!("harness event ingest failed: {err}");
        }
    }

    fn load_attached_catalog(&mut self, id: &HarnessId, cx: &mut Context<Self>) {
        let Some(adapter) = self.attached.get_mut(id) else {
            return;
        };
        match adapter.models() {
            Ok(models) => {
                self.model_infos.retain(|model| &model.harness != id);
                for model in models {
                    if !self.models.iter().any(|key| key == &model.key) {
                        self.models.push(model.key.clone());
                    }
                    if !model.variants.is_empty() {
                        self.variants_by_model
                            .insert(model.key.clone(), model.variants.clone());
                    }
                    self.context_limit_by_model
                        .insert(model.key.clone(), model.context_limit);
                    self.model_infos.push(ModelInfo {
                        key: model.key,
                        harness: id.clone(),
                        variants: model.variants,
                        context_limit: model.context_limit,
                    });
                }
                self.models_live.insert(id.clone());
                self.models_refreshing = None;
                self.attached_status.remove(id);
                self.load_attached_commands(id, cx);
                self.load_attached_agents(id, cx);
                // An attached catalog loads here, synchronously: no
                // `ModelsLoaded` event follows, so the door `models` replies
                // parked on this harness would otherwise time out even though
                // their answer is in hand.
                self.answer_attached_model_waiters(id, None);
                self.repaint(cx);
            }
            Err(err) => {
                let detail = err.to_string();
                self.set_attached_status(id, detail.clone());
                self.models_refreshing = None;
                self.answer_attached_model_waiters(id, Some(detail));
                self.repaint(cx);
            }
        }
    }

    /// Reads an attached adapter's agent presets and hands them to the same
    /// `AgentsLoaded` path a managed server uses. Called with the catalog so a
    /// settings refresh re-reads the Agent picker too, not only models.
    fn load_attached_agents(&mut self, id: &HarnessId, cx: &mut Context<Self>) {
        let Some(agents) = self
            .attached
            .get_mut(id)
            .and_then(|adapter| adapter.agents().ok())
        else {
            return;
        };
        let agents = agents
            .into_iter()
            .map(|agent| crate::oc::AgentInfo {
                name: agent.name,
                mode: agent.mode,
                hidden: agent.hidden,
            })
            .collect();
        self.on_net_event(UiEvent::AgentsLoaded { result: Ok(agents) }, cx);
    }

    /// Loads the attached harness's commands and skills once its catalog is
    /// warm. The trait takes an optional session; the attached adapter's
    /// catalog is location-scoped by the service and works without one.
    fn load_attached_commands(&mut self, id: &HarnessId, cx: &mut Context<Self>) {
        let Some(adapter) = self.attached.get_mut(id) else {
            return;
        };
        let mut commands = Vec::new();
        match adapter.commands(None) {
            Ok(items) => {
                for command in items {
                    commands.push(CommandInfo {
                        name: command.name.clone(),
                        name_lower: command.name.to_lowercase(),
                        description: command.description,
                        source: "command".into(),
                    });
                }
            }
            Err(err) => tracing::debug!("{} commands unavailable: {err}", id.as_str()),
        }
        match adapter.skills(None) {
            Ok(items) => {
                for skill in items {
                    commands.push(CommandInfo {
                        name: skill.name.clone(),
                        name_lower: skill.name.to_lowercase(),
                        description: skill.description,
                        source: "skill".into(),
                    });
                }
            }
            Err(err) => tracing::debug!("{} skills unavailable: {err}", id.as_str()),
        }
        if !commands.is_empty() {
            self.attached_commands.insert(id.clone(), commands);
        }
        let _ = cx;
    }

    pub fn harness_enabled(&self, harness: &HarnessId) -> bool {
        self.settings.harness_enabled(harness.as_str())
    }

    pub fn harness_id_enabled(&self, id: &str) -> bool {
        self.settings.harness_enabled(id)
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
            if crate::harness::attached(&harness) {
                // a boot still on the background executor is not cancelled
                // here: `attaching` stays until its answer lands, so a
                // re-enable cannot start a second attach behind it. The
                // outcome sees the switch is off and drops (stops) the
                // adapter it built instead of installing it.
                if let Some(mut adapter) = self.attached.remove(&harness) {
                    let _ = adapter.stop();
                }
                self.set_attached_status(&harness, "disconnected");
            } else if crate::harness::shared_server(&harness) {
                let key = self.shared_key();
                if self.runtimes.contains_key(&key) {
                    self.net.send(NetCommand::StopServer {
                        ws_key: key.clone(),
                    });
                    self.teardown_runtime(&key);
                }
            } else {
                let keys: Vec<String> = self
                    .runtimes
                    .keys()
                    .filter(|key| !self.is_shared_key(key))
                    .cloned()
                    .collect();
                for key in keys {
                    self.net.send(NetCommand::StopServer {
                        ws_key: key.clone(),
                    });
                    self.teardown_runtime(&key);
                }
            }
            if self.settings.default_harness.as_str() == id {
                self.settings.default_harness = self.settings.default_harness_id();
            }
        }
        self.save_settings(cx);
        self.save_state();
        self.ipc_push_status();
        if enabled && let Some(harness) = HarnessId::from_wire(id) {
            self.refresh_catalog(harness, cx);
        }
        self.repaint(cx);
        Ok(())
    }

    /// Re-reads one harness's settings catalogs: models (and their variants)
    /// and the agent presets. Starts the backend when it is not up; a managed
    /// server answers with `ModelsLoaded`/`AgentsLoaded`, while an attached
    /// adapter (opencode v2) loads both synchronously once it is in. The dsh
    /// path shares the one `dsh web` server; opencode uses the built-in General
    /// workspace, the same place the door's first models request goes.
    pub fn refresh_catalog(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        if self.runtime_mode {
            // Runtime owns models/harness startup; a refresh is a protocol-4
            // models request, never a legacy ensure_attached/start path.
            self.models_refreshing = Some(harness.clone());
            self.runtime_refresh_models(harness);
            return;
        }
        // the Chat defaults refresh control spins until the catalog lands
        self.models_refreshing = Some(harness.clone());
        if crate::harness::attached(&harness) {
            // an adapter that is already in makes `ensure_attached` a no-op,
            // and an attached catalog read emits no `ModelsLoaded` — without
            // the synchronous re-read here the button spins forever and the
            // rows keep the catalog they had. The door's `refresh` path
            // (`Store::ipc_models`) answers the same way.
            let attached = self.attached.contains_key(&harness);
            self.ensure_attached(&harness, cx);
            if attached {
                self.load_attached_catalog(&harness, cx);
            } else if !self.is_attaching(&harness) {
                // the attach never started (a disabled harness, an unknown id,
                // no factory): no answer is coming to clear the spinner
                self.models_refreshing = None;
            }
        } else if crate::harness::shared_server(&harness) {
            let shared = self.shared_key();
            let running = self.runtimes.contains_key(&shared);
            self.ensure_shared_server(cx);
            if running {
                self.net.send(NetCommand::Request {
                    ws_key: shared.clone(),
                    request: ApiRequest::ListModels,
                });
                self.net.send(NetCommand::Request {
                    ws_key: shared,
                    request: ApiRequest::ListAgents,
                });
            }
            // otherwise ServerStarted asks for the list on its own
        } else {
            let general = crate::paths::AppPaths::general_workspace_path()
                .to_string_lossy()
                .to_string();
            if !self.workspaces.iter().any(|ws| ws.folder_path() == general) {
                self.install_workspace(&general, cx);
            }
            if !self.workspaces.iter().any(|ws| ws.folder_path() == general) {
                // no workspace to host the server: fail the spinner
                // instead of parking until the next unrelated event
                self.models_refreshing = None;
                self.repaint(cx);
                return;
            }
            if self.runtimes.contains_key(&general) {
                self.net.send(NetCommand::Request {
                    ws_key: general.clone(),
                    request: ApiRequest::ListModels,
                });
                self.net.send(NetCommand::Request {
                    ws_key: general,
                    request: ApiRequest::ListAgents,
                });
            } else {
                self.start_workspace(&general, cx);
            }
        }
        self.repaint(cx);
    }

    /// Refreshes every workspace's shared-server chat list. Each request
    /// filters by the workspace folder server-side (the shared harness's
    /// sessions carry their own cwd).
    fn refresh_shared_lists(&mut self) {
        if self.runtime_mode {
            return;
        }
        let shared = self.shared_key();
        if !self.runtimes.contains_key(&shared) {
            return;
        }
        let folders: Vec<String> = self
            .workspaces
            .iter()
            .filter(|ws| {
                ws.state
                    .sessions
                    .iter()
                    .any(|sid| self.session_is_shared(sid))
            })
            .map(|ws| ws.folder_path().to_string())
            .collect();
        for folder in folders {
            self.net.send(NetCommand::Request {
                ws_key: shared.clone(),
                request: ApiRequest::ListSessionsIn { folder },
            });
        }
    }

    /// Restarts whichever server a net key names — a workspace's managed
    /// process or the shared app-wide singleton.
    fn start_server_for_key(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.runtime_mode {
            return;
        }
        if self.is_shared_key(key) {
            self.ensure_shared_server(cx);
        } else {
            self.start_workspace(key, cx);
        }
    }

    fn touch_server_activity(&mut self, key: &str) {
        self.server_activity.insert(key.to_string(), Instant::now());
    }

    /// Stops opencode workspace servers whose last chat activity is older
    /// than the configured idle minutes — each serve owns a port, and an
    /// expanded workspace used to leave it running forever. The shared dsh
    /// process is exempt (one singleton, started on demand).
    fn sweep_idle_servers(&mut self, cx: &mut Context<Self>) {
        let idle_min = self.settings.server_idle_stop_minutes;
        if idle_min <= 0 {
            return;
        }
        // in-flight creates park work outside the runtimes; wait for them
        if !self.pending_sends.is_empty()
            || !self.pending_create_harness.is_empty()
            || !self.pending_shared_drafts.is_empty()
        {
            return;
        }
        let now = Instant::now();
        let keys: Vec<String> = self
            .runtimes
            .keys()
            .filter(|key| !self.is_shared_key(key))
            .cloned()
            .collect();
        for key in keys {
            let busy = self
                .workspaces
                .iter()
                .find(|ws| ws.folder_path() == key)
                .map(|ws| {
                    ws.state
                        .sessions
                        .iter()
                        .any(|sid| self.running_by_session.contains(sid))
                })
                .unwrap_or(false)
                // a subagent's own workspace entry may be gone (or never exist):
                // its run still holds the server up through the chat that
                // spawned it, and stopping the server would abort it
                || self.running_by_session.iter().any(|sid| {
                    self.effective_workspace_path(sid).as_deref() == Some(key.as_str())
                })
                || self
                    .pending_opens
                    .iter()
                    .any(|(open_key, _)| open_key == &key)
                || self
                    .pending_restores
                    .iter()
                    .any(|(open_key, _)| open_key == &key);
            if busy {
                self.touch_server_activity(&key);
                continue;
            }
            let Some(last) = self.server_activity.get(&key) else {
                continue; // never touched: not eligible this sweep
            };
            if now.duration_since(*last).as_secs() >= idle_min as u64 * 60 {
                self.idle_stop_workspace(&key, cx);
            }
        }
    }

    /// The idle counterpart of a manual stop: the runtime and its port go
    /// away, but the sidebar chat list stays for the next expansion (nothing
    /// is running, so no queue/pending teardown is needed).
    fn idle_stop_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        let name = self
            .workspaces
            .iter()
            .find(|ws| ws.folder_path() == path)
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| path.to_string());
        tracing::info!(
            "stopping the {name} server ({} min idle)",
            self.settings.server_idle_stop_minutes
        );
        self.net.send(NetCommand::StopServer {
            ws_key: path.into(),
        });
        self.runtimes.remove(path);
        self.crash_restarts.remove(path);
        self.reconnect_notes.remove(path);
        self.server_activity.remove(path);
        if let Some(ws) = self.workspace_by_path_mut(path) {
            ws.is_running = false;
        }
        if self.selected_workspace.as_deref() == Some(path) {
            self.is_server_running = false;
        }
        self.ipc_push_status();
        self.repaint(cx);
    }

    /// Flows the sends parked while a chat's server was restarting.
    fn drain_pending_session_sends(&mut self, key: &str, cx: &mut Context<Self>) {
        let due: Vec<(String, String, String, Vec<AttachmentItem>)> = self
            .pending_session_sends
            .extract_if(.., |(net_key, ..)| net_key == key)
            .collect();
        for (_, session_id, text, attachments) in due {
            self.send_core(&session_id, text, attachments, cx);
        }
    }

    /// ServerStarted for the shared app-wide server: pickers fill from it,
    /// parked work starts flowing, every workspace's chat list refreshes.
    fn on_shared_server_started(&mut self, cx: &mut Context<Self>) {
        let shared = self.shared_key();
        self.touch_server_activity(&shared);
        self.runtimes.insert(
            shared.clone(),
            WorkspaceRuntime {
                stream_status: oc::StreamStatus::Connected,
                healthy: None,
            },
        );
        self.net.send(NetCommand::Request {
            ws_key: shared.clone(),
            request: ApiRequest::ListModels,
        });
        self.net.send(NetCommand::Request {
            ws_key: shared.clone(),
            request: ApiRequest::ListAgents,
        });
        // a draft opened its slash menu before the shared server existed:
        // open the session its catalog needs now
        let pending_commands: Vec<String> = self.pending_command_tiles.iter().cloned().collect();
        for tile_key in pending_commands {
            self.create_command_session(&tile_key, cx);
        }
        self.refresh_shared_lists();
        // a restart must refill the menu of chats that already had a session
        self.net.send(NetCommand::Request {
            ws_key: shared.clone(),
            request: ApiRequest::ListAgentCommands { session_id: None },
        });
        // drafts parked while the server spun up become real creates now
        let parked: Vec<(String, String, Vec<AttachmentItem>, String)> =
            std::mem::take(&mut self.pending_shared_drafts);
        for (tile_key, text, attachments, folder) in parked {
            self.pending_sends.push((tile_key, text, attachments));
            self.pending_create_harness.push_back((
                folder.clone(),
                crate::harness::shared_server_id().unwrap_or_default(),
            ));
            self.net.send(NetCommand::Request {
                ws_key: shared.clone(),
                request: ApiRequest::CreateSessionIn {
                    folder,
                    title: DRAFT_TITLE.into(),
                },
            });
        }
        // sends parked while the shared server's port was closed
        self.drain_pending_session_sends(&shared, cx);
        let pending_restores: Vec<(String, Vec<String>)> = self
            .pending_restores
            .extract_if(.., |(path, _)| path == &shared)
            .collect();
        for (_, wanted) in pending_restores {
            self.restore_open_tiles(&shared, wanted, cx);
        }
        let pending_opens: Vec<(String, String)> = self
            .pending_opens
            .extract_if(.., |(path, _)| path == &shared)
            .collect();
        for (_, session_id) in pending_opens {
            self.net.send(NetCommand::Request {
                ws_key: shared.clone(),
                request: ApiRequest::GetMessages { session_id },
            });
        }
        self.ipc_push_status();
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
                    self.selected_workspace
                        .as_deref()
                        .and_then(|folder| self.workspace_name_of_folder(folder))
                })
                .unwrap_or_default(),
        }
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
        self.ipc_push_status();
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
        self.ui.workspaces.push(state.clone());
        let item = WorkspaceItem::new(state, &self.ui.favorites);
        self.workspaces.push(item);
        sort_workspaces(&mut self.ui.workspaces, &self.ui.favorites);
        self.workspaces
            .sort_by_key(|w| workspace_order_key(w.folder_path(), &self.ui.favorites));
        self.save_state();
        self.ipc_push_status();
        true
    }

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
        let was_selected = self.selected_workspace.as_deref() == Some(path);
        if let Some(runtime) = self.runtimes.remove(path) {
            let _ = runtime;
            self.net.send(NetCommand::StopServer {
                ws_key: path.into(),
            });
        }
        self.drop_subagent_rows(path);
        let session_ids: Vec<String> = self.workspaces[index].state.sessions.clone();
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
        }
        // only this workspace's tiles leave the grid; other workspaces' stay
        let tiles_to_remove: Vec<String> = self
            .open_tiles
            .iter()
            .filter(|t| {
                t.session_id
                    .as_ref()
                    .map(|sid| session_ids.contains(sid))
                    .unwrap_or(false)
            })
            .map(|t| t.key.clone())
            .collect();
        for key in tiles_to_remove {
            self.detach_tile(&key, cx);
        }
        self.ui.workspaces.retain(|w| w.path != path);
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
        self.save_state();
        self.ipc_push_status();
    }

    pub fn start_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.runtime_mode {
            return;
        }
        self.touch_server_activity(path);
        if self.runtimes.contains_key(path) {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.folder_path() == path) else {
            return;
        };
        let folder = ws.folder_path().to_string();
        let Some(harness) = crate::harness::workspace_harness() else {
            return;
        };
        // a disabled harness must not be started behind the user's back:
        // opening a workspace used to spawn the managed v1 server even after
        // its toggle was off, which then crash-restarted forever
        if !self.harness_enabled(&harness) {
            tracing::info!(
                "not starting the {} server for {}: the harness is disabled",
                harness.as_str(),
                ws.name
            );
            return;
        }
        let executable = self.settings.harness_executable(harness.as_str());
        tracing::info!("starting server for {}", ws.name);
        self.net.send(NetCommand::StartServer {
            ws_key: folder,
            harness,
            executable,
            folder: path.into(),
        });
        let _ = cx;
    }

    /// Drops the store-side state of a workspace's runtime; the net-side
    /// entry (process, pump, poll) dies via the StopServer command.
    fn teardown_runtime(&mut self, path: &str) {
        if self.runtime_mode {
            return;
        }
        self.runtimes.remove(path);
        self.crash_restarts.remove(path);
        self.reconnect_notes.remove(path);
        self.drop_subagent_rows(path);
        if let Some(ws) = self.workspace_by_path_mut(path) {
            ws.is_running = false;
            ws.chats.clear();
        }
        let session_ids: Vec<String> = self
            .workspaces
            .iter()
            .find(|w| w.folder_path() == path)
            .map(|w| w.state.sessions.clone())
            .unwrap_or_default();
        for sid in &session_ids {
            self.set_running(Some(sid), false);
        }
        self.drop_queue(&session_ids);
        self.drop_pending(&session_ids);
        self.drop_retries(&session_ids);
        if self.selected_workspace.as_deref() == Some(path) {
            self.is_server_running = false;
            self.sessions.clear();
        }
        self.save_state();
        self.ipc_push_status();
    }

    pub fn shutdown(&mut self) {
        // The Flow client runs on the GUI's own background thread; stop it
        // with the rest of the app's workers (Drop is the same backstop).
        if let Some(mut runtime) = self.flow_runtime.take() {
            runtime.stop();
        }
        if self.runtime_mode {
            // Closing the GUI detaches only: stop our local client (which
            // closes its socket and never sends host shutdown) and keep the
            // runtime/CLI and its work alive. Only presentation state is saved.
            if let Some(mut runtime) = self.client_runtime.take() {
                runtime.stop();
            }
            self.runtimes.clear();
            self.save_state();
            return;
        }
        for path in self.runtimes.keys().cloned().collect::<Vec<_>>() {
            self.net.send(NetCommand::StopServer { ws_key: path });
        }
        self.runtimes.clear();
        // full save_state (not ui.save) so open tiles mirror into ui.workspaces
        self.save_state();
        self.settings.save();
    }

    /// Marks one workspace's server as up, for the door probe: a real store
    /// over a dead net lane needs the runtime fact a backend would have sent,
    /// without a process behind it.
    #[doc(hidden)]
    pub fn probe_mark_server_running(&mut self, path: &str) {
        self.runtimes.insert(
            path.to_string(),
            WorkspaceRuntime {
                stream_status: oc::StreamStatus::Connected,
                healthy: Some(true),
            },
        );
    }

    /// Sets one workspace's stream status, for probes that must see the
    /// "stream down" state a pump reports without running a pump.
    #[doc(hidden)]
    pub fn probe_set_stream_status(&mut self, path: &str, status: oc::StreamStatus) {
        self.runtimes.insert(
            path.to_string(),
            WorkspaceRuntime {
                stream_status: status,
                healthy: Some(true),
            },
        );
    }

    /// The workspace folder a session belongs to, for the door probe: a fake
    /// backend has to address the same workspace key the store does.
    #[doc(hidden)]
    pub fn probe_workspace_for_session(&self, session_id: &str) -> Option<String> {
        self.workspace_by_session.get(session_id).cloned()
    }

    /// The run ids the door has live, for the door probe: a test that mints
    /// through two connections must see two runs, not one collision.
    #[doc(hidden)]
    pub fn probe_ipc_runs(&self) -> Vec<u64> {
        self.ipc_runs.keys().copied().collect()
    }

    /// The session a live door run is driving, if it has one yet.
    ///
    /// Two prompts started side by side reach the backend in whatever order
    /// the net thread schedules them, so a probe cannot pick "the second
    /// session" and expect it to belong to the second client. It has to ask
    /// which session a given run owns.
    #[doc(hidden)]
    pub fn probe_session_for_run(&self, run: u64) -> Option<String> {
        self.ipc_runs.get(&run).and_then(|r| r.session_id.clone())
    }

    /// Stops every managed child and returns the ack the quit path can wait
    /// on: the net thread answers only once its adapters (and the `opencode
    /// serve` / `dsh web` children they own) are stopped. A caller that times
    /// out still exits — a wedged net thread must not hang the window — but
    /// the ordinary quit is now a wait instead of a hope.
    pub fn shutdown_and_wait(&mut self) -> std::sync::mpsc::Receiver<()> {
        self.shutdown();
        let (ack, waited) = std::sync::mpsc::sync_channel(1);
        if !self.runtime_mode {
            self.net.send(NetCommand::Shutdown { ack });
        } else {
            let _ = ack.send(());
        }
        waited
    }

    pub fn select_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.selected_workspace.as_deref() == Some(path) {
            return;
        }
        self.selected_workspace = Some(path.to_string());
        self.probe_selected_repository();
        self.sessions.clear();
        self.update_sidebar_selection();
        let running = self
            .selected_workspace()
            .map(|w| self.runtimes.contains_key(w.folder_path()))
            .unwrap_or(false);
        self.is_server_running = running;
        // the shared dsh server lists per folder independent of the
        // workspace's opencode server; refresh this folder's dsh chats
        // whenever it is up
        let shared = self.shared_key();
        if self.runtimes.contains_key(&shared) {
            self.net.send(NetCommand::Request {
                ws_key: shared,
                request: ApiRequest::ListSessionsIn {
                    folder: path.to_string(),
                },
            });
        }
        // an attached adapter has no child of its own to announce itself, so
        // its service is booted and the folder's chats are read directly
        self.warm_attached_harnesses(cx);
        self.refresh_attached_session_lists(Some(path), cx);
        if !running {
            return;
        }
        self.workspace_generation += 1;
        if let Some(ws) = self.selected_workspace() {
            let path = ws.folder_path().to_string();
            self.net.send(NetCommand::Request {
                ws_key: path.clone(),
                request: ApiRequest::ListSessions,
            });
            self.net.send(NetCommand::Request {
                ws_key: path.clone(),
                request: ApiRequest::ListModels,
            });
            self.net.send(NetCommand::Request {
                ws_key: path,
                request: ApiRequest::ListAgents,
            });
        }
        let _ = cx;
    }

    /// Expanding a workspace's chat list shows intent to work in it: connect its
    /// server so the chat list fills; an already-running workspace is left alone.
    /// dsh is one shared server: warm it when the workspace already holds dsh
    /// chats, refresh the folder's dsh list whenever it is up.
    pub fn connect_expanded_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.runtime_mode {
            // Runtime sessions come from the protocol-4 snapshots; expanding a
            // workspace re-reads them instead of starting an embedded server.
            self.touch_server_activity(path);
            self.request_runtime_snapshots(cx);
            return;
        }
        self.touch_server_activity(path);
        let running = self
            .workspaces
            .iter()
            .find(|w| w.folder_path() == path)
            .map(|w| self.runtimes.contains_key(w.folder_path()))
            .unwrap_or(false);
        if !running {
            self.start_workspace(path, cx);
        }
        let shared = self.shared_key();
        if self.runtimes.contains_key(&shared) {
            self.net.send(NetCommand::Request {
                ws_key: shared,
                request: ApiRequest::ListSessionsIn {
                    folder: path.to_string(),
                },
            });
        } else if self
            .workspaces
            .iter()
            .find(|w| w.folder_path() == path)
            .is_some_and(|w| {
                w.state
                    .sessions
                    .iter()
                    .any(|sid| self.session_is_shared(sid))
            })
        {
            // the list (and every pending open) flows once ServerStarted lands
            self.ensure_shared_server(cx);
        }
        // the same for an attached adapter: its service is app-wide, so the
        // expanded section is the one thing that reads this folder's chats
        self.warm_attached_harnesses(cx);
        self.refresh_attached_session_lists(Some(path), cx);
    }
    // ---- attachments ----

    pub fn attach_image(&mut self, tile_key: &str, png: Vec<u8>) {
        let akey = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            let count = tile.attachments.len() + 1;
            tile.attachments.push(AttachmentItem {
                file_name: format!("paste-{count}.png"),
                mime: "image/png".into(),
                data: Arc::new(png),
                key: akey,
            });
        }
    }

    pub fn attach_file(&mut self, tile_key: &str, file_name: String, mime: String, data: Vec<u8>) {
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
            self.attach_file(tile_key, name, mime.into(), data);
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
        self.persist_composer();
    }

    pub fn set_tile_variant(&mut self, tile_key: &str, variant: Option<String>) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_variant = variant;
        }
        self.persist_composer();
    }

    pub fn set_tile_agent(&mut self, tile_key: &str, agent: Option<String>) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.selected_agent = agent;
        }
        self.persist_composer();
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
        // push the MCP master switch into running servers right away: disable
        // severs every configured server, re-enabling reconnects all but the
        // ones the user individually toggled off (best-effort, ignores 404)
        for (ws_key, names) in &self.mcp_names {
            if !self.runtimes.contains_key(ws_key) {
                continue;
            }
            let disabled = self.settings.mcp_disabled || self.mcp_disabled.contains(ws_key);
            for name in names.clone() {
                self.net.send(NetCommand::Request {
                    ws_key: ws_key.clone(),
                    request: if disabled {
                        ApiRequest::McpDisconnect { name }
                    } else {
                        ApiRequest::McpConnect { name }
                    },
                });
            }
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
    let full = full.trim_end_matches(|c| c == '/' || c == '\\').to_string();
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

/// Cheap pseudo-random in [0, n) for the auto-allow wait.
fn rand_0_to(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as i64 ^ (d.as_secs() as i64))
        .unwrap_or(0);
    nanos.rem_euclid(n + 1)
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
            info("zai/glm", HarnessId::from("dsh"), &["max"]),
            info("no/tiers", HarnessId::from("opencode"), &[]),
        ];
        assert_eq!(
            variants_for_entry(&infos, &HarnessId::from("opencode"), "zai/glm"),
            ["low", "max"]
        );
        assert_eq!(
            variants_for_entry(&infos, &HarnessId::from("dsh"), "zai/glm"),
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
    use crate::oc::{ApiRequest, NetCommand, UiEvent};
    use serde_json::json;

    /// A dsh `session/title` arrives as `session.updated`; the tile header and
    /// the sidebar row must both take the server's title, without waiting for
    /// a list refresh.
    #[gpui_kit::gpui::test]
    fn a_streamed_session_title_reaches_the_tile_and_the_sidebar(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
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

        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::Event {
                    ws_key: crate::harness::shared_server_key(),
                    event: json!({
                        "type": "session.updated",
                        "properties": { "info": {
                            "id": "probe-session",
                            "title": "Chat bubble polish",
                        } },
                    }),
                },
                cx,
            );
        });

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

    /// A listed subagent chat is not a top-level chat: the sidebar drops it and
    /// the parent's Agents section is what keeps it reachable, live or done.
    #[gpui_kit::gpui::test]
    fn a_subagent_chat_leaves_the_sidebar_but_stays_in_the_parent_agents(
        cx: &mut gpui::TestAppContext,
    ) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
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

        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::SessionsLoaded {
                    ws_key: folder.clone(),
                    harness: crate::harness::shared_server_id().unwrap_or_default(),
                    result: Ok(vec![
                        SessionInfo {
                            id: "session-root".into(),
                            title: "Root chat".into(),
                            updated_ms: 2,
                            created_ms: 1,
                            parent_id: None,
                            running: false,
                            origin: None,
                        },
                        SessionInfo {
                            id: "session-child".into(),
                            title: "Child chat".into(),
                            updated_ms: 3,
                            created_ms: 1,
                            parent_id: Some("session-root".into()),
                            running: false,
                            origin: Some(crate::oc::SessionOrigin::Subagent),
                        },
                    ]),
                },
                cx,
            );
        });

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
                "the persisted list drops the child"
            );
            let tile = store.tile_by_key(&key).expect("parent tile");
            assert_eq!(tile.tile_agents.len(), 1, "the parent lists its child");
            assert_eq!(tile.tile_agents[0].session_id, "session-child");
            assert!(!tile.tile_agents[0].is_running);
            assert_eq!(tile.tile_agents_summary(), "1 done");
        });

        // the child's own status event turns its Agents row live
        store.update(cx, |store, cx| {
            store.set_subagent_running("session-child", true);
            store.repaint(cx);
        });
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("parent tile");
            assert!(tile.tile_agents.iter().all(|agent| agent.is_running));
            assert_eq!(tile.tile_agents_summary(), "1 running");
        });
    }

    /// The dsh draft's first `/` must open the agent-scoped catalog: start the
    /// shared server, create the session, list commands, and route `/compact`
    /// through `commands/execute` instead of sending it as a model prompt.
    #[gpui_kit::gpui::test]
    fn a_dsh_draft_opens_its_catalog_and_runs_compact(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let (tx, rx) = async_channel::unbounded();
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        let store = cx.update(|cx| {
            Store::new(
                cx,
                crate::oc::NetSender(tx),
                crate::flow::FlowSender(flow_tx),
            )
        });
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();

        let key = store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            let key = store.create_tile(cx).key.clone();
            store.focused_tile = Some(key.clone());
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.harness = HarnessId::from("dsh");
            }
            store.refresh_commands(&key, cx);
            assert!(store.tile_commands_loading(&key));
            key
        });

        // no session yet: the menu starts the shared dsh server
        let mut started = false;
        while let Ok(command) = rx.try_recv() {
            if let NetCommand::StartServer {
                ws_key, harness, ..
            } = command
            {
                assert_eq!(ws_key, crate::harness::shared_server_key());
                assert_eq!(harness, HarnessId::from("dsh"));
                started = true;
                break;
            }
        }
        assert!(started, "the draft's first slash starts the dsh server");

        // the server is up now: its start drains the pending menu request
        store.update(cx, |store, cx| store.on_shared_server_started(cx));

        let mut created = false;
        while let Ok(command) = rx.try_recv() {
            if let NetCommand::Request {
                request:
                    ApiRequest::CreateCommandSession {
                        tile_key,
                        folder: requested,
                    },
                ..
            } = command
            {
                assert_eq!(tile_key, key);
                assert_eq!(requested, folder);
                created = true;
                break;
            }
        }
        assert!(created, "the menu asks for the session it needs");

        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::CommandSessionCreated {
                    tile_key: key.clone(),
                    ws_key: folder.clone(),
                    result: Ok(SessionInfo {
                        id: "ses_probe".into(),
                        title: "New chat".into(),
                        updated_ms: 1,
                        created_ms: 1,
                        parent_id: None,
                        running: false,
                        origin: None,
                    }),
                },
                cx,
            );
        });

        let mut listed = false;
        while let Ok(command) = rx.try_recv() {
            if let NetCommand::Request {
                request: ApiRequest::ListAgentCommands { session_id },
                ..
            } = command
                && session_id.as_deref() == Some("ses_probe")
            {
                listed = true;
                break;
            }
        }
        assert!(listed, "the new session's catalog is requested");

        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::CommandsLoaded {
                    ws_key: crate::harness::shared_server_key(),
                    result: Ok(vec![CommandInfo {
                        name: "compact".into(),
                        name_lower: "compact".into(),
                        description: "Compact older conversation history".into(),
                        source: "command".into(),
                    }]),
                },
                cx,
            );
            assert!(!store.tile_commands_loading(&key));
            assert_eq!(
                store
                    .tile_commands(&key)
                    .iter()
                    .map(|command| command.name.as_str())
                    .collect::<Vec<_>>(),
                ["compact"]
            );
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.input = "/compact".into();
            }
            store.send_from_tile(&key, cx);
        });

        let mut executed = false;
        while let Ok(command) = rx.try_recv() {
            if let NetCommand::Request {
                request: ApiRequest::ExecuteCommand { session_id, line },
                ..
            } = command
            {
                assert_eq!(session_id, "ses_probe");
                assert_eq!(line, "/compact");
                executed = true;
                break;
            }
        }
        assert!(executed, "/compact runs through commands/execute");
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("tile");
            assert!(
                !tile
                    .items
                    .iter()
                    .any(|item| matches!(item.as_ref(), ChatItem::UserMessage { text, .. } if text == "/compact")),
                "a dsh command must not appear as a model message"
            );
        });
    }

    /// opencode's `/compact` is app-owned: it shows up before the server
    /// answers and goes to `/session/{id}/summarize`, not to the model or the
    /// `/command` route. An untouched draft must not create a session for it.
    #[gpui_kit::gpui::test]
    fn an_opencode_chat_offers_compact_and_runs_it(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let (tx, rx) = async_channel::unbounded();
        let (flow_tx, _flow_rx) = async_channel::unbounded();
        let store = cx.update(|cx| {
            Store::new(
                cx,
                crate::oc::NetSender(tx),
                crate::flow::FlowSender(flow_tx),
            )
        });
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();

        let key = store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            let key = store.create_tile(cx).key.clone();
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.harness = HarnessId::from("opencode");
                tile.session_id = Some("ses_oc".into());
                tile.selected_model = Some("opencode-go/deepseek-v4.1-flash".into());
                tile.items.push(Arc::new(ChatItem::UserMessage {
                    key: 900,
                    text: "hi".into(),
                    created_ms: 0,
                }));
            }
            store
                .workspace_by_session
                .insert("ses_oc".into(), folder.clone());
            store.tile_by_session.insert("ses_oc".into(), key.clone());
            store
                .ui
                .harness_by_session
                .insert("ses_oc".into(), HarnessId::from("opencode"));
            store.runtimes.insert(
                folder.clone(),
                WorkspaceRuntime {
                    stream_status: oc::StreamStatus::Connected,
                    healthy: Some(true),
                },
            );
            store.refresh_commands(&key, cx);
            // the app-owned command is in the menu before GET /command lands
            assert!(
                store
                    .tile_commands(&key)
                    .iter()
                    .any(|command| command.name == "compact" && command.source == "local")
            );
            assert!(store.tile_commands_loading(&key));
            key
        });

        // a server answer without compact keeps the app-owned row exactly once
        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::CommandsLoaded {
                    ws_key: folder.clone(),
                    result: Ok(vec![CommandInfo {
                        name: "init".into(),
                        name_lower: "init".into(),
                        description: "guided AGENTS.md setup".into(),
                        source: "command".into(),
                    }]),
                },
                cx,
            );
            assert_eq!(
                store
                    .tile_commands(&key)
                    .iter()
                    .filter(|command| command.name == "compact")
                    .count(),
                1
            );
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.input = "/compact".into();
            }
            store.send_from_tile(&key, cx);
        });

        let mut compacted = None;
        while let Ok(command) = rx.try_recv() {
            if let NetCommand::Request {
                request: ApiRequest::CompactSession { session_id, model },
                ..
            } = command
            {
                compacted = Some((session_id, model));
                break;
            }
        }
        assert_eq!(
            compacted,
            Some(("ses_oc".into(), "opencode-go/deepseek-v4.1-flash".into()))
        );
        store.update(cx, |store, cx| {
            store.on_net_event(
                UiEvent::SessionCompacted {
                    session_id: "ses_oc".into(),
                    result: Ok(()),
                },
                cx,
            );
            let tile = store.tile_by_key(&key).expect("tile");
            assert!(
                !tile
                    .items
                    .iter()
                    .any(|item| matches!(item.as_ref(), ChatItem::UserMessage { text, .. } if text == "/compact")),
                "a compact command must not appear as a model message"
            );
            assert!(tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text == "Context compacted.")
            }));
        });

        // an untouched draft has nothing to summarize: no session is created
        let draft = store.update(cx, |store, cx| {
            let draft = store.create_tile(cx).key.clone();
            if let Some(tile) = store.tile_by_key_mut(&draft) {
                tile.harness = HarnessId::from("opencode");
                tile.input = "/compact".into();
            }
            store.focused_tile = Some(draft.clone());
            store.send_from_tile(&draft, cx);
            let tile = store.tile_by_key(&draft).expect("draft");
            assert!(tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text == "Nothing to compact yet — send a message first.")
            }));
            draft
        });
        while let Ok(command) = rx.try_recv() {
            assert!(
                !matches!(
                    command,
                    NetCommand::Request {
                        request: ApiRequest::CreateSession { .. },
                        ..
                    }
                ),
                "an empty /compact must not create a session"
            );
        }
        let _ = draft;
    }

    #[gpui_kit::gpui::test]
    fn running_jobs_orders_chats_by_start_and_activity_follows(cx: &mut gpui::TestAppContext) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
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
        let store = cx.update(Store::for_probe);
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
        let store = cx.update(Store::for_probe);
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
        let store = cx.update(Store::for_probe);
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
        let store = cx.update(Store::for_probe);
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
    /// dsh has no pull that could restore a card the store dropped.
    #[gpui_kit::gpui::test]
    fn closing_a_chat_with_a_pending_card_parks_it_and_reopening_restores_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let _lock = super::test_support::lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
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
        harnesses.insert("session-root".to_string(), HarnessId::from("dsh"));
        let mut subagents = HashMap::new();
        subagents.insert("child".to_string(), subagent("session-root"));
        subagents.insert("grandchild".to_string(), subagent("child"));

        assert_eq!(
            lineage_harness("grandchild", &harnesses, &subagents),
            HarnessId::from("dsh"),
            "an unmarked subagent follows the chat that spawned it"
        );
    }

    #[test]
    fn a_subagents_own_harness_wins_over_the_lineage() {
        let mut harnesses = KeyMap::new();
        harnesses.insert("session-root".to_string(), HarnessId::from("dsh"));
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

    /// A stream that has no live connection must read as "down", not as
    /// "reconnecting": the health poll can still answer ready, and the head
    /// is the only place that difference is visible.
    #[gpui_kit::gpui::test]
    fn a_failed_stream_reads_as_down_and_not_as_reconnecting(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                store.probe_set_stream_status(&folder, oc::StreamStatus::Failed);
            });
        });
        store.read_with(cx, |store, _| {
            assert!(store.stream_down(None));
            assert!(!store.stream_reconnecting(None));
            assert!(store.any_stream_down());
            assert!(!store.any_stream_reconnecting());
        });
        // a reconnecting stream is the other state, and neither claims the other
        store.update(cx, |store, _| {
            store.probe_set_stream_status(&folder, oc::StreamStatus::Reconnecting { attempt: 3 });
        });
        store.read_with(cx, |store, _| {
            assert!(store.stream_reconnecting(None));
            assert!(!store.stream_down(None));
            assert!(!store.any_stream_down());
            assert!(store.any_stream_reconnecting());
        });
        // connected clears both
        store.update(cx, |store, _| {
            store.probe_set_stream_status(&folder, oc::StreamStatus::Connected);
        });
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
    use crate::harness::test_support::FakeHarness;
    use crate::store::test_support::{HomeGuard, lock_home};

    #[gpui_kit::gpui::test]
    fn disabling_a_harness_falls_back_the_default_and_keeps_one(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        store.update(cx, |store, _| {
            store.settings.default_harness = HarnessId::from("dsh");
        });
        store.update(cx, |store, cx| {
            store
                .set_harness_enabled("opencode", false, cx)
                .expect("opencode can be disabled while dsh is on");
        });
        store.read_with(cx, |store, _| {
            assert!(!store.harness_id_enabled("opencode"));
            assert_eq!(store.settings.default_harness, HarnessId::from("dsh"));
        });
        store.update(cx, |store, cx| {
            assert!(store.set_harness_enabled("dsh", false, cx).is_err());
            assert!(store.harness_id_enabled("dsh"));
        });
    }

    /// B: the attach must not run on the GPUI thread.
    ///
    /// `Harness::start` for an attached harness shells out to `service status`
    /// and polls until the service answers — seconds of wall clock. Running
    /// that here froze the window: the settings row, the tile and the door all
    /// went silent for the whole boot. The store now hands the boot to the
    /// background executor and installs the adapter when its answer lands, so
    /// the click returns immediately and `attached` still only ever holds an
    /// adapter whose `start()` really returned `Ok`.
    /// B: the attach must not run on the GPUI thread.
    ///
    /// `Harness::start` for an attached harness shells out to `service status`
    /// and polls until the service answers — seconds of wall clock in the real
    /// CLI. Running that inline froze the window: the settings row, the tile
    /// and the door all went silent for the whole boot. The store now hands
    /// the boot to the background executor and installs the adapter when its
    /// answer lands, so the click returns at once while `attached` still only
    /// ever holds an adapter whose `start()` really returned `Ok`.
    #[gpui_kit::gpui::test]
    fn the_attach_boots_off_the_ui_thread_and_installs_only_on_success(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let _lock = lock_home();
        let home = HomeGuard::new();
        // A CLI whose `service status` costs measurable wall clock and whose
        // `service start` fails at once: the boot takes ~700 ms and ends in a
        // typed failure, so the test proves the *shape* (off-thread, install
        // only on Ok) without waiting out the real 12.5 s poll ladder.
        let cli = home.home.join("slow-opencode");
        std::fs::write(
            &cli,
            "#!/bin/sh\n\
             if [ \"$1\" = \"service\" ] && [ \"$2\" = \"status\" ]; then\n\
               sleep 0.7\n\
               echo stopped\n\
             else\n\
               echo 'no service here' >&2\n\
               exit 1\n\
             fi\n",
        )
        .expect("slow CLI");
        let mut permissions = std::fs::metadata(&cli).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&cli, permissions).expect("permissions");

        let store = cx.update(Store::for_probe);
        store.update(cx, |store, _| {
            store.settings.harnesses.insert(
                "opencode-v2".into(),
                crate::settings::HarnessEntry::new(true, cli.to_string_lossy().into_owned()),
            );
        });

        // the click: it must return well before the boot it started finishes
        let started = std::time::Instant::now();
        store.update(cx, |store, cx| {
            store.ensure_attached(&HarnessId::new("opencode-v2"), cx);
        });
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "the attach call returns at once instead of blocking the UI thread \
             for the whole boot, which the fake costs 700 ms of (took {elapsed:?})"
        );
        store.read_with(cx, |store, _| {
            assert!(
                store.is_attaching(&HarnessId::new("opencode-v2")),
                "the boot is recorded as in flight"
            );
            assert!(
                store.attached(&HarnessId::new("opencode-v2")).is_none(),
                "nothing is installed before the adapter really started"
            );
        });

        // a second click during the boot must not start a second attach
        store.update(cx, |store, cx| {
            store.ensure_attached(&HarnessId::new("opencode-v2"), cx);
        });
        store.read_with(cx, |store, _| {
            assert!(
                store.is_attaching(&HarnessId::new("opencode-v2")),
                "the in-flight marker survives a second click, so the boot is \
                 not doubled and the service is not started twice"
            );
            assert!(
                store.attached(&HarnessId::new("opencode-v2")).is_none(),
                "and the second click installed nothing either"
            );
        });

        // the boot runs on real threads against a real child process: wait for
        // its answer the way a person would, by letting the executor turn
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            store.update(cx, |store, cx| store.drain_attaches(cx));
            if !store.read_with(cx, |store, _| {
                store.is_attaching(&HarnessId::new("opencode-v2"))
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the boot answers instead of leaving the row connecting forever"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        store.read_with(cx, |store, _| {
            let detail = store
                .attached_status(&HarnessId::new("opencode-v2"))
                .cloned()
                .unwrap_or_default();
            assert!(
                store.attached(&HarnessId::new("opencode-v2")).is_none(),
                "the fake CLI never brings a service up, so no adapter is installed"
            );
            assert!(
                detail.contains("no service here"),
                "the failure carries the CLI's own reason instead of leaving \
                 the row blank: {detail:?}"
            );
        });
    }

    /// B: an attach whose answer never lands expires on its own deadline.
    ///
    /// Both timers that read the answer lane (the 50 ms foreground drain and
    /// the store's 1 Hz tick) are best-effort — this gpui rev does not service
    /// cross-thread channel wakeups on foreground tasks. If both were ever
    /// dropped, the id would sit in `attaching` and the settings row would say
    /// "Connecting…" forever. The deadline is recorded at attach start and the
    /// store checks it from every drain, so the row turns into a named failure
    /// even when no answer ever arrives.
    ///
    /// The fake CLI here sleeps far past the deadline and never prints a
    /// status: nothing but the deadline can end this attach.
    #[gpui_kit::gpui::test]
    fn an_attach_that_never_answers_expires_with_a_named_failure(cx: &mut gpui::TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let _lock = lock_home();
        let home = HomeGuard::new();
        // `service status` never finishes: the attach cannot answer at all.
        let cli = home.home.join("silent-opencode");
        std::fs::write(
            &cli,
            "#!/bin/sh\n\
             sleep 300\n\
             echo stopped\n",
        )
        .expect("silent CLI");
        let mut permissions = std::fs::metadata(&cli).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&cli, permissions).expect("permissions");

        let store = cx.update(Store::for_probe);
        let harness = HarnessId::new("opencode-v2");
        store.update(cx, |store, _| {
            store.settings.harnesses.insert(
                "opencode-v2".into(),
                crate::settings::HarnessEntry::new(true, cli.to_string_lossy().into_owned()),
            );
            // the real deadline is 60 s; the escape is what is under test, so
            // the probe reads it at a length a test can wait out
            store.attach_deadline = std::time::Duration::from_millis(200);
        });

        store.update(cx, |store, cx| {
            store.ensure_attached(&harness, cx);
        });
        store.read_with(cx, |store, _| {
            assert!(
                store.is_attaching(&harness),
                "the silent boot is in flight to begin with"
            );
        });

        // No answer will ever arrive. Let the deadline pass, then let the store
        // notice it the way a tick would; the row must stop connecting.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let expired = store.update(cx, |store, cx| store.expire_attaches(cx));
        assert!(expired, "the deadline retires the silent attach");
        store.read_with(cx, |store, _| {
            assert!(
                !store.is_attaching(&harness),
                "the id leaves `attaching` once the deadline passes, so the row \
                 cannot say Connecting… forever"
            );
            assert!(
                store.attached(&harness).is_none(),
                "nothing was installed for a boot that never answered"
            );
            let detail = store.attached_status(&harness).cloned().unwrap_or_default();
            assert!(
                detail.contains("did not answer"),
                "the escape is a named failure, not a blank row: {detail:?}"
            );
        });
        assert!(
            !store.update(cx, |store, cx| store.expire_attaches(cx)),
            "a second pass finds nothing left to retire"
        );
    }

    /// B: a late answer to an attach the deadline already retired is dropped.
    ///
    /// The serial is what makes the escape safe. Without it, the adapter the
    /// silent boot finally produced would install itself after the row said
    /// the connect did not answer — reporting a success nobody asked for, and
    /// leaving a live child behind if the next click had already started a
    /// second boot.
    #[gpui_kit::gpui::test]
    fn a_late_attach_answer_is_dropped_after_its_deadline(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        let harness = HarnessId::new("opencode-v2");

        store.update(cx, |store, _| {
            store.attach_deadline = std::time::Duration::from_millis(0);
            store.attaching.insert(
                harness.clone(),
                AttachStamp {
                    started: Instant::now(),
                    attempt: 7,
                },
            );
        });
        // the deadline is zero: the entry is already past it
        store.update(cx, |store, cx| {
            assert!(store.expire_attaches(cx));
        });

        // the boot that would have answered attempt 7 now answers, late
        let flags_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flags_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let adapter =
            FakeHarness::with_flags("opencode-v2", flags_started.clone(), flags_stopped.clone());
        store.update(cx, |store, cx| {
            store.on_attach_outcome(
                AttachOutcome::Ready {
                    harness: harness.clone(),
                    attempt: 7,
                    adapter: Box::new(adapter),
                },
                cx,
            );
        });
        store.read_with(cx, |store, _| {
            assert!(
                store.attached(&harness).is_none(),
                "a retired attempt must not install its adapter on a late answer"
            );
        });
        assert!(
            flags_stopped.load(std::sync::atomic::Ordering::SeqCst),
            "the dropped adapter is stopped, so its child cannot outlive the drop"
        );
    }

    /// B: refreshing an attached harness re-reads its catalog and ends the
    /// spin.
    ///
    /// `refresh_catalog` called `ensure_attached` and stopped there. Once the
    /// adapter is in that call is a no-op, and an attached catalog read emits
    /// no `ModelsLoaded`: the settings refresh button spun forever while the
    /// rows kept the catalog it never re-read.
    #[gpui_kit::gpui::test]
    fn refreshing_an_attached_harness_rereads_its_catalog(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        let harness = HarnessId::new("opencode-v2");
        store.update(cx, |store, _| {
            store.settings.harnesses.insert(
                "opencode-v2".into(),
                crate::settings::HarnessEntry::new(true, "opencode"),
            );
            store.attached.insert(
                harness.clone(),
                Box::new(FakeHarness::with_models(
                    "opencode-v2",
                    vec![crate::harness::Model {
                        key: "provider/fresh".into(),
                        provider: "provider".into(),
                        variants: vec!["high".into()],
                        context_limit: 1000,
                    }],
                )),
            );
        });

        store.update(cx, |store, cx| {
            store.refresh_catalog(harness.clone(), cx);
        });

        store.read_with(cx, |store, _| {
            assert!(
                store.models_refreshing.is_none(),
                "the refresh spinner clears as soon as the attached catalog lands"
            );
            assert!(
                store.models_live.contains(&harness),
                "the re-read catalog counts as live, so the Variant rows stop \
                 saying the catalog was never read"
            );
            assert!(store.models.contains(&"provider/fresh".to_string()));
            assert_eq!(
                store.variants_for(&harness, "provider/fresh"),
                vec!["high".to_string()]
            );
        });
    }

    /// B: a refresh the attach cannot answer must end the spin too.
    ///
    /// A disabled attached harness never gets an adapter, so no later event
    /// would clear `models_refreshing`: the settings refresh control would spin
    /// for the rest of the session.
    #[gpui_kit::gpui::test]
    fn refreshing_a_disabled_attached_harness_clears_the_spinner(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        let harness = HarnessId::new("opencode-v2");
        store.update(cx, |store, _| {
            store.settings.harnesses.insert(
                "opencode-v2".into(),
                crate::settings::HarnessEntry::new(false, "opencode"),
            );
        });

        store.update(cx, |store, cx| {
            store.refresh_catalog(harness.clone(), cx);
        });

        store.read_with(cx, |store, _| {
            assert!(
                store.models_refreshing.is_none(),
                "no attach is coming to clear the spinner, so the refresh clears \
                 it itself"
            );
            let detail = store.attached_status(&harness).cloned().unwrap_or_default();
            assert!(
                detail.contains("disabled"),
                "the row names why nothing was read: {detail:?}"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn a_disabled_harness_refuses_sends_with_a_note(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
        let key = cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                store.seed_probe_tile(&folder, "s1", "Probe", Vec::new(), false, cx)
            })
        });
        store.update(cx, |store, cx| {
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.input = "hello".into();
            }
            store
                .set_harness_enabled("opencode", false, cx)
                .expect("dsh keeps the app usable");
            store.send_from_tile(&key, cx);
        });
        store.read_with(cx, |store, _| {
            let tile = store.tile_by_key(&key).expect("the tile is open");
            assert!(tile.items.iter().any(|item| matches!(
                item.as_ref(),
                ChatItem::SystemNote { text, .. } if text.contains("disabled")
            )));
            assert!(!store.is_busy("s1"));
        });
    }

    #[gpui_kit::gpui::test]
    fn a_v1_draft_does_not_inherit_the_dsh_agent(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.settings.default_harness = HarnessId::from("opencode");
                store.ui.agent = Some("standard".into());
                let tile = store.create_tile(cx);
                assert_eq!(tile.harness, HarnessId::from("opencode"));
                assert!(
                    tile.selected_agent.is_none(),
                    "v1 must not carry dsh's standard agent"
                );
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn a_v2_draft_does_not_inherit_the_dsh_agent(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let store = cx.update(Store::for_probe);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store
                    .set_harness_enabled("opencode-v2", true, cx)
                    .expect("v2 can be enabled");
                store
                    .set_harness_enabled("opencode", false, cx)
                    .expect("dsh keeps the app usable");
                store.settings.default_harness = HarnessId::from("opencode-v2");
                store.ui.agent = Some("standard".into());
                let tile = store.create_tile(cx);
                assert_eq!(tile.harness, HarnessId::from("opencode-v2"));
                assert!(
                    tile.selected_agent.is_none(),
                    "v2 must not carry dsh's standard agent"
                );
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn a_disabled_workspace_harness_does_not_start_its_server(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let (store, net) = cx.update(Store::for_probe_with_net);
        cx.update(|cx| {
            store.update(cx, |store, cx| {
                store.add_workspace(&folder, cx);
                store
                    .set_harness_enabled("opencode", false, cx)
                    .expect("dsh keeps the app usable");
            });
        });
        while net.try_recv().is_ok() {}

        cx.update(|cx| {
            store.update(cx, |store, cx| store.start_workspace(&folder, cx));
        });
        let mut starts = Vec::new();
        while let Ok(command) = net.try_recv() {
            if let NetCommand::StartServer { harness, .. } = command {
                starts.push(harness);
            }
        }
        assert!(
            starts.is_empty(),
            "a disabled workspace harness must not be started: {starts:?}"
        );
    }

    /// A click on an attached chat opens it through the adapter's own message
    /// log. The old path routed it to the workspace's opencode v1 server: with
    /// v1 disabled `start_workspace` parked the click forever, and with it
    /// enabled the wrong backend was asked for the session.
    #[gpui_kit::gpui::test]
    fn an_attached_chat_opens_through_its_adapter(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let home = HomeGuard::new();
        let folder = home.home.join("workspace");
        std::fs::create_dir_all(&folder).expect("workspace");
        let folder = folder.to_string_lossy().to_string();
        let store = cx.update(Store::for_probe);
        let harness = HarnessId::new("opencode-v2");
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            store
                .workspace_by_session
                .insert("s1".into(), folder.clone());
            store
                .ui
                .harness_by_session
                .insert("s1".into(), harness.clone());
            store
                .title_by_session
                .insert("s1".into(), "Attached chat".into());
            if let Some(ws) = store.workspace_by_path_mut(&folder) {
                ws.state.sessions.push("s1".into());
            }
            store.attached.insert(
                harness.clone(),
                Box::new(FakeHarness::with_transcript(
                    "opencode-v2",
                    vec![
                        crate::harness::HistoryMessage {
                            message: crate::harness::MessageSnapshot {
                                id: "m1".into(),
                                session: crate::harness::SessionId::new("s1"),
                                role: crate::harness::MessageRole::User,
                                created_ms: 1,
                                completed_ms: None,
                                provider: None,
                                model: None,
                                error: None,
                                tokens: None,
                                cost_micros: None,
                            },
                            parts: vec![crate::harness::HistoryPart {
                                id: "m1:text".into(),
                                payload: crate::harness::PartPayload::Text("hello".into()),
                            }],
                        },
                        crate::harness::HistoryMessage {
                            message: crate::harness::MessageSnapshot {
                                id: "m2".into(),
                                session: crate::harness::SessionId::new("s1"),
                                role: crate::harness::MessageRole::Assistant,
                                created_ms: 2,
                                completed_ms: Some(3),
                                provider: Some("provider-1".into()),
                                model: Some("model-1".into()),
                                error: None,
                                tokens: None,
                                cost_micros: None,
                            },
                            parts: vec![crate::harness::HistoryPart {
                                id: "m2:text".into(),
                                payload: crate::harness::PartPayload::Text("hi".into()),
                            }],
                        },
                    ],
                )),
            );
        });

        store.update(cx, |store, cx| store.select_session("s1", cx));

        store.read_with(cx, |store, _| {
            let key = store
                .tile_by_session
                .get("s1")
                .expect("the attached chat opened a tile")
                .clone();
            let tile = store.tile_by_key(&key).expect("the tile exists");
            assert_eq!(tile.harness, harness, "the tile keeps its own backend");
            assert!(
                tile.items.iter().any(|item| matches!(
                    item.as_ref(),
                    ChatItem::UserMessage { text, .. } if text == "hello"
                )),
                "the user message restores"
            );
            assert!(
                tile.items.iter().any(|item| matches!(
                    item.as_ref(),
                    ChatItem::AssistantText { text, .. } if text == "hi"
                )),
                "the answer restores"
            );
        });
    }
}
