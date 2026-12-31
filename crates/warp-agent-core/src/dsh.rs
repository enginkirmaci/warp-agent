//! DeepSeek Harness (`dsh web`) client + the opencode-event translation layer.
//!
//! dsh is not opencode-compatible: unary calls go to `POST /api/<method>` with
//! a `{type:"client-request", rpcId, method, payload:{args}}` envelope, and
//! streams ride one WebSocket at `/api/remote.mux` carrying logical-stream
//! frames (open/item/end/cancel). Auth is a per-process launch token printed
//! on stdout, exchanged at `GET /connect?token=…&interactions=answer` for a
//! `dsh-auth-*` cookie that must ride every /api call and the WS handshake;
//! the cookie dies with its WebSocket, so every reconnect re-exchanges it.
//!
//! This module is the dsh adapter's protocol client: the adapter folds dsh's
//! durable session events into opencode-shaped messages/parts (full-text-so-far,
//! the same field names the typed event translation reads) and translates them
//! into the app-level vocabulary. No store code calls into it.
//!
//! The one presentation-only input is dsh's `assistant-stream` follow frame
//! (`assistantStream: true` on `session/follow`): dense model chunks that are
//! shown while an attempt runs and superseded by the durable
//! `assistant/message` on commit. Live part ids are built with the durable
//! fold's own numbering so the commit replaces the rows in place; a chunk gap,
//! an abandoned attempt, or a commit that does not write the part all retract
//! them, because nothing here is replayable.

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use std::time::{Duration, Instant};

use crate::harness::HarnessId;
use crate::oc::{
    AgentInfo, CommandInfo, ModelInfo, QuestionOptionInfo, QuestionPromptInfo, SessionInfo,
    StoredMessage, StreamStatus, UiEvent,
};

/// How long a single follow snapshot may take to arrive before GetMessages
/// gives up (the pump may still be reconnecting).
const SNAPSHOT_WAIT: Duration = Duration::from_secs(10);
/// HTTP timeout for the `/connect` token exchange (dsh has no health
/// endpoint; the WS pump's own connection state is the liveness signal).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// How much history one `session/follow` asks for. dsh's own web client opens
/// a session with `maxMessages: 500` and a `turnWindow` floor, and a follow
/// answers at most one such window: the app used to ask for 120 records and
/// never page, so a long chat silently lost its beginning. Records are durable
/// events (a tool call and its result are two), so 500 is roughly a dozen
/// turns — the same opening window the reference client shows.
const FOLLOW_WINDOW: i64 = 500;
/// The user-message floor for that window, so a window opens on a turn
/// boundary instead of mid-turn.
const FOLLOW_MIN_MESSAGES: i64 = 50;
/// How much history the one `session/page` call asks for. A follow stops at
/// its opening window and only reports `hasMore`, so a chat longer than that
/// window would open with its beginning missing. dsh's `session/page` answers
/// "every record up to `throughSeq`" and honours this bound, so one generous
/// page seeds the whole transcript; the reference client's own jump loop uses
/// 500-record pages, and 8000 covers a very long session in one round trip.
const HISTORY_PAGE: i64 = 8_000;

/// How often a live assistant attempt flushes its text-so-far to the store.
/// The store already coalesces repaints at 10 fps, so this is the adapter's
/// own cadence: it keeps a dense token stream from serializing every delta
/// into the event channel (and from there into the door).
const LIVE_FLUSH: Duration = Duration::from_millis(50);
/// A flush also fires early once this many bytes arrived, so a burst never
/// waits out the cadence.
const LIVE_FLUSH_BYTES: usize = 1_024;
/// A live part travels as an append, except when it crosses this much text:
/// the full snapshot then resynchronises a store that fell behind (a reopened
/// chat, a dropped frame), so drift never outlives one window.
const LIVE_KEYFRAME_BYTES: usize = 4_096;

// ---- spawn ---------------------------------------------------------------

/// Waits for the `dsh web: http://…/?token=…` line and exchanges the token
/// for an API cookie. Returns the cookie (bare `name=value` pair).
/// This module is the dsh harness's protocol client; the registry owns the id.
fn harness_id() -> HarnessId {
    HarnessId::new("dsh")
}

pub async fn connect_with_token(base_url: &str, token: &str) -> Result<String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CONNECT_TIMEOUT)
        .build()?;
    // never follow the 302 — the cookie rides this very response
    let resp = http
        .get(format!("{base_url}/connect"))
        .query(&[("token", token), ("interactions", "answer")])
        .send()
        .await
        // `reqwest`'s Display embeds the request URL, and this one carries the
        // `/connect?token=…` credential: a failed connect would otherwise put
        // the door's token in the log. `without_url` keeps the reason only.
        .map_err(|err| anyhow::anyhow!("dsh /connect failed: {}", err.without_url()))?;
    for (name, value) in resp.headers().iter() {
        if name.as_str() == "set-cookie"
            && let Ok(full) = value.to_str()
            && let Some(pair) = full.split(';').next()
            && pair.starts_with("dsh-auth-")
        {
            return Ok(pair.to_string());
        }
    }
    Err(anyhow!(
        "dsh /connect returned no auth cookie (status {})",
        resp.status()
    ))
}

/// Extracts the launch token from a `dsh web` stdout line, if it is the URL
/// line. Plain char scan — the token alphabet is urlsafe base64.
pub fn token_from_line(line: &str) -> Option<&str> {
    let idx = line.find("token=")?;
    let rest = &line[idx + "token=".len()..];
    let end = rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_alphanumeric() && *c != '_' && *c != '-')
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let token = &rest[..end];
    if token.is_empty() { None } else { Some(token) }
}

// ---- shared state ---------------------------------------------------------

#[derive(Default)]
pub struct DshSessionState {
    pub snapshot_seen: bool,
    pub title: Option<String>,
    /// Ordered opencode-shaped messages; the fold appends and updates in place.
    pub messages: Vec<MessageAcc>,
    /// dsh event seqs each message was built from (surfaceOp replace pruning).
    pub seqs_by_message: HashMap<String, Vec<i64>>,
    /// The routed model's real context capacity, in tokens, from the
    /// `contextPressure` projection. dsh's catalog lists no window of its own
    /// (`models/catalog` carries id/name/reasoning only), so the live
    /// projection is the only place this number exists. `None` until a
    /// snapshot names it, and `0` never stands in for "unknown": a missing
    /// window must not read as a full one.
    pub context_window: Option<i64>,
    /// Tokens dsh itself meters against that window (`pressureTokens`). It is
    /// the server's compaction figure, so it counts the conversation once —
    /// unlike the per-step usage rows, whose cached-input totals repeat the
    /// same prefix on every step and cannot be summed into one context size.
    pub pressure_tokens: Option<i64>,
    /// The model key that window belongs to (`provider/model` from the
    /// projection's `modelSelection.lastUsed`), so a learned capacity can be
    /// filed under the catalog row that needs it.
    pub routed_model: Option<String>,
    /// Whether the latest folded turn has a durable `turn/end`. A turn that
    /// started but has not ended cannot be proven terminal or ask-free.
    pub turn_done: bool,
    /// Whether the folded transcript covers the whole durable log (no
    /// unpaged history remains). Prompt absence is only proof when this is
    /// true.
    pub history_complete: bool,
    /// Whether more history exists before the window the follow delivered.
    /// dsh reports this per snapshot and expects the client to page; ignoring
    /// it opened long chats with their beginning silently missing.
    pub has_more: bool,
    /// The newest sequence the snapshot carries. `session/page` answers "every
    /// record up to `throughSeq`", so this is the cursor that re-reads the
    /// whole log; asking with the window's *oldest* sequence instead pages only
    /// the few records before it, which is how a long chat stayed truncated.
    pub newest_seq: Option<i64>,
    /// The assistant attempt dsh is streaming right now, if any. This is
    /// presentation data, never the replay source: the durable
    /// `assistant/message` stays authoritative and every part id here is
    /// chosen to equal the one the durable fold writes, so the commit
    /// replaces the live text in place instead of adding a second answer.
    live: Option<LiveAttempt>,
}

#[derive(Default)]
pub struct MessageAcc {
    pub id: String,
    pub role: String,
    pub created_ms: i64,
    pub info: Value,
    pub parts: Vec<Value>,
    /// part id → index into parts
    pub part_at: HashMap<String, usize>,
}

impl MessageAcc {
    fn opencode_message(&self) -> StoredMessage {
        StoredMessage {
            id: self.id.clone(),
            role: self.role.clone(),
            created_ms: self.created_ms,
            info: self.info.clone(),
            parts: self.parts.clone(),
        }
    }
}

/// One dsh event folded into [`DshSessionState`], plus the opencode events to
/// emit for it on the live path.
pub struct FoldOutcome {
    pub message_updated: Option<Value>,
    pub part_updated: Vec<Value>,
    /// Appends to parts the store already holds (`message.part.delta`), the
    /// cheap form of the same update: only the new tail travels, and its
    /// `length` lets the store refuse a delta for a row it does not have.
    pub part_delta: Vec<Value>,
    pub extra: Vec<Value>,
}

impl FoldOutcome {
    fn new() -> Self {
        Self {
            message_updated: None,
            part_updated: Vec::new(),
            part_delta: Vec::new(),
            extra: Vec::new(),
        }
    }
}

// ---- the live assistant attempt -------------------------------------------

/// One assistant attempt dsh is streaming, as its `assistant-stream` frames
/// report it (`start` / `chunk` / `end`). The frozen shape is the Web client's
/// own presentation fold: dense transient chunks are shown while the attempt
/// runs, and the committed `assistant/message` supersedes them. Nothing here
/// is ever persisted; a reconnect either adopts the server's baseline for the
/// same attempt or retracts these rows and waits for the commit.
#[derive(Default)]
struct LiveAttempt {
    attempt_id: String,
    turn: i64,
    step: i64,
    /// The durable message this attempt will settle into (`dsh-{turn}-{step}`,
    /// the id `fold_assistant_message` uses).
    message_id: String,
    /// Stream block index → the part its deltas accumulate into. Tool blocks
    /// never appear here: their rows already fan out from `tool/call`.
    blocks: BTreeMap<usize, LiveBlock>,
    /// Stream block index → the tool call its deltas are building. The row is a
    /// head start on the durable `tool/call`: same id, so the call replaces it
    /// in place when the model stops streaming the arguments.
    tools: BTreeMap<usize, LiveTool>,
    /// Next part ordinal. `fold_assistant_message` numbers its text and
    /// reasoning parts from one shared counter that skips tool blocks, so
    /// keeping the same counter is what makes a live part id equal its
    /// committed id.
    next_ordinal: usize,
    /// The dense chunk position this attempt expects next. dsh indexes chunks
    /// from zero without gaps; a mismatch means a gap we cannot splice, so the
    /// live rows are retracted and the durable commit is left to render.
    next_chunk: usize,
    /// Whether the store already knows the message row (role and stamp).
    message_sent: bool,
    created_ms: i64,
    last_flush: Option<Instant>,
    pending_bytes: usize,
    /// Part ids already sent to the store, so an abandoned attempt or a
    /// superseding commit can retract exactly those rows.
    emitted: Vec<String>,
}

struct LiveBlock {
    /// The durable part suffix (`-t{n}` / `-r{n}`).
    ordinal: usize,
    reasoning: bool,
    text: String,
    dirty: bool,
    /// How many bytes of `text` the store already holds: the tail beyond this
    /// is what a delta flush appends.
    sent_len: usize,
}

struct LiveTool {
    call_id: String,
    name: String,
    /// The arguments as they arrive: a prefix of the JSON the call will commit.
    arguments: String,
    dirty: bool,
}

impl LiveAttempt {
    fn same_attempt(&self, attempt_id: &str) -> bool {
        self.attempt_id == attempt_id
    }
}

/// Whether the live text should be flushed to the store now: the first chunk,
/// the cadence, or a burst that outpaced it.
fn live_flush_due(live: &LiveAttempt) -> bool {
    // a block start carries no text: it must not spend the first-flush slot
    if live.pending_bytes == 0 {
        return false;
    }
    if live.pending_bytes >= LIVE_FLUSH_BYTES {
        return true;
    }
    live.last_flush.is_none_or(|at| at.elapsed() >= LIVE_FLUSH)
}

// ---- the client handle ----------------------------------------------------

/// Cloneable handle shared by the request tasks and the WS pump. The pump owns
/// the socket; requests are plain HTTP and only read the cookie.
#[derive(Clone)]
pub struct DshHandle {
    inner: Arc<Inner>,
}

struct Inner {
    base_url: String,
    token: String,
    http: reqwest::Client,
    cookie: RwLock<String>,
    /// outbound WS frames (open/cancel) → the pump's writer half
    ws_tx: async_channel::Sender<String>,
    pub sessions: Mutex<HashMap<String, DshSessionState>>,
    /// child session id → its parent, learned from `session/list`. A subagent
    /// session is only addressable through its durable parent address; the
    /// plain `session` address is refused with `session/agent-busy`.
    parents: Mutex<HashMap<String, String>>,
    /// last follow-stream error code per session, so a wait can retry a
    /// subagent address the list named after the stream had already opened
    follow_errors: Mutex<HashMap<String, String>>,
    /// `$events` ready clientId — answers to waterfalls are keyed by it
    client_id: Mutex<Option<String>>,
    /// open question waterfalls by eventId, for reply mapping
    pub pending_questions: Mutex<HashMap<String, Vec<QuestionPromptInfo>>>,
    /// last session.error per session: one backend failure arrives twice (a
    /// transient `$events` emit plus the durable `turn/end`) and the
    /// second copy must not render a second error card
    recent_errors: Mutex<HashMap<String, (String, std::time::Instant)>>,
    /// ids the registry reports as archived (the cumulative reply of every
    /// `workspace/archiveSession`). Archived sessions keep coming back in
    /// `session/list` — the projection only drops them on compaction — and
    /// the list item carries no archive marker, so they are filtered here
    archived: Mutex<HashSet<String>>,
    /// Whether `archived` has been seeded from the registry baseline yet. The
    /// `archiveSession` reply alone only knows this process's own deletes.
    archived_seeded: std::sync::atomic::AtomicBool,
    /// Whether `session/follow` may opt into dsh's live assistant frames. A
    /// server that predates the field rejects the request, so the pump turns
    /// this off and reopens the follow without it — a chat must never go dark
    /// because the app asked for a nicer one.
    assistant_stream: std::sync::atomic::AtomicBool,
    rpc_counter: std::sync::atomic::AtomicU64,
}

impl DshHandle {
    pub fn new(base_url: &str, token: &str, ws_tx: async_channel::Sender<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                base_url: base_url.trim_end_matches('/').to_string(),
                token: token.to_string(),
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    // a unary RPC must not hang a request task forever; the
                    // SMS/event stream is a WebSocket and is not affected
                    .connect_timeout(Duration::from_secs(8))
                    .timeout(Duration::from_secs(120))
                    .build()
                    .unwrap_or_default(),
                cookie: RwLock::new(String::new()),
                ws_tx,
                sessions: Mutex::new(HashMap::new()),
                parents: Mutex::new(HashMap::new()),
                follow_errors: Mutex::new(HashMap::new()),
                client_id: Mutex::new(None),
                pending_questions: Mutex::new(HashMap::new()),
                recent_errors: Mutex::new(HashMap::new()),
                archived: Mutex::new(HashSet::new()),
                archived_seeded: std::sync::atomic::AtomicBool::new(false),
                assistant_stream: std::sync::atomic::AtomicBool::new(true),
                rpc_counter: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.inner.base_url
    }

    /// Whether a follow may ask for dsh's live assistant frames.
    fn assistant_stream(&self) -> bool {
        self.inner
            .assistant_stream
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Learns that this server cannot take the `assistantStream` opt-in; the
    /// follow is reopened without it and the rest of the session runs on
    /// durable events alone, exactly as before the field existed.
    fn disable_assistant_stream(&self) {
        self.inner
            .assistant_stream
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// True when this exact error message was already folded for the session
    /// seconds ago (the backend mirrors one failure through both the transient
    /// `$events` emit and the durable `turn/end`); records it otherwise.
    fn error_seen(&self, session_id: &str, message: &str) -> bool {
        let mut recent = self.inner.recent_errors.lock().expect("dsh errors");
        let fresh = !matches!(
            recent.get(session_id),
            Some((last, at)) if *last == message && at.elapsed() < std::time::Duration::from_secs(10)
        );
        if fresh {
            recent.insert(
                session_id.to_string(),
                (message.to_string(), std::time::Instant::now()),
            );
        }
        fresh
    }

    pub fn set_cookie(&self, cookie: String) {
        *self.inner.cookie.write().expect("dsh cookie") = cookie;
    }

    /// Remembers the registry's cumulative archived-session ids (the reply of
    /// `workspace/archiveSession`; the delete call site falls back to the
    /// deleted id itself when the reply carries no list).
    pub(crate) fn note_archived(&self, ids: &[String]) {
        let mut archived = self.inner.archived.lock().expect("dsh archived");
        archived.extend(ids.iter().cloned());
    }

    /// Replaces the archived set with the registry's own baseline.
    ///
    /// `workspace/archiveSession`'s reply only teaches this process the
    /// archives it performed, so after a restart the set was empty and every
    /// chat deleted in an earlier session rode `session/list` straight back
    /// into the sidebar. dsh keeps the authoritative set and ships it in
    /// `workspace/follow`'s baseline (`archivedSessionIds`, a required field),
    /// so one read on connect seeds the real list. A failure leaves the set
    /// as it was: an unreachable baseline must not resurrect the deletions a
    /// later `archiveSession` reply already taught us.
    /// Seeds the archive set on first use.
    ///
    /// The set matters because `session/list` keeps naming archived chats
    /// forever (the projection only drops them on compaction), and an
    /// `archiveSession` reply only teaches this process the archives it
    /// performed — so after a restart every chat deleted in an earlier session
    /// came straight back. The authoritative list is the `archivedSessionIds`
    /// in `workspace/follow`'s baseline.
    ///
    /// It is read on the pump's own mux rather than a second socket: dsh
    /// serves one Remote stream client per connection and answers a second
    /// `/api/remote.mux` with 409 Conflict, which is how the separate-socket
    /// attempt failed. The pump opens the stream on every (re)connect, and
    /// `dispatch_frame` files the baseline here.
    pub(crate) async fn ensure_archived_seeded(&self) {
        if self
            .inner
            .archived_seeded
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        // the pump opens `workspace` on connect; a listing that races it
        // waits a bounded moment rather than seeding from an empty set
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if self
                .inner
                .archived_seeded
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) fn is_archived(&self, session_id: &str) -> bool {
        self.inner
            .archived
            .lock()
            .expect("dsh archived")
            .contains(session_id)
    }

    /// Records that the baseline carrying the archive set has arrived.
    pub(crate) fn mark_archived_seeded(&self) {
        self.inner
            .archived_seeded
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Remembers the parent a `session/list` row named, so this chat can be
    /// followed through its subagent address.
    fn note_parent(&self, session_id: &str, parent_id: &str) {
        self.inner
            .parents
            .lock()
            .expect("dsh parents")
            .insert(session_id.to_string(), parent_id.to_string());
    }

    /// Marks a session as a subagent without naming its parent, learned from
    /// dsh refusing to cancel it as a plain session. The parent id is unknown
    /// here, so the follow address keeps the plain form; only the stop route
    /// (which takes the child id alone) needs this.
    pub(crate) fn note_child(&self, session_id: &str) {
        let mut parents = self.inner.parents.lock().expect("dsh parents");
        parents.entry(session_id.to_string()).or_default();
    }

    fn parent_of(&self, session_id: &str) -> Option<String> {
        self.inner
            .parents
            .lock()
            .expect("dsh parents")
            .get(session_id)
            .cloned()
    }

    /// Whether the host knows this session as somebody's child. A subagent is
    /// interrupted through its own endpoint: `session/cancel` against a child
    /// is refused, and only the child's durable id is the caller's to send.
    pub(crate) fn is_child(&self, session_id: &str) -> bool {
        self.inner
            .parents
            .lock()
            .expect("dsh parents")
            .contains_key(session_id)
    }

    /// Records an error frame for a follow stream, so `messages` can tell an
    /// address refusal from a slow snapshot.
    fn note_follow_error(&self, session_id: &str, code: &str) {
        self.inner
            .follow_errors
            .lock()
            .expect("dsh follow errors")
            .insert(session_id.to_string(), code.to_string());
    }

    fn follow_errored(&self, session_id: &str, code: &str) -> bool {
        self.inner
            .follow_errors
            .lock()
            .expect("dsh follow errors")
            .get(session_id)
            .is_some_and(|last| last == code)
    }

    /// Re-reads `session/list` only for its parent fields: a chat can be
    /// opened from a restored tile before the workspace list lands, so the
    /// follow address may not know yet that it is a subagent.
    async fn refresh_parents(&self) -> Result<()> {
        let value = self.rpc("session/list", json!({ "_request": {} })).await?;
        for item in value
            .pointer("/items")
            .and_then(Value::as_array)
            .unwrap_or(&Vec::new())
        {
            let (Some(id), Some(parent)) = (
                item.get("sessionId").and_then(Value::as_str),
                item.get("parentSessionId").and_then(Value::as_str),
            ) else {
                continue;
            };
            self.note_parent(id, parent);
        }
        Ok(())
    }

    /// The durable address a follow stream opens with. `session/list` names a
    /// subagent's parent; a child followed as an ordinary session is refused
    /// (`session/agent-busy: subagent Sessions require their durable parent
    /// address`), so the parent turns the address into the `subagent` kind.
    fn follow_address(&self, session_id: &str) -> Value {
        // a blank parent is "known to be a child, parent unknown" (see
        // `note_child`); it must not become a subagent address with an empty
        // parent id, which the server would refuse
        match self
            .parent_of(session_id)
            .filter(|parent| !parent.is_empty())
        {
            Some(parent_session_id) => json!({
                "kind": "subagent",
                "parentSessionId": parent_session_id,
                "childSessionId": session_id,
                "mode": "unknown",
            }),
            None => json!({ "kind": "session", "sessionId": session_id }),
        }
    }

    pub fn cookie(&self) -> String {
        self.inner.cookie.read().expect("dsh cookie").clone()
    }

    pub fn set_client_id(&self, id: &str) {
        *self.inner.client_id.lock().expect("dsh client id") = Some(id.to_string());
    }

    /// Plain liveness probe for the health poll: any HTTP answer (the fence's
    /// 401 included) proves the server process is serving.
    pub async fn alive(&self) -> bool {
        self.inner
            .http
            .get(format!("{}/", self.inner.base_url))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .is_ok()
    }

    /// Unary RPC. A 401 means the cookie died with a dropped WS: re-exchange
    /// the token and retry once.
    pub async fn rpc(&self, method: &str, args: Value) -> Result<Value> {
        let id = format!(
            "warp-{}",
            self.inner
                .rpc_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let mut waited_for_cookie = false;
        for _ in 0..2 {
            let cookie = self.cookie();
            let body = json!({
                "type": "client-request",
                "rpcId": id,
                "method": method,
                "payload": { "args": args },
            });
            let resp = self
                .inner
                .http
                .post(format!("{}/api/{method}", self.inner.base_url))
                .header("content-type", "application/json")
                .header("cookie", cookie.clone())
                .json(&body)
                .send()
                .await
                .with_context(|| format!("dsh rpc {method} failed"))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && !waited_for_cookie {
                // A `/connect` here would mint a second Peer: the cookie would
                // answer waterfalls owned by the event-stream generation and
                // the gateway refuses it (`Remote event result belongs to
                // another Peer`). The pump owns the one live generation, so
                // wait for it to publish its cookie and retry on that.
                waited_for_cookie = true;
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while self.cookie() == cookie && std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                if self.cookie() != cookie {
                    continue;
                }
                return Err(anyhow!("dsh rpc {method}: unauthorized"));
            }
            let value: Value = resp.json().await.context("dsh rpc response was not JSON")?;
            let result = value.pointer("/result").cloned().unwrap_or(Value::Null);
            if result.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(result.get("value").cloned().unwrap_or(Value::Null));
            }
            let error = result.get("error").cloned().unwrap_or(Value::Null);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown dsh error");
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("gateway/error");
            return Err(anyhow!("dsh {method}: {message} ({code})"));
        }
        Err(anyhow!(
            "dsh rpc {method}: unauthorized after cookie refresh"
        ))
    }

    /// Opens (once) the follow stream for a session and waits for its snapshot
    /// so history can be read from the folded state.
    pub async fn messages(&self, session_id: &str) -> Result<Vec<StoredMessage>> {
        self.ensure_follow(session_id).await?;
        let deadline = std::time::Instant::now() + SNAPSHOT_WAIT;
        let mut retried = false;
        let mut paged = false;
        loop {
            // the follow answered one opening window; when it reports more,
            // the rest is older than the window's first sequence and has to be
            // paged in or a long chat opens with its beginning missing
            let pending = {
                let sessions = self.inner.sessions.lock().expect("dsh sessions");
                sessions.get(session_id).and_then(|state| {
                    state
                        .snapshot_seen
                        .then(|| {
                            state
                                .has_more
                                .then_some(state.newest_seq)
                                .flatten()
                                .filter(|seq| *seq > 0)
                        })
                        .map(|through| (through, state.messages.len()))
                })
            };
            if let Some((through, _)) = pending {
                if let Some(through) = through
                    && !paged
                {
                    paged = true;
                    self.page_history(session_id, through).await;
                    continue;
                }
                let sessions = self.inner.sessions.lock().expect("dsh sessions");
                let Some(state) = sessions.get(session_id) else {
                    return Ok(Vec::new());
                };
                return Ok(state
                    .messages
                    .iter()
                    .map(MessageAcc::opencode_message)
                    .collect());
            }
            // A restored child tile opens before its workspace list has named
            // the parent, so the first follow used the plain session address
            // and the server refused it. Learn the parent and reopen once.
            if !retried && self.follow_errored(session_id, "session/agent-busy") {
                retried = true;
                self.forget_session(session_id);
                self.refresh_parents().await.ok();
                if self.parent_of(session_id).is_some() {
                    self.ensure_follow(session_id).await?;
                    continue;
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!("dsh history for this chat did not arrive in time"));
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }

    /// Every model key whose window a followed session has named, taken from
    /// each session's own `modelSelection`. The catalog RPC carries no window,
    /// so this is how the learned capacity reaches `models/catalog`'s
    /// rows; the most recent session to name a key wins.
    pub fn learned_windows(&self) -> HashMap<String, i64> {
        let sessions = self.inner.sessions.lock().expect("dsh sessions");
        let mut windows = HashMap::new();
        for state in sessions.values() {
            let Some(window) = state.context_window else {
                continue;
            };
            let Some(key) = state.routed_model.as_deref() else {
                continue;
            };
            windows.insert(key.to_string(), window);
        }
        windows
    }

    /// Replaces a follow window's history with the session's full log.
    ///
    /// `session/follow` answers one opening window and reports `hasMore` for
    /// the rest; the app used to ignore that flag, so a chat longer than the
    /// window opened with its beginning silently missing. `session/page`
    /// answers every record up to `throughSeq`, so one call re-reads the whole
    /// log and the transcript is folded from that instead of the window. The
    /// projections the follow carried (title, context window, routed model)
    /// survive, because they describe the session rather than the window.
    ///
    /// A failure is not fatal: the window the follow already delivered is a
    /// readable transcript, so the chat opens short rather than not at all.
    async fn page_history(&self, session_id: &str, through_seq: i64) {
        let mut through = through_seq;
        let mut records = Vec::new();
        let mut complete = false;
        // a page is bounded; keep walking back until it has `hasMore: false`
        for _ in 0..16 {
            let page = match self
                .rpc(
                    "session/page",
                    json!({ "request": {
                        "address": self.follow_address(session_id),
                        "throughSeq": through,
                        "maxMessages": HISTORY_PAGE,
                    } }),
                )
                .await
            {
                Ok(page) => page,
                Err(err) => {
                    tracing::debug!("dsh session/page failed for {session_id}: {err:#}");
                    return;
                }
            };
            let mut batch: Vec<Value> = page
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if batch.is_empty() {
                complete = true;
                break;
            }
            let oldest = batch
                .iter()
                .filter_map(|record| record.pointer("/event/seq").and_then(Value::as_i64))
                .min();
            batch.extend(records);
            records = batch;
            let more = page
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !more {
                complete = true;
                break;
            }
            match oldest {
                // no window can reach further back: stop rather than spin
                Some(oldest) if more && oldest > 0 && oldest < through => through = oldest,
                oldest => {
                    complete = oldest == Some(0);
                    break;
                }
            }
        }
        if records.is_empty() {
            return;
        }
        // oldest first, so the fold appends the transcript in reading order
        records.sort_by_key(|record| record.pointer("/event/seq").and_then(Value::as_i64));
        let mut sessions = self.inner.sessions.lock().expect("dsh sessions");
        let Some(state) = sessions.get_mut(session_id) else {
            return;
        };
        let title = state.title.clone();
        let context_window = state.context_window;
        let pressure_tokens = state.pressure_tokens;
        let routed_model = state.routed_model.clone();
        // the live attempt is presentation, not history: a full re-read of
        // the log must not silence the deltas still arriving for it
        let live = state.live.take();
        *state = DshSessionState {
            snapshot_seen: true,
            title,
            context_window,
            pressure_tokens,
            routed_model,
            ..DshSessionState::default()
        };
        state.live = live;
        for record in &records {
            let event = record.get("event").cloned().unwrap_or(Value::Null);
            if !event.is_null() {
                let _ = fold_event(state, session_id, &event);
            }
        }
        state.history_complete = complete;
    }

    /// Opens the follow stream for a session if it is not open yet. Frames
    /// arrive on the pump; the state entry existing is what "open" means here.
    pub async fn ensure_follow(&self, session_id: &str) -> Result<()> {
        {
            let mut sessions = self.inner.sessions.lock().expect("dsh sessions");
            let exists = sessions.contains_key(session_id);
            if !exists {
                sessions.insert(session_id.to_string(), DshSessionState::default());
            }
            if exists {
                return Ok(());
            }
        }
        self.inner
            .follow_errors
            .lock()
            .expect("dsh follow errors")
            .remove(session_id);
        let frame = follow_frame(
            session_id,
            self.follow_address(session_id),
            None,
            self.assistant_stream(),
        );
        self.send_ws_frame(&frame).await
    }

    async fn send_ws_frame(&self, frame: &Value) -> Result<()> {
        // bounded channel to the pump; `.send().await` (not send_blocking)
        // keeps a full channel from stalling a tokio worker (audit B5)
        self.inner
            .ws_tx
            .send(frame.to_string())
            .await
            .map_err(|_| anyhow!("dsh stream pump is not running"))
    }

    /// Any session id we already follow — skills/file search need an agent.
    pub fn any_session(&self) -> Option<String> {
        self.inner
            .sessions
            .lock()
            .expect("dsh sessions")
            .keys()
            .next()
            .cloned()
    }

    /// Test seam: install a followed session state without opening a live
    /// WebSocket follow stream.
    #[cfg(test)]
    pub(crate) fn seed_session_for_test(
        &self,
        session_id: &str,
        messages: Vec<MessageAcc>,
        turn_done: bool,
        history_complete: bool,
    ) {
        let state = DshSessionState {
            snapshot_seen: true,
            messages,
            has_more: false,
            turn_done,
            history_complete,
            ..DshSessionState::default()
        };
        self.inner
            .sessions
            .lock()
            .expect("dsh sessions")
            .insert(session_id.to_string(), state);
    }

    /// Whether the latest followed snapshot/log for this session carries a
    /// durable `turn/end`. `None` means the session's state is not followed yet.
    pub fn session_turn_done(&self, session_id: &str) -> Option<bool> {
        let sessions = self.inner.sessions.lock().expect("dsh sessions");
        sessions
            .get(session_id)
            .filter(|state| state.snapshot_seen)
            .map(|state| state.turn_done)
    }

    /// Whether the followed transcript for this session covers the whole log.
    /// `None` means the session's state is not followed yet.
    pub fn session_history_complete(&self, session_id: &str) -> Option<bool> {
        let sessions = self.inner.sessions.lock().expect("dsh sessions");
        sessions
            .get(session_id)
            .filter(|state| state.snapshot_seen)
            .map(|state| state.history_complete)
    }

    /// Answer an approval waterfall: response is the opencode vocabulary
    /// ("once"/"always"/"reject"); dsh only has one-shot grants.
    pub async fn answer_approval(&self, event_id: &str, response: &str) -> Result<()> {
        let value = if response == "reject" {
            "rejected"
        } else {
            "allowed-once"
        };
        self.event_result(event_id, json!({ "kind": "result", "value": value }))
            .await
    }

    /// Answer a question waterfall from the opencode `Vec<Vec<String>>` shape
    /// (one selection list per question, in order).
    pub async fn answer_question(&self, event_id: &str, answers: &[Vec<String>]) -> Result<()> {
        let questions = self
            .inner
            .pending_questions
            .lock()
            .expect("dsh questions")
            .get(event_id)
            .cloned()
            .unwrap_or_default();
        let mut items = Vec::new();
        for (index, question) in questions.iter().enumerate() {
            let given = answers.get(index).cloned().unwrap_or_default();
            let mut selected = Vec::new();
            let mut custom = String::new();
            for answer in &given {
                if question.options.iter().any(|o| o.label == *answer) {
                    selected.push(answer.clone());
                } else if !answer.trim().is_empty() {
                    custom = answer.clone();
                }
            }
            items.push(
                json!({ "id": question_key(question), "selected": selected, "custom": custom }),
            );
        }
        self.inner
            .pending_questions
            .lock()
            .expect("dsh questions")
            .remove(event_id);
        self.event_result(
            event_id,
            json!({ "kind": "result", "value": { "answers": items } }),
        )
        .await
    }

    pub async fn reject_question(&self, event_id: &str) -> Result<()> {
        self.inner
            .pending_questions
            .lock()
            .expect("dsh questions")
            .remove(event_id);
        self.event_result(
            event_id,
            json!({ "kind": "rejected", "error": { "name": "dismissed", "message": "dismissed" } }),
        )
        .await
    }

    async fn event_result(&self, event_id: &str, outcome: Value) -> Result<()> {
        let client_id = self
            .inner
            .client_id
            .lock()
            .expect("dsh client id")
            .clone()
            .ok_or_else(|| anyhow!("dsh event stream not ready"))?;
        self.rpc(
            "$events/result",
            json!({ "clientId": client_id, "eventId": event_id, "outcome": outcome }),
        )
        .await
        .map(|_| ())
    }

    /// Clears every folded snapshot for a new connection generation and returns
    /// the session ids whose follow streams the pump must reopen. The pump
    /// writes those frames on its own socket: routing them back through the
    /// bounded outbound channel would wait on the pump to drain a channel it
    /// is the only reader of, deadlocking once a reconnect needs more frames
    /// than the channel holds (audit B5).
    fn reconnect_sessions(&self) -> Vec<String> {
        let session_ids: Vec<String> = self
            .inner
            .sessions
            .lock()
            .expect("dsh sessions")
            .keys()
            .cloned()
            .collect();
        // a fresh generation forgets every snapshot; drop folded state so the
        // new snapshot re-seeds instead of duplicating
        {
            let mut sessions = self.inner.sessions.lock().expect("dsh sessions");
            for id in &session_ids {
                if let Some(state) = sessions.get_mut(id) {
                    // the live attempt survives the reset: the snapshot that
                    // follows either adopts it (still running) or reconciles
                    // its rows against the durable window
                    let live = state.live.take();
                    *state = DshSessionState::default();
                    state.live = live;
                }
            }
        }
        // the archive set is re-read on the new generation's baseline, so a
        // chat unarchived elsewhere does not stay hidden behind a stale id
        self.inner.archived.lock().expect("dsh archived").clear();
        self.inner
            .archived_seeded
            .store(false, std::sync::atomic::Ordering::Relaxed);
        session_ids
    }

    /// Drops a chat's folded state after the user deleted it. Also cancels the
    /// server-side follow stream, and dispatch ignores frames for a session
    /// that is no longer in the map, so a late frame cannot recreate it.
    pub fn forget_session(&self, session_id: &str) {
        self.inner
            .sessions
            .lock()
            .expect("dsh sessions")
            .remove(session_id);
        self.inner
            .recent_errors
            .lock()
            .expect("dsh errors")
            .remove(session_id);
        let frame = json!({
            "type": "cancel",
            "streamId": follow_stream_id(session_id),
        });
        // full means the pump is behind; the state is already gone, so a
        // dropped cancel only leaves a stream whose frames dispatch ignores
        let _ = self.inner.ws_tx.try_send(frame.to_string());
    }
}

fn follow_stream_id(session_id: &str) -> String {
    format!("follow-{session_id}")
}

/// The one `workspace/follow` stream the pump keeps open: its baseline carries
/// the registry's `archivedSessionIds`, the only authority on which chats the
/// user deleted in an earlier session.
const WORKSPACE_STREAM: &str = "workspace";

/// The `session/follow` open frame for one session. `before` is the oldest
/// sequence already held: dsh answers a follow with at most one window of
/// records ending at (and including) that sequence, so a second request with
/// the oldest held sequence walks one window further back. Without it the
/// server returns its newest window, which is what a live follow wants.
///
/// `assistant_stream` is the live-presentation opt-in (`assistantStream: true`
/// in dsh's own schema): the follow then also carries dsh's dense
/// `assistant-stream` frames while a model attempt runs. It is dropped for a
/// server that refuses it, because a rejected follow costs the whole chat.
pub(crate) fn follow_frame(
    session_id: &str,
    address: Value,
    before: Option<i64>,
    assistant_stream: bool,
) -> Value {
    let mut request = json!({
        "address": address,
        "maxMessages": FOLLOW_WINDOW,
        "turnWindow": { "minMessages": FOLLOW_MIN_MESSAGES, "minTurns": 2 },
    });
    if let Some(before) = before {
        request["beforeSeq"] = json!(before);
    }
    if assistant_stream {
        request["assistantStream"] = json!(true);
    }
    json!({
        "type": "open",
        "streamId": follow_stream_id(session_id),
        "endpoint": "session/follow",
        "payload": { "args": { "request": request } },
    })
}

/// Stable key for a question (dsh questions carry their own id; fall back to
/// the question text so answers still correlate).
fn question_key(question: &QuestionPromptInfo) -> String {
    // the caller's id is what the question tool echoes back; the question
    // text is only a last-resort correlation for a malformed request
    let id = question.id.trim();
    if !id.is_empty() {
        id.to_string()
    } else {
        let text = question.question.trim();
        if text.is_empty() {
            "(empty)".to_string()
        } else {
            text.to_string()
        }
    }
}

// ---- catalogs and sessions -------------------------------------------------

/// Creates a dsh session owned by `folder` (dsh sessions carry their own cwd)
pub(crate) async fn create_session(
    handle: &DshHandle,
    folder: Option<&str>,
    title: &str,
) -> Result<SessionInfo> {
    let mut args = json!({});
    if let Some(folder) = folder.filter(|f| !f.is_empty()) {
        args["request"]["cwd"] = json!(folder);
    } else {
        args["request"] = json!({});
    }
    let value = handle.rpc("session/create", args).await?;
    let id = value
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("dsh session/create returned no sessionId"))?
        .to_string();
    handle.ensure_follow(&id).await.ok();
    // dsh's create request has no title field: a fork or a door-named chat
    // carries one, so set it once the session exists. A plain "New chat"
    // needs no rename — the server titles it from the first prompt.
    let mut accepted_title = "New chat".to_string();
    let wanted = title.trim();
    if !wanted.is_empty() && wanted != "New chat" {
        match handle
            .rpc(
                "session/rename",
                json!({ "request": { "sessionId": &id, "title": wanted } }),
            )
            .await
        {
            Ok(value) => {
                accepted_title = value
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(wanted)
                    .to_string();
            }
            Err(err) => {
                // the local title still names the chat; the server will
                // normalize it after the first prompt
                tracing::warn!("[dsh] session title not set: {err:#}");
                accepted_title = wanted.to_string();
            }
        }
    }
    Ok(SessionInfo {
        id,
        title: accepted_title,
        updated_ms: now_ms(),
        created_ms: now_ms(),
        parent_id: None,
        running: false,
        origin: None,
    })
}

pub(crate) async fn list_sessions(
    handle: &DshHandle,
    folder: Option<&str>,
) -> Result<Vec<(SessionInfo, Option<String>)>> {
    // the archive filter below is only as good as its set: the first listing
    // of a launch seeds it from the registry's baseline, or every chat deleted
    // in an earlier session comes straight back
    handle.ensure_archived_seeded().await;
    let value = handle
        .rpc("session/list", json!({ "_request": {} }))
        .await?;
    let mut sessions = Vec::new();
    for item in value
        .pointer("/items")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let cwd = item.get("cwd").and_then(Value::as_str);
        if let Some(folder) = folder {
            // dsh serves every folder from one process; a workspace only sees its own
            if cwd != Some(folder) {
                continue;
            }
        }
        // archived chats keep riding the list (see Inner.archived)
        let id = item.get("sessionId").and_then(Value::as_str).unwrap_or("");
        if handle.is_archived(id) {
            continue;
        }
        let info = SessionInfo {
            id: id.to_string(),
            title: projection_title(item)
                .filter(|t| !t.is_empty())
                .unwrap_or("New chat")
                .to_string(),
            updated_ms: item.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
            created_ms: 0,
            parent_id: item
                .get("parentSessionId")
                .and_then(Value::as_str)
                .map(String::from),
            // the list row is the live truth for a running child: a subagent
            // that was created and finished inside one parent turn never
            // emits a status flip this app could otherwise see
            running: item
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            origin: item
                .get("origin")
                .and_then(Value::as_str)
                .filter(|origin| *origin == "subagent")
                .map(|_| crate::oc::SessionOrigin::Subagent),
        };
        if let Some(parent_id) = &info.parent_id {
            handle.note_parent(&info.id, parent_id);
        }
        sessions.push((info, cwd.map(str::to_string)));
    }
    Ok(sessions)
}

/// The normalized title in a dsh projection. `session/list` flattens the
/// title projection to a plain string, while a follow snapshot carries the
/// projection object (`{ title, messageSeqs, source, … }`); both shapes name
/// the same value.
pub(crate) fn projection_title(value: &Value) -> Option<&str> {
    let title = value.pointer("/projections/values/title")?;
    title
        .as_str()
        .or_else(|| title.get("title").and_then(Value::as_str))
}

pub(crate) async fn model_catalog(handle: &DshHandle) -> Result<Vec<ModelInfo>> {
    // dsh renamed this RPC from `session/modelCatalog` to `models/catalog` in
    // 0.2.3-alpha.3; the old route now answers a plain-text 404 ("not found"),
    // which is why a refresh kept the cached list and reported no JSON answer.
    let value = handle.rpc("models/catalog", json!({})).await?;
    // `models/catalog` lists id, name and reasoning efforts only — no
    // window. The capacity a ticket needs comes from the `contextPressure`
    // projection of a followed session, and the routed model is the one that
    // session last used, so the window learned there is stamped on that key.
    // Unlearned models keep 0, which the readout renders as a bare token
    // count rather than inventing a percentage.
    let learned = handle.learned_windows();
    let mut models = Vec::new();
    for group in value
        .get("groups")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let provider = group.get("id").and_then(Value::as_str).unwrap_or("");
        if provider.is_empty() {
            continue;
        }
        for model in group
            .get("models")
            .and_then(Value::as_array)
            .unwrap_or(&Vec::new())
        {
            let name = model.get("id").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let mut variants: Vec<String> = model
                .pointer("/reasoning/efforts")
                .and_then(Value::as_array)
                .map(|efforts| {
                    efforts
                        .iter()
                        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            variants.sort_by_key(|v| (crate::variant_rank(v), v.to_lowercase()));
            models.push(ModelInfo {
                key: format!("{provider}/{name}"),
                harness: harness_id(),
                variants,
                context_limit: learned
                    .get(&format!("{provider}/{name}"))
                    .copied()
                    .unwrap_or(0),
            });
        }
    }
    Ok(models)
}

pub(crate) async fn agent_presets(handle: &DshHandle) -> Result<Vec<AgentInfo>> {
    let value = handle.rpc("agentPresets/list", json!({})).await?;
    let mut agents = Vec::new();
    for preset in value
        .pointer("/presets")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let Some(name) = preset.get("id").and_then(Value::as_str) else {
            continue;
        };
        let is_default = preset
            .get("isDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if preset.get("broken").and_then(Value::as_str).is_some() {
            continue;
        }
        agents.push(AgentInfo {
            name: name.to_string(),
            mode: if is_default {
                "primary".into()
            } else {
                "all".into()
            },
            hidden: false,
        });
    }
    Ok(agents)
}

/// The agent's slash-command catalog: `commands/list` (the builtin actions,
/// `compact` first) merged with `skills/list`. Both are agent-scoped; without
/// a session there is nothing to ask. A command wins a name collision because
/// it is the runnable definition.
pub async fn commands(handle: &DshHandle, session_id: Option<&str>) -> Result<Vec<CommandInfo>> {
    let Some(session) = session_id
        .map(str::to_string)
        .or_else(|| handle.any_session())
    else {
        return Ok(Vec::new());
    };
    let mut commands = Vec::new();
    let mut seen = HashSet::new();
    match handle
        .rpc("commands/list", json!({ "agentId": session }))
        .await
    {
        Ok(value) => {
            for command in value.as_array().into_iter().flatten() {
                let Some(name) = command.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let lower = name.to_lowercase();
                if !seen.insert(lower.clone()) {
                    continue;
                }
                commands.push(CommandInfo {
                    name: name.to_string(),
                    name_lower: lower,
                    description: command
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    source: "command".into(),
                    skill_id: None,
                });
            }
        }
        Err(err) => tracing::debug!("dsh commands/list failed: {err:#}"),
    }
    match handle
        .rpc(
            "skills/list",
            json!({ "request": { "sessionId": session } }),
        )
        .await
    {
        Ok(value) => {
            for skill in value
                .get("skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = skill.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let lower = name.to_lowercase();
                if !seen.insert(lower.clone()) {
                    continue;
                }
                commands.push(CommandInfo {
                    name: name.to_string(),
                    name_lower: lower,
                    description: skill
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    source: "skill".into(),
                    skill_id: None,
                });
            }
        }
        // an older dsh may not expose skills/list: keep the commands, and only
        // fail the whole menu when there is nothing at all to show
        Err(err) if commands.is_empty() => return Err(err),
        Err(err) => tracing::debug!("dsh skills/list failed: {err:#}"),
    }
    commands.sort_by(|a, b| a.name_lower.cmp(&b.name_lower));
    Ok(commands)
}

/// Runs one listed command through dsh's command registry. The RPC's `result`
/// carries the text the UI should show; `kind: "error"` becomes an `Err` so
/// the note is styled as a failure.
pub async fn execute_command(handle: &DshHandle, session_id: &str, line: &str) -> Result<String> {
    let value = handle
        .rpc(
            "commands/execute",
            json!({
                "agentId": session_id,
                "line": line,
                "submittedAttachments": [],
            }),
        )
        .await?;
    let result = value.get("result").cloned().unwrap_or(Value::Null);
    let kind = result
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let text = result.get("text").and_then(Value::as_str).unwrap_or("");
    if kind == "success" {
        Ok(text.to_string())
    } else if text.is_empty() {
        Err(anyhow!("the command did not run"))
    } else {
        Err(anyhow!(text.to_string()))
    }
}

pub(crate) async fn find_files(handle: &DshHandle, query: &str) -> Result<Vec<String>> {
    let Some(agent) = handle.any_session() else {
        return Ok(Vec::new());
    };
    let value = handle
        .rpc(
            "fileReferences/list",
            json!({ "agentId": agent, "query": query }),
        )
        .await?;
    Ok(value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.get("path").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// Sends a prompt (plain text, slash text, images — dsh expands commands
/// itself) with the tile's model/effort selection applied first.
pub async fn send_message(
    handle: &DshHandle,
    session_id: &str,
    text: &str,
    model: Option<&str>,
    variant: Option<&str>,
    _agent: Option<&str>,
    attachments: &[(String, String, std::sync::Arc<Vec<u8>>)], // (filename, mime, bytes)
) -> Result<()> {
    if let Some(model) = model {
        let (provider, name) = match model.split_once('/') {
            Some((p, m)) => (p, m),
            None => (model, ""),
        };
        if !name.is_empty() {
            let mut selection =
                json!({ "sessionId": session_id, "provider": provider, "model": name });
            if let Some(effort) = variant {
                selection["reasoningEffort"] = json!(effort);
            }
            // selection is durable "next request"; failures fall back to the
            // session's current model rather than blocking the send
            if let Err(err) = handle
                .rpc("session/selectModel", json!({ "request": selection }))
                .await
            {
                tracing::warn!("[dsh] selectModel ignored: {err:#}");
            }
        }
    }
    handle.ensure_follow(session_id).await.ok();
    let mut content = Vec::new();
    // images first, matching the reference clients' ordering
    for (file_name, mime, data) in attachments {
        if mime.starts_with("image/") {
            content.push(json!({
                "type": "image",
                "mediaType": mime,
                "data": crate::base64_encode(data),
                "name": file_name,
            }));
        } else {
            content
                .push(json!({ "type": "text", "text": format!("[attached file: {file_name}]") }));
        }
    }
    if !text.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    if content.is_empty() {
        return Ok(());
    }
    // a counter, not a timestamp: two sends within one millisecond (queue
    // drain racing a user send) must not share a requestId
    let request_id = format!(
        "warp-send-{}",
        handle
            .inner
            .rpc_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    handle
        .rpc(
            "session/prompt",
            json!({ "request": {
                "requestId": request_id,
                "sessionId": session_id,
                "mode": "queue",
                "content": content,
            } }),
        )
        .await
        .map(|_| ())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---- event translation (the fold) -----------------------------------------

/// The store-side repair a rebuilt snapshot asks for: live rows the durable
/// window now carries (replace them with the committed text) and live rows it
/// does not (the attempt settled while disconnected, so retract them).
#[derive(Default)]
struct SnapshotLive {
    /// The message row of an attempt the store does not know yet: a chat opened
    /// mid-answer sees the row's role and stamp before any of its text.
    message: Option<Value>,
    /// Rows the rebuilt durable window carries: the committed text wins.
    replace: Vec<Value>,
    /// Rows neither the window nor the resumed attempt carries: delete them.
    retract: Vec<String>,
    /// The resumed attempt's text so far, published after the retraction so a
    /// reused id is never deleted from under the new text.
    live: Vec<Value>,
}

/// Rebuilds one session's state from a follow snapshot: the records fold into
/// the message list, and the projections carry the facts the catalog cannot
/// name (the title, the routed model's context window and the server's own
/// metered conversation size).
fn absorb_snapshot(state: &mut DshSessionState, value: &Value) -> SnapshotLive {
    let session_id = value
        .pointer("/header/id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // a reconnect resets the folded state; the live attempt is presentation
    // the store still shows, so it is carried across and reconciled below
    let live = state.live.take();
    *state = DshSessionState::default();
    state.snapshot_seen = true;
    for record in value
        .get("records")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        let event = record.get("event").cloned().unwrap_or(Value::Null);
        if !event.is_null() {
            // history fold: builds state, emits nothing — GetMessages reads
            // the result once snapshot_seen flips
            let _ = fold_event(state, &session_id, &event);
        }
    }
    if let Some(title) = projection_title(value) {
        state.title = Some(title.to_string());
    }
    // the routed model's real capacity and the server's own metered
    // conversation size: the catalog names neither, so this snapshot is the
    // only source the context readout can trust
    state.context_window = value
        .pointer("/projections/values/contextPressure/contextWindow")
        .and_then(Value::as_i64)
        .filter(|window| *window > 0);
    state.pressure_tokens = value
        .pointer("/projections/values/contextPressure/pressureTokens")
        .and_then(Value::as_i64)
        .filter(|tokens| *tokens >= 0);
    state.routed_model = value
        .pointer("/projections/values/modelSelection/lastUsed")
        .and_then(|used| {
            let provider = used.get("provider").and_then(Value::as_str)?;
            let model = used.get("model").and_then(Value::as_str)?;
            (!provider.is_empty() && !model.is_empty()).then(|| format!("{provider}/{model}"))
        });
    state.has_more = value
        .get("hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    state.history_complete = !state.has_more;
    state.newest_seq = value
        .get("records")
        .and_then(Value::as_array)
        .and_then(|records| {
            records
                .iter()
                .filter_map(|record| record.pointer("/event/seq").and_then(Value::as_i64))
                .max()
        });
    // The follow carrying `assistantStream` also reports the attempt the server
    // is still streaming (`activeAttempt`) together with the compact stream it
    // accumulated. Rebuilding from it is what makes a reconnect resume where the
    // server is instead of at the next delta, and what lets a chat opened
    // mid-answer show the text so far rather than the tail of it.
    let baseline = value.pointer("/assistantStream/activeAttempt");
    let mut repair = SnapshotLive::default();
    let mut previous = live;
    let mut resumed = baseline.and_then(live_from_baseline);
    if let (Some(old), Some(fresh)) = (previous.as_mut(), resumed.as_mut())
        && old.same_attempt(&fresh.attempt_id)
    {
        // the same attempt is still running: the server's stream is the whole
        // truth for the rows already on screen, so the presentation is rebuilt
        // from it and nothing is repaired. The row is known to the store and
        // the emitted ids stay claimable for the commit's own settlement.
        fresh.message_sent = old.message_sent;
        if fresh.created_ms == 0 {
            fresh.created_ms = old.created_ms;
        }
        fresh.emitted = std::mem::take(&mut old.emitted);
        previous = None;
    }
    if let Some(old) = previous {
        // the attempt the store was showing is no longer the server's: its
        // rows take the committed text where the rebuilt window carries them,
        // and are retracted where it does not
        for id in old.emitted {
            match state
                .messages
                .iter()
                .flat_map(|message| message.parts.iter())
                .find(|part| part.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                Some(part) => repair.replace.push(part.clone()),
                None => repair.retract.push(id),
            }
        }
    }
    let Some(mut fresh) = resumed.take() else {
        return repair;
    };
    if !fresh.message_sent {
        fresh.message_sent = true;
        repair.message = Some(json!({
            "type": "message.updated",
            "properties": {
                "sessionID": session_id,
                "info": {
                    "id": fresh.message_id,
                    "role": "assistant",
                    "time": { "created": fresh.created_ms },
                },
            },
        }));
    }
    state.live = Some(fresh);
    // publish the whole text so far: the store compares a full snapshot, so a
    // replayed row is the same frame the next delta would have produced
    if let Some(live) = state.live.as_mut() {
        for block in live.blocks.values_mut() {
            block.dirty = true;
        }
    }
    let mut outcome = FoldOutcome::new();
    flush_live(state, &session_id, &mut outcome, true);
    // the next delta is the stream resuming, not a cadence tick: it must show
    // at once, the way the first chunk of an answer does
    if let Some(live) = state.live.as_mut() {
        live.last_flush = None;
    }
    repair.live = outcome.part_updated;
    repair
}

/// Builds the presentation of the attempt the server is still streaming, from
/// the compact baseline the follow carries (`assistantStream.activeAttempt`).
///
/// The records are the same chunk sequence the live frames carried — a raw
/// `chunk`, or a run of deltas for one block index — so folding them by the
/// same rule reproduces the text, the block order and therefore the part ids
/// the durable commit will write. `nextIndex` is the server's own cursor; the
/// replay only fills in the text that streamed before it.
fn live_from_baseline(baseline: &Value) -> Option<LiveAttempt> {
    let attempt_id = baseline.get("attemptId").and_then(Value::as_str)?;
    if attempt_id.is_empty() {
        return None;
    }
    let turn = baseline.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let step = baseline.get("step").and_then(Value::as_i64).unwrap_or(0);
    let mut live = LiveAttempt {
        attempt_id: attempt_id.to_string(),
        turn,
        step,
        message_id: format!("dsh-{turn}-{step}"),
        ..LiveAttempt::default()
    };
    let empty = Vec::new();
    for record in baseline
        .get("stream")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        // the earliest member time dates the answer: the compact stream is the
        // only place a chat that opened late can learn when it started
        let at = record
            .get("time0")
            .or_else(|| record.get("time"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if live.created_ms == 0 && at > 0 {
            live.created_ms = at;
        }
        match record.get("type").and_then(Value::as_str).unwrap_or("") {
            // a raw chunk is already the frame the fold understands
            "chunk" => {
                if let Some(chunk) = record.get("chunk") {
                    apply_stream_chunk(&mut live, chunk);
                }
            }
            // a packed run is one block's deltas: joined text folds to the same
            // part as the individual members did
            kind @ ("text-chunks" | "reasoning-chunks") => {
                let text: String = record
                    .get("texts")
                    .and_then(Value::as_array)
                    .map(|texts| texts.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                let index = record.get("index").and_then(Value::as_u64).unwrap_or(0);
                let chunk_type = if kind == "text-chunks" {
                    "text-delta"
                } else {
                    "reasoning-delta"
                };
                apply_stream_chunk(
                    &mut live,
                    &json!({ "type": chunk_type, "index": index, "text": text }),
                );
            }
            // a tool call's arguments own no text part: its row is the call's
            // own, built from the same deltas the live frames carried
            "tool-call-chunks" => {
                let id = record.get("id").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() {
                    continue;
                }
                let arguments: String = record
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| args.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let index = record.get("index").and_then(Value::as_u64).unwrap_or(0);
                let mut chunk = json!({
                    "type": "tool-call-delta",
                    "index": index,
                    "id": id,
                    "argumentsDelta": arguments,
                });
                if let Some(name) = record.get("name").and_then(Value::as_str) {
                    chunk["name"] = json!(name);
                }
                apply_stream_chunk(&mut live, &chunk);
            }
            _ => {}
        }
    }
    if let Some(next) = baseline.get("nextIndex").and_then(Value::as_u64) {
        live.next_chunk = next as usize;
    }
    Some(live)
}

/// Folds one dsh wire event (from a follow stream: `event` frames carry
/// `{type, seq, time, data}`, snapshots carry records of the same shape) into
/// the session state, returning the opencode events to emit live.
pub fn fold_event(state: &mut DshSessionState, session_id: &str, event: &Value) -> FoldOutcome {
    let mut outcome = FoldOutcome::new();
    let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let time = event.get("time").and_then(Value::as_i64).unwrap_or(0);
    let data = event.get("data").cloned().unwrap_or(Value::Null);

    // Compaction replaces an earlier surface range with this event. The wire
    // form is `'append' | {op:'replace', startSeq, endSeq}` (dsh's
    // `DeepSeekSessionLogWireSurfaceOp`), so the replace case is an OBJECT:
    // reading `surfaceOp` as a string missed it every time and left the
    // pre-compaction turns in the transcript forever.
    let replace_range = match event.get("surfaceOp") {
        Some(Value::Object(op)) if op.get("op").and_then(Value::as_str) == Some("replace") => {
            Some((
                op.get("startSeq").and_then(Value::as_i64),
                op.get("endSeq").and_then(Value::as_i64),
            ))
        }
        _ => None,
    };
    if let Some((Some(start), Some(end))) = replace_range {
        prune_range(state, start, end);
    }

    match event_type {
        "user/message" => fold_user_message(state, session_id, seq, time, &data, &mut outcome),
        "assistant/message" => {
            fold_assistant_message(state, session_id, seq, time, &data, &mut outcome);
            // the commit supersedes the live rows: ids that match are replaced
            // in place, and any live row the committed content did not write
            // is retracted rather than left as a second answer
            settle_live(state, session_id, &data, &mut outcome);
        }
        // an attempt that reached settlement without committing a surface
        // message (failed, retried, cancelled): the durable record still holds
        // what the model got through, so the partial answer is written rather
        // than dropped — a person who watched it stream must not lose it when
        // the attempt settles, and a reload must show the same text
        "assistant/attempt" => {
            fold_assistant_attempt(state, session_id, time, &data, &mut outcome);
            // the written parts replace the live rows they share ids with; any
            // row the attempt did not keep (or an attempt with no text at all)
            // is retracted here instead of left as a second answer
            settle_live(state, session_id, &data, &mut outcome);
        }
        "tool/call" => fold_tool_call(state, session_id, seq, time, &data, &mut outcome),
        "tool/result" => fold_tool_result(state, session_id, seq, time, &data, &mut outcome),
        "turn/start" => {
            state.turn_done = false;
            outcome.extra.push(status_event(session_id, "busy"));
        }
        "turn/end" => {
            state.turn_done = true;
            outcome.extra.push(json!({
                "type": "session.idle",
                "properties": { "sessionID": session_id },
            }));
            // a turn that ends without its attempt settling must not leave the
            // live text on screen as if it had been committed
            let turn = data.get("turn").and_then(Value::as_i64);
            if state
                .live
                .as_ref()
                .is_some_and(|live| turn.is_none_or(|turn| live.turn == turn))
            {
                retract_live(state, session_id, &mut outcome);
            }
            if data.pointer("/reason/kind").and_then(Value::as_str) == Some("error") {
                let error = data
                    .pointer("/reason/error")
                    .cloned()
                    .unwrap_or(Value::Null);
                outcome.extra.push(json!({
                    "type": "session.error",
                    "properties": { "sessionID": session_id, "error": {
                        "name": error.get("code").and_then(Value::as_str).unwrap_or("error"),
                        "message": error.get("message").and_then(Value::as_str).unwrap_or("the turn failed"),
                    } },
                }));
            }
        }
        "todo/write" => {
            outcome.extra.push(json!({
                "type": "todo.updated",
                "properties": {
                    "sessionID": session_id,
                    "todos": data.get("todos").cloned().unwrap_or(Value::Null),
                },
            }));
        }
        "session/title" => {
            state.title = data.get("title").and_then(Value::as_str).map(String::from);
            // carry the title itself: the store adopts it for the tile and the
            // sidebar right away, without waiting for a list refresh or the
            // rename reply that may have produced it
            outcome.extra.push(json!({
                "type": "session.updated",
                "properties": { "info": {
                    "id": session_id,
                    "title": state.title,
                } },
            }));
        }
        _ => {}
    }
    if seq > 0 {
        {
            let message = &outcome.message_updated;
            if let Some(updated) = message
                && let Some(id) = updated.pointer("/info/id").and_then(Value::as_str)
            {
                state
                    .seqs_by_message
                    .entry(id.to_string())
                    .or_default()
                    .push(seq);
            }
        }
    }
    outcome
}

fn prune_range(state: &mut DshSessionState, start: i64, end: i64) {
    let dead: Vec<String> = state
        .seqs_by_message
        .iter()
        .filter(|(_, seqs)| seqs.iter().any(|s| *s >= start && *s <= end))
        .map(|(id, _)| id.clone())
        .collect();
    for id in dead {
        state.messages.retain(|m| m.id != id);
        state.seqs_by_message.remove(&id);
    }
}

/// Only genuine human prompts render; injected contexts (runtime snapshots,
/// skill catalogs, time notices, model-change notes) ride user/message events
/// with other source kinds and would bury the transcript.
fn is_human_prompt(data: &Value) -> bool {
    matches!(
        data.pointer("/source/kind").and_then(Value::as_str),
        Some("user")
    )
}

fn fold_user_message(
    state: &mut DshSessionState,
    session_id: &str,
    seq: i64,
    time: i64,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    if !is_human_prompt(data) {
        return;
    }
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        return;
    }
    let message = upsert_message(
        state,
        &id,
        "user",
        time,
        json!({ "id": id, "role": "user", "time": { "created": time } }),
    );
    let empty_blocks = Vec::new();
    let blocks = data
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&empty_blocks);
    for (index, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            continue; // image/file attachment refs need a fetch; render nothing
        }
        let part = json!({
            "id": format!("{id}-{index}"),
            "messageID": id,
            "type": "text",
            "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
        });
        if let Some(part) = upsert_part(message, part) {
            outcome.part_updated.push(part);
        }
    }
    outcome.message_updated = Some(json!({
        "type": "message.updated",
        "properties": { "info": message.info.clone(), "sessionID": session_id },
    }));
    let _ = (seq, session_id);
}

fn fold_assistant_message(
    state: &mut DshSessionState,
    session_id: &str,
    seq: i64,
    time: i64,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    // the assistant message of one step; tool calls of the same step already
    // live under this id (see fold_tool_call)
    let turn = data.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let step = data.get("step").and_then(Value::as_i64).unwrap_or(0);
    let id = format!("dsh-{turn}-{step}");
    let message_value = data.get("message").cloned().unwrap_or(Value::Null);
    let source = message_value
        .pointer("/source")
        .cloned()
        .unwrap_or(Value::Null);
    let usage = data.get("usage").cloned().unwrap_or(Value::Null);
    let tokens = if usage.is_null() {
        json!({})
    } else {
        json!({
            "input": usage.get("inputTokens").and_then(Value::as_i64).unwrap_or(0),
            "output": usage.get("outputTokens").and_then(Value::as_i64).unwrap_or(0),
            "reasoning": usage.get("reasoningTokens").and_then(Value::as_i64).unwrap_or(0),
            "cache": {
                "read": usage.get("cacheReadTokens").and_then(Value::as_i64).unwrap_or(0),
                "write": usage.get("cacheWriteTokens").and_then(Value::as_i64).unwrap_or(0),
            },
        })
    };
    let mut info = json!({
        "id": id,
        "role": "assistant",
        "time": { "created": time },
        "providerID": source.get("provider").and_then(Value::as_str).unwrap_or(""),
        "modelID": source.get("model").and_then(Value::as_str).unwrap_or(""),
        "tokens": tokens,
        "cost": 0,
    });
    // dsh's message source may name the effort tier it ran on. Read it when
    // present and never invent one: an absent tier must not become an empty
    // `variant` the GUI would treat as a real pick.
    if let Some(variant) = source
        .get("variant")
        .and_then(Value::as_str)
        .or_else(|| source.pointer("/model/variant").and_then(Value::as_str))
        .filter(|variant| !variant.is_empty())
    {
        info["variant"] = json!(variant);
    }
    let message = upsert_message(state, &id, "assistant", time, info);
    let empty_blocks = Vec::new();
    let blocks = message_value
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&empty_blocks);
    let mut text_index = 0usize;
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let part = json!({
                    "id": format!("{id}-t{text_index}"),
                    "messageID": id,
                    "type": "text",
                    "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
                });
                if let Some(part) = upsert_part(message, part) {
                    outcome.part_updated.push(part);
                }
                text_index += 1;
            }
            "reasoning" => {
                let part = json!({
                    "id": format!("{id}-r{text_index}"),
                    "messageID": id,
                    "type": "reasoning",
                    "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
                });
                if let Some(part) = upsert_part(message, part) {
                    outcome.part_updated.push(part);
                }
                text_index += 1;
            }
            // tool-call blocks duplicate the tool/call events already folded
            _ => {}
        }
    }
    outcome.message_updated = Some(json!({
        "type": "message.updated",
        "properties": { "info": message.info.clone(), "sessionID": session_id },
    }));
    let _ = seq;
}

/// One opencode-shaped frame retracting a live part the durable log does not
/// carry. The store's `message.part.removed` arm deletes the row by part id,
/// so the transient rows can never outlive their attempt.
fn removed_part(session_id: &str, part_id: &str) -> Value {
    json!({
        "type": "message.part.removed",
        "properties": { "sessionID": session_id, "partID": part_id },
    })
}

/// Retracts every live row this attempt already sent and forgets it. Used when
/// an attempt is abandoned, superseded, rebaselined, or ends without a durable
/// message: the text was never committed, so the transcript must not keep it.
fn retract_live(state: &mut DshSessionState, session_id: &str, outcome: &mut FoldOutcome) {
    let Some(live) = state.live.take() else {
        return;
    };
    for id in live.emitted {
        outcome.extra.push(removed_part(session_id, &id));
    }
}

/// Writes the partial answer of an attempt that settled without committing a
/// surface message: a failed, interrupted or cancelled attempt still records
/// its compact stream, so the blocks are rebuilt by the live fold's own rule
/// (same order, same ids) and the transcript keeps the text a person already
/// watched arrive. A reload folds the same record and shows the same rows.
fn fold_assistant_attempt(
    state: &mut DshSessionState,
    session_id: &str,
    time: i64,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    let turn = data.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let step = data.get("step").and_then(Value::as_i64).unwrap_or(0);
    let id = format!("dsh-{turn}-{step}");
    let empty = Vec::new();
    let stream = data
        .get("stream")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if stream.is_empty() {
        return;
    }
    // the same fold the live frames and a reconnect baseline use: a compact
    // stream of chunks, which rebuilds the blocks, their order and their ids
    let baseline = json!({
        "attemptId": id,
        "turn": turn,
        "step": step,
        "stream": stream,
    });
    let Some(attempt) = live_from_baseline(&baseline) else {
        return;
    };
    let mut parts = Vec::new();
    for block in attempt.blocks.values() {
        if block.text.is_empty() {
            continue;
        }
        parts.push(json!({
            "id": format!("{id}-{}{}", if block.reasoning { "r" } else { "t" }, block.ordinal),
            "messageID": id,
            "type": if block.reasoning { "reasoning" } else { "text" },
            "text": block.text,
        }));
    }
    if parts.is_empty() {
        return;
    }
    // the earliest chunk dates the answer; the settlement time only stands in
    // when the record carried no timing
    let created = if attempt.created_ms > 0 {
        attempt.created_ms
    } else {
        time
    };
    let info = json!({ "id": id, "role": "assistant", "time": { "created": created } });
    let message = upsert_message(state, &id, "assistant", created, info);
    for part in parts {
        if let Some(part) = upsert_part(message, part) {
            outcome.part_updated.push(part);
        }
    }
    outcome.message_updated = Some(json!({
        "type": "message.updated",
        "properties": { "info": message.info.clone(), "sessionID": session_id },
    }));
}

/// The durable commit for one step supersedes the live attempt. The parts the
/// committed content wrote already replaced their live rows in place (same
/// ids); every other live row is a part the commit did not produce and is
/// retracted here, so a step can never render two answers.
fn settle_live(
    state: &mut DshSessionState,
    session_id: &str,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    let turn = data.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let step = data.get("step").and_then(Value::as_i64).unwrap_or(0);
    let message_id = format!("dsh-{turn}-{step}");
    let emitted = match state.live.as_ref() {
        Some(live) if live.turn == turn && live.step == step => live.emitted.clone(),
        _ => return,
    };
    state.live = None;
    if emitted.is_empty() {
        return;
    }
    let committed: Vec<String> = state
        .messages
        .iter()
        .find(|message| message.id == message_id)
        .map(|message| {
            message
                .parts
                .iter()
                .filter_map(|part| part.get("id").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    for id in emitted {
        if !committed.contains(&id) {
            outcome.extra.push(removed_part(session_id, &id));
        }
    }
}

/// Folds one `assistant-stream` follow frame into the live attempt and returns
/// the opencode-shaped snapshots the store renders. The text travels as
/// full-text-so-far parts, the same shape every adapter sends, so the store's
/// compare-and-update path needs no delta form.
fn fold_assistant_stream(
    state: &mut DshSessionState,
    session_id: &str,
    frame: &Value,
) -> FoldOutcome {
    let mut outcome = FoldOutcome::new();
    let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
    let attempt = frame.get("attemptId").and_then(Value::as_str).unwrap_or("");
    if attempt.is_empty() {
        return outcome;
    }
    match kind {
        "start" => {
            // a second start (the reference client's rebaseline) discards the
            // rows of the attempt it replaces: two live answers must never
            // share a message row, and the replaced rows would never settle
            if state.live.is_some() {
                retract_live(state, session_id, &mut outcome);
            }
            let turn = frame.get("turn").and_then(Value::as_i64).unwrap_or(0);
            let step = frame.get("step").and_then(Value::as_i64).unwrap_or(0);
            state.live = Some(LiveAttempt {
                attempt_id: attempt.to_string(),
                turn,
                step,
                message_id: format!("dsh-{turn}-{step}"),
                ..LiveAttempt::default()
            });
        }
        "chunk" => {
            let index = frame.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            // a completed block is the last chance to show its text before a
            // quiet gap (a tool call, a commit): never wait out the cadence
            let block_end =
                frame.pointer("/chunk/type").and_then(Value::as_str) == Some("block-end");
            let mut announcement = None;
            let mut rebaseline = false;
            {
                let Some(live) = state.live.as_mut() else {
                    return outcome;
                };
                if !live.same_attempt(attempt) {
                    return outcome;
                }
                // a chunk index we cannot append (dsh indexes chunks densely
                // from zero, and `revision` moves with every chunk, so the
                // index is the one honest cursor) means the stream was
                // rebaselined under us: drop the presentation rather than
                // splice two histories into one answer
                if index != live.next_chunk {
                    rebaseline = true;
                } else {
                    live.next_chunk += 1;
                    let time = frame.get("time").and_then(Value::as_i64).unwrap_or(0);
                    if live.created_ms == 0 && time > 0 {
                        live.created_ms = time;
                    }
                    if !live.message_sent {
                        live.message_sent = true;
                        // role and stamp go first, exactly like the durable
                        // path: a text part for an unknown message would
                        // otherwise render with no role and no time
                        announcement = Some(json!({
                            "type": "message.updated",
                            "properties": {
                                "sessionID": session_id,
                                "info": {
                                    "id": live.message_id,
                                    "role": "assistant",
                                    "time": { "created": live.created_ms },
                                },
                            },
                        }));
                    }
                    if let Some(chunk) = frame.get("chunk") {
                        apply_stream_chunk(live, chunk);
                    }
                }
            }
            if rebaseline {
                retract_live(state, session_id, &mut outcome);
                return outcome;
            }
            if let Some(announcement) = announcement {
                outcome.message_updated = Some(announcement);
            }
            if block_end || state.live.as_ref().is_some_and(live_flush_due) {
                flush_live(state, session_id, &mut outcome, block_end);
            }
        }
        "end" => {
            let ends = state
                .live
                .as_ref()
                .is_some_and(|live| live.same_attempt(attempt));
            if !ends {
                return outcome;
            }
            let abandoned = frame.pointer("/outcome/kind").and_then(Value::as_str)
                == Some("abandoned")
                || frame.pointer("/outcome/eventType").and_then(Value::as_str)
                    == Some("assistant/attempt");
            // an abandoned attempt keeps its rows: the durable `assistant/attempt`
            // that follows writes the same text under the same ids, so removing
            // them here and letting the record put them back would blink the
            // answer. A turn that ends without that record retracts them.
            if !abandoned {
                // committed: the durable message already replaced these rows
                // (`settle_live` reconciled them); nothing is left to show
                state.live = None;
            }
        }
        _ => {}
    }
    outcome
}

/// Applies one model chunk to the live attempt: block starts assign the part
/// ordinal, deltas append, block ends take the authoritative text.
fn apply_stream_chunk(live: &mut LiveAttempt, chunk: &Value) {
    let kind = chunk.get("type").and_then(Value::as_str).unwrap_or("");
    let index = chunk.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    match kind {
        "block-start" => {
            let block_type = chunk.get("blockType").and_then(Value::as_str).unwrap_or("");
            let reasoning = match block_type {
                "text" => false,
                "reasoning" => true,
                // every other block kind is protocol or already owns a row
                // (`tool/call` fans the tool part out when the call commits)
                _ => return,
            };
            // the shared counter advances only for blocks that own a part:
            // `fold_assistant_message` numbers from the same rule, which is
            // what makes the live id equal the committed one
            if !live.blocks.contains_key(&index) {
                let ordinal = live.next_ordinal;
                live.next_ordinal += 1;
                live.blocks.insert(
                    index,
                    LiveBlock {
                        ordinal,
                        reasoning,
                        text: String::new(),
                        dirty: false,
                        sent_len: 0,
                    },
                );
            }
        }
        "text-delta" | "reasoning-delta" => {
            let text = chunk.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return;
            }
            let reasoning = kind == "reasoning-delta";
            if !live.blocks.contains_key(&index) {
                let ordinal = live.next_ordinal;
                live.blocks.insert(
                    index,
                    LiveBlock {
                        ordinal,
                        reasoning,
                        text: String::new(),
                        dirty: false,
                        sent_len: 0,
                    },
                );
                live.next_ordinal += 1;
            }
            if let Some(block) = live.blocks.get_mut(&index) {
                block.text.push_str(text);
                block.dirty = true;
            }
            live.pending_bytes += text.len();
        }
        "block-end" => {
            let block = chunk.get("block").cloned().unwrap_or(Value::Null);
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            if block_type == "tool-call" {
                // the assembled call is authoritative over the deltas, the same
                // way a completed text block is
                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() {
                    return;
                }
                let arguments = block
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                let tool = live.tools.entry(index).or_insert_with(|| LiveTool {
                    call_id: id.to_string(),
                    name: name.to_string(),
                    arguments: String::new(),
                    dirty: false,
                });
                if tool.arguments != arguments {
                    tool.arguments = arguments;
                    tool.dirty = true;
                }
                return;
            }
            let reasoning = match block_type {
                "text" => false,
                "reasoning" => true,
                _ => return,
            };
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            if !live.blocks.contains_key(&index) {
                let ordinal = live.next_ordinal;
                live.blocks.insert(
                    index,
                    LiveBlock {
                        ordinal,
                        reasoning,
                        text: String::new(),
                        dirty: false,
                        sent_len: 0,
                    },
                );
                live.next_ordinal += 1;
            }
            if let Some(block) = live.blocks.get_mut(&index)
                && block.text != text
            {
                // the completed block is authoritative over the deltas
                block.text = text.to_string();
                block.dirty = true;
            }
        }
        // the model is writing a tool call: the row appears while the arguments
        // are still arriving, so a long call shows its name before it commits
        "tool-call-delta" => {
            let id = chunk.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                return;
            }
            let name = chunk.get("name").and_then(Value::as_str);
            let arguments = chunk
                .get("argumentsDelta")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tool = live.tools.entry(index).or_insert_with(|| LiveTool {
                call_id: id.to_string(),
                name: name.unwrap_or("tool").to_string(),
                arguments: String::new(),
                dirty: false,
            });
            if let Some(name) = name {
                tool.name = name.to_string();
            }
            tool.arguments.push_str(arguments);
            tool.dirty = true;
            live.pending_bytes += arguments.len();
        }
        _ => {}
    }
}

/// Sends every dirty live part to the store. Text travels as an append unless
/// the block is forced (a completed block, a replay) or crossed a keyframe, in
/// which case the whole text goes and resynchronises the row. Called on the
/// flush cadence and on a block end, so the last delta before a quiet gap is
/// never held.
fn flush_live(
    state: &mut DshSessionState,
    session_id: &str,
    outcome: &mut FoldOutcome,
    force: bool,
) {
    let Some(live) = state.live.as_mut() else {
        return;
    };
    let pending = live.pending_bytes;
    live.pending_bytes = 0;
    live.last_flush = Some(Instant::now());
    let message_id = live.message_id.clone();
    // one list, ordered by block index: a tool row that started before the text
    // that follows it must not land after it in the transcript
    let mut parts: Vec<(usize, Value)> = Vec::new();
    let mut deltas: Vec<(usize, Value)> = Vec::new();
    for (index, block) in live.blocks.iter_mut() {
        if !block.dirty {
            continue;
        }
        block.dirty = false;
        let id = format!(
            "{message_id}-{}{}",
            if block.reasoning { "r" } else { "t" },
            block.ordinal
        );
        let kind = if block.reasoning { "reasoning" } else { "text" };
        let sent = block.sent_len.min(block.text.len());
        // the first frame of a part is always the whole text, and so is a
        // completed block (it is authoritative) and a block that outgrew its
        // window (it resynchronises the row)
        let whole = force || sent == 0 || block.text.len() - sent >= LIVE_KEYFRAME_BYTES;
        if whole {
            block.sent_len = block.text.len();
            parts.push((
                *index,
                json!({
                    "id": id,
                    "messageID": message_id,
                    "type": kind,
                    "text": block.text,
                }),
            ));
        } else if block.text.len() > sent {
            let tail = &block.text[sent..];
            block.sent_len = block.text.len();
            deltas.push((
                *index,
                json!({
                    "type": "message.part.delta",
                    "properties": {
                        "sessionID": session_id,
                        "part": {
                            "id": id,
                            "messageID": message_id,
                            "type": kind,
                            "delta": tail,
                            // the length after the append: a store whose row
                            // disagrees refuses the delta instead of splicing
                            // text the stream did not produce
                            "length": block.text.len(),
                        },
                    },
                }),
            ));
        }
    }
    for (index, tool) in live.tools.iter_mut() {
        if !tool.dirty {
            continue;
        }
        tool.dirty = false;
        // a partial argument string is not JSON yet: the row shows its name and
        // state, and the input lands as soon as the prefix parses
        let mut state_json = json!({ "status": "running" });
        if let Ok(input) = serde_json::from_str::<Value>(&tool.arguments) {
            state_json["input"] = input;
        }
        parts.push((
            *index,
            json!({
                "id": format!("tool-{}", tool.call_id),
                "messageID": message_id,
                "type": "tool",
                "tool": tool.name,
                "state": state_json,
            }),
        ));
    }
    parts.sort_by_key(|(index, _)| *index);
    deltas.sort_by_key(|(index, _)| *index);
    // one line per flush is the only way to see the stream's real cadence in a
    // log: a stalled answer is a run of flushes that carry nothing
    tracing::debug!(
        "[dsh] live flush {message_id}: {} snapshots, {} deltas, {pending} bytes, force={force}",
        parts.len(),
        deltas.len()
    );
    for (_, part) in parts {
        let id = part["id"].as_str().unwrap_or_default().to_string();
        if !live.emitted.iter().any(|sent| sent == &id) {
            live.emitted.push(id);
        }
        outcome.part_updated.push(part);
    }
    for (_, delta) in deltas {
        let id = delta
            .pointer("/properties/part/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !live.emitted.iter().any(|sent| sent == &id) {
            live.emitted.push(id);
        }
        outcome.part_delta.push(delta);
    }
}

fn step_message_id(data: &Value) -> String {
    let turn = data.get("turn").and_then(Value::as_i64).unwrap_or(0);
    let step = data.get("step").and_then(Value::as_i64).unwrap_or(0);
    format!("dsh-{turn}-{step}")
}

fn fold_tool_call(
    state: &mut DshSessionState,
    session_id: &str,
    seq: i64,
    time: i64,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    let message_id = step_message_id(data);
    let call_id = data.get("callId").and_then(Value::as_str).unwrap_or("");
    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
    if call_id.is_empty() {
        return;
    }
    let message = upsert_message(
        state,
        &message_id,
        "assistant",
        time,
        json!({ "id": message_id, "role": "assistant", "time": { "created": time } }),
    );
    let arguments = data.get("arguments").and_then(Value::as_str).unwrap_or("");
    let input = serde_json::from_str::<Value>(arguments).unwrap_or(Value::String(arguments.into()));
    let part = json!({
        "id": format!("tool-{call_id}"),
        "messageID": message_id,
        "type": "tool",
        "tool": name,
        // no title: the row labels itself from the call's input (command, file
        // path, query), the way opencode's server titles a part
        "state": { "status": "running", "input": input },
    });
    if let Some(part) = upsert_part(message, part) {
        outcome.part_updated.push(part);
    }
    let _ = (seq, session_id);
}

fn fold_tool_result(
    state: &mut DshSessionState,
    session_id: &str,
    seq: i64,
    time: i64,
    data: &Value,
    outcome: &mut FoldOutcome,
) {
    let message_value = data.get("message").cloned().unwrap_or(Value::Null);
    let call_id = message_value
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if call_id.is_empty() {
        return;
    }
    let part_id = format!("tool-{call_id}");
    let is_error = message_value
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let empty_blocks = Vec::new();
    let blocks = message_value
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&empty_blocks);
    let output: String = blocks
        .iter()
        .filter_map(|b| {
            (b.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| b.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let status = if is_error { "error" } else { "completed" };
    // find the owning message through the part table
    let owner = state
        .messages
        .iter()
        .position(|m| m.part_at.contains_key(&part_id))
        .or_else(|| {
            // a result with no folded call (e.g. snapshot window cut it): land
            // on the step's own message
            let id = step_message_id(data);
            state.messages.iter().position(|m| m.id == id)
        });
    let Some(index) = owner else { return };
    let message = &mut state.messages[index];
    let existing = message.part_at.get(&part_id).copied();
    let state_json = json!({
        "status": status,
        "output": output,
        "error": data.pointer("/error/reason").and_then(Value::as_str).unwrap_or(""),
        "metadata": data.get("meta").cloned().unwrap_or(Value::Null),
    });
    let part = match existing {
        Some(part_index) => {
            let part = &mut message.parts[part_index];
            if let Some(object) = part.get_mut("state").and_then(Value::as_object_mut) {
                for (key, value) in state_json.as_object().unwrap() {
                    object.insert(key.clone(), value.clone());
                }
            }
            part.clone()
        }
        None => {
            let part = json!({
                "id": part_id,
                "messageID": message.id,
                "type": "tool",
                "tool": "tool",
                "state": state_json,
            });
            message.parts.push(part.clone());
            message
                .part_at
                .insert(part_id.clone(), message.parts.len() - 1);
            part
        }
    };
    outcome.part_updated.push(part);
    let _ = (seq, session_id, time);
}

fn upsert_message<'a>(
    state: &'a mut DshSessionState,
    id: &str,
    role: &str,
    created_ms: i64,
    info: Value,
) -> &'a mut MessageAcc {
    let index = match state.messages.iter().position(|m| m.id == id) {
        Some(index) => index,
        None => {
            state.messages.push(MessageAcc {
                id: id.to_string(),
                role: role.to_string(),
                created_ms,
                info: Value::Null,
                parts: Vec::new(),
                part_at: HashMap::new(),
            });
            state.messages.len() - 1
        }
    };
    let message = &mut state.messages[index];
    if !info.is_null() {
        message.info = info;
    }
    message.created_ms = created_ms;
    message
}

/// Inserts or replaces a part by id; returns the part to emit, or None when
/// the stored copy is byte-identical.
fn upsert_part(message: &mut MessageAcc, part: Value) -> Option<Value> {
    let id = part.get("id").and_then(Value::as_str)?.to_string();
    match message.part_at.get(&id).copied() {
        Some(index) => {
            if message.parts[index] == part {
                return None;
            }
            message.parts[index] = part.clone();
            Some(part)
        }
        None => {
            message.parts.push(part.clone());
            message.part_at.insert(id, message.parts.len() - 1);
            Some(part)
        }
    }
}

fn status_event(session_id: &str, status: &str) -> Value {
    // opencode's own shape: `status` is an object with a `type`, the same one
    // a v2 stream publishes, so the store reads one form from either adapter
    json!({
        "type": "session.status",
        "properties": { "sessionID": session_id, "status": { "type": status } },
    })
}

// ---- $events frames --------------------------------------------------------

/// Handles one `$events` downlink frame (ready/emit/waterfall/cancel) and
/// returns opencode-shaped events for the store.
pub fn fold_remote_event(frame: &Value) -> Vec<Value> {
    let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "ready" => Vec::new(), // clientId is consumed by the pump directly
        "emit" => fold_emit(frame),
        "waterfall" => fold_waterfall(frame),
        "cancel" => {
            let event_id = frame.get("eventId").and_then(Value::as_str).unwrap_or("");
            vec![
                json!({ "type": "permission.v2.replied", "properties": { "id": event_id } }),
                json!({ "type": "question.rejected", "properties": { "id": event_id } }),
            ]
        }
        _ => Vec::new(),
    }
}

fn fold_emit(frame: &Value) -> Vec<Value> {
    let event = frame.get("event").and_then(Value::as_str).unwrap_or("");
    let args = frame
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    match event {
        // args: [sessionId, running] — idle must arrive as session.idle so
        // queues drain and turn notes land
        "api-session/status" => {
            let Some(session) = args.first().and_then(Value::as_str) else {
                return Vec::new();
            };
            let running = args.get(1).and_then(Value::as_bool).unwrap_or(false);
            if running {
                vec![json!({
                    "type": "session.status",
                    "properties": { "sessionID": session, "status": { "type": "busy" } },
                })]
            } else {
                vec![json!({
                    "type": "session.idle",
                    "properties": { "sessionID": session },
                })]
            }
        }
        // args: [summary] — a session became visible, or its Agent was
        // created or disposed. `session/list` is the only other source of a
        // child's parent and running flag, and a child that starts and
        // finishes inside one parent turn never waits for a list.
        "api-session/added" => {
            let Some(summary) = args.first() else {
                return Vec::new();
            };
            let Some(session) = summary.get("sessionId").and_then(Value::as_str) else {
                return Vec::new();
            };
            let mut info = json!({ "id": session });
            if let Some(parent) = summary.get("parentSessionId").and_then(Value::as_str) {
                info["parentID"] = json!(parent);
            }
            if summary.get("origin").and_then(Value::as_str) == Some("subagent") {
                info["origin"] = json!("subagent");
            }
            let running = summary
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut events = vec![json!({
                "type": "session.updated",
                "properties": { "info": info },
            })];
            // the row's own running flag: a status emit may already have
            // carried the same fact, and the store de-duplicates a no-op
            events.push(if running {
                json!({
                    "type": "session.status",
                    "properties": { "sessionID": session, "status": { "type": "busy" } },
                })
            } else {
                json!({
                    "type": "session.idle",
                    "properties": { "sessionID": session },
                })
            });
            events
        }
        // args: [sessionId] — the session left the live registry. Its row goes;
        // a running turn ends with it.
        "api-session/removed" => {
            let Some(session) = args.first().and_then(Value::as_str) else {
                return Vec::new();
            };
            vec![json!({
                "type": "session.deleted",
                "properties": { "sessionID": session },
            })]
        }
        // args: [sessionId, message]
        "api-session/error" => {
            let Some(session) = args.first().and_then(Value::as_str) else {
                return Vec::new();
            };
            let message = args
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or("the agent failed");
            vec![json!({
                "type": "session.error",
                "properties": { "sessionID": session, "error": { "name": "error", "message": message } },
            })]
        }
        _ => Vec::new(),
    }
}

fn fold_waterfall(frame: &Value) -> Vec<Value> {
    let event = frame.get("event").and_then(Value::as_str).unwrap_or("");
    let event_id = frame.get("eventId").and_then(Value::as_str).unwrap_or("");
    let agent = frame
        .get("agentId")
        .and_then(Value::as_str)
        .or_else(|| frame.pointer("/request/agent/id").and_then(Value::as_str))
        .unwrap_or("");
    if event_id.is_empty() || agent.is_empty() {
        return Vec::new();
    }
    match event {
        "approval/request" => {
            vec![json!({
                "type": "permission.v2.asked",
                "properties": {
                    "id": event_id,
                    "sessionID": agent,
                    "action": frame.pointer("/request/toolName").and_then(Value::as_str).unwrap_or("permission"),
                    "resources": [
                        frame.pointer("/request/displayReason/en").and_then(Value::as_str)
                            .or_else(|| frame.pointer("/request/reason").and_then(Value::as_str))
                            .unwrap_or(""),
                    ],
                },
            })]
        }
        "user-questions/request" => {
            let questions = frame
                .pointer("/request/questions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let prompts: Vec<QuestionPromptInfo> = questions
                .iter()
                .map(|q| QuestionPromptInfo {
                    id: q.get("id").and_then(Value::as_str).unwrap_or("").into(),
                    question: q
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    header: q.get("header").and_then(Value::as_str).unwrap_or("").into(),
                    multiple: q
                        .get("multiSelect")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    options: q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|options| {
                            options
                                .iter()
                                .map(|o| QuestionOptionInfo {
                                    label: o
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .into(),
                                    description: o
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .into(),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect();
            // remember the payload so the reply can map answers back to ids
            frame_insert_question(event_id, prompts);
            vec![json!({
                "type": "question.asked",
                "properties": {
                    "id": event_id,
                    "sessionID": agent,
                    "questions": frame
                        .pointer("/request/questions")
                        .cloned()
                        .unwrap_or(Value::Null),
                },
            })]
        }
        _ => Vec::new(),
    }
}

// The question payload stash lives on the handle; a process-global side table
// keeps fold_remote_event pure-ish (single dsh server per app).
static STASHED_QUESTIONS: Mutex<Option<HashMap<String, Vec<QuestionPromptInfo>>>> =
    Mutex::new(None);

fn frame_insert_question(event_id: &str, prompts: Vec<QuestionPromptInfo>) {
    let mut stash = STASHED_QUESTIONS.lock().expect("dsh question stash");
    stash
        .get_or_insert_with(HashMap::new)
        .insert(event_id.to_string(), prompts);
}

/// Pops stashed question payloads for reply mapping (called by the pump when
/// it mints the handle's pending_questions from a waterfall).
pub fn take_stashed_questions(event_id: &str) -> Option<Vec<QuestionPromptInfo>> {
    let mut stash = STASHED_QUESTIONS.lock().expect("dsh question stash");
    stash.as_mut().and_then(|m| m.remove(event_id))
}

// ---- the WS pump -----------------------------------------------------------

/// Runs the mux connection for the lifetime of the dsh server: connect,
/// multiplex $events + one follow per followed session, translate frames into
/// UiEvents. Mirrors the opencode SSE pump's reconnect ladder exactly.
/// `outbound` is the receiver half of the channel the handle writes stream
/// open/cancel frames to.
pub async fn run_pump(
    handle: DshHandle,
    ws_key: String,
    event_tx: async_channel::Sender<UiEvent>,
    stop: async_channel::Receiver<()>,
    outbound: async_channel::Receiver<String>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let token = handle.inner.token.clone();
    let was_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut attempts = 0u32;
    let mut delay = crate::oc::RECONNECT_INITIAL;

    loop {
        // 1) cookie (fresh per generation — the old one died with the WS)
        let cookie = match connect_with_token(handle.base_url(), &token).await {
            Ok(cookie) => cookie,
            Err(err) => {
                tracing::warn!("[{ws_key}] dsh connect failed: {err:#}");
                tokio::select! {
                    _ = stop.recv() => return,
                    _ = tokio::time::sleep(delay) => {},
                }
                delay = (delay * 2).min(crate::oc::RECONNECT_MAX);
                continue;
            }
        };
        handle.set_cookie(cookie.clone());

        // 2) websocket — the builder fills the handshake headers; the
        // pre-built http::Request path adds nothing (no sec-websocket-key)
        let uri: tokio_tungstenite::tungstenite::http::Uri =
            format!("{}/api/remote.mux", handle.base_url())
                .replace("http", "ws")
                .parse()
                .expect("ws uri");
        let request = tokio_tungstenite::tungstenite::client::ClientRequestBuilder::new(uri)
            .with_header("cookie", cookie.clone());
        let connected = tokio::select! {
            _ = stop.recv() => return,
            result = tokio_tungstenite::connect_async(request) => result.map(|(socket, _)| socket),
        };
        let socket = match connected {
            Ok(socket) => socket,
            Err(err) => {
                tracing::warn!("[{ws_key}] dsh websocket failed: {err}");
                if !reconnect_pace(
                    &stop,
                    &mut attempts,
                    &mut delay,
                    &was_connected,
                    &event_tx,
                    &ws_key,
                )
                .await
                {
                    return;
                }
                continue;
            }
        };
        tracing::info!("[{ws_key}] dsh event stream connected");
        attempts = 0;
        delay = crate::oc::RECONNECT_INITIAL;
        was_connected.store(true, std::sync::atomic::Ordering::Release);
        let _ = event_tx
            .send(UiEvent::StreamStatus {
                ws_key: ws_key.clone(),
                status: StreamStatus::Connected,
            })
            .await;
        // the store's connect note keys off this event; scoped announce keeps
        // it inside dsh tiles (opencode's own server.connected must not land here)
        let _ = event_tx
            .send(UiEvent::Event {
                ws_key: ws_key.clone(),
                event: serde_json::json!({ "type": "server.connected" }),
            })
            .await;

        // 3) Open the streams this generation needs straight on this socket:
        // the pump is the only reader of the bounded outbound channel, so
        // queueing its own reopen frames there would deadlock once the
        // generation needs more frames than the channel holds (audit B5).
        while outbound.try_recv().is_ok() {}
        let session_ids = handle.reconnect_sessions();
        let (mut sink, mut stream) = socket.split();
        let started = std::time::Instant::now();
        let mut opened = true;
        let frames = std::iter::once(json!({
            "type": "open", "streamId": "events", "endpoint": "$events", "payload": { "args": {} },
        }))
        .chain(std::iter::once(json!({
            "type": "open",
            "streamId": WORKSPACE_STREAM,
            "endpoint": "workspace/follow",
            "payload": { "args": {} },
        })))
        .chain(session_ids.iter().map(|id| {
            follow_frame(
                id,
                handle.follow_address(id),
                None,
                handle.assistant_stream(),
            )
        }));
        for frame in frames {
            if sink
                .send(Message::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                opened = false;
                break;
            }
        }
        if opened {
            loop {
                tokio::select! {
                _ = stop.recv() => return,
                frame = outbound.recv() => {
                    match frame {
                        Ok(frame) => {
                            if sink.send(Message::Text(frame.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                incoming = stream.next() => {
                    let message = match incoming {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = sink.send(Message::Pong(payload)).await;
                            continue;
                        }
                        Some(Ok(_)) => continue,
                        Some(Err(err)) => {
                            tracing::warn!("[{ws_key}] dsh event stream dropped: {err}");
                            break;
                        }
                        None => {
                            tracing::info!("[{ws_key}] dsh event stream ended");
                            break;
                        }
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&message) else { continue };
                    dispatch_frame(&handle, &ws_key, &event_tx, &frame);
                }
                }
            }
        }
        let _ = sink.close().await;
        if started.elapsed() >= crate::oc::RECONNECT_RESET_AFTER {
            attempts = 0;
            delay = crate::oc::RECONNECT_INITIAL;
        }
        // Past the ladder's patience the status says `Failed` and the retry
        // interval stays at the maximum — but the pump keeps trying, so a
        // server that comes back is picked up instead of staying dead. The
        // reported attempt is capped, so the number stops climbing while the
        // retries continue.
        attempts = attempts.saturating_add(1);
        let down = attempts >= crate::oc::RECONNECT_MAX_ATTEMPTS;
        if down && attempts == crate::oc::RECONNECT_MAX_ATTEMPTS {
            tracing::warn!(
                "[{ws_key}] dsh event stream down for {} attempts; retrying at the maximum backoff",
                crate::oc::RECONNECT_MAX_ATTEMPTS
            );
        }
        // a failed attach that never connected still reports, so a pump that
        // could not reach the server once is not silent
        if down || was_connected.swap(false, std::sync::atomic::Ordering::AcqRel) {
            let status = if down {
                StreamStatus::Failed
            } else {
                StreamStatus::Reconnecting {
                    attempt: attempts.min(crate::oc::RECONNECT_MAX_ATTEMPTS),
                }
            };
            let _ = event_tx
                .send(UiEvent::StreamStatus {
                    ws_key: ws_key.clone(),
                    status,
                })
                .await;
        }
        tokio::select! {
            _ = stop.recv() => return,
            _ = tokio::time::sleep(delay) => {},
        }
        delay = (delay * 2).min(crate::oc::RECONNECT_MAX);
    }
}

async fn reconnect_pace(
    stop: &async_channel::Receiver<()>,
    attempts: &mut u32,
    delay: &mut Duration,
    was_connected: &Arc<std::sync::atomic::AtomicBool>,
    event_tx: &async_channel::Sender<UiEvent>,
    ws_key: &str,
) -> bool {
    // true = keep retrying (the caller loops), false = the pump was asked to
    // stop. Past the ladder's patience the status is `Failed`, but the pump
    // KEEPS RETRYING at the maximum backoff: a server that restarts an hour
    // later must reattach, and giving up left the app "connected" with a dead
    // stream forever. The reported attempt is capped so the number stops
    // climbing while the retries continue.
    *attempts = attempts.saturating_add(1);
    let reported = (*attempts).min(crate::oc::RECONNECT_MAX_ATTEMPTS);
    let down = *attempts >= crate::oc::RECONNECT_MAX_ATTEMPTS;
    let status = if down {
        StreamStatus::Failed
    } else {
        StreamStatus::Reconnecting { attempt: reported }
    };
    // a failed attach that never connected still reports, so a pump that could
    // not reach the server once is not silent
    let should_report = down || was_connected.swap(false, std::sync::atomic::Ordering::AcqRel);
    if should_report {
        let _ = event_tx
            .send(UiEvent::StreamStatus {
                ws_key: ws_key.to_string(),
                status,
            })
            .await;
    }
    tokio::select! {
        _ = stop.recv() => return false,
        _ = tokio::time::sleep(*delay) => {},
    }
    *delay = (*delay * 2).min(crate::oc::RECONNECT_MAX);
    true
}

/// Guards the store from a second error card for one backend failure: both
/// the `$events` emit and the durable `turn/end` reason carry it.
fn error_is_duplicate(handle: &DshHandle, event: &Value) -> bool {
    if event.get("type").and_then(Value::as_str) != Some("session.error") {
        return false;
    }
    let session = event
        .pointer("/properties/sessionID")
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = event
        .pointer("/properties/error/message")
        .and_then(Value::as_str)
        .unwrap_or("");
    !handle.error_seen(session, message)
}

/// Routes one mux frame: follow items fold into session state (and emit
/// opencode events), $events items handle remote notifications and waterfalls.
fn dispatch_frame(
    handle: &DshHandle,
    ws_key: &str,
    event_tx: &async_channel::Sender<UiEvent>,
    frame: &Value,
) {
    let stream_id = frame
        .get("streamId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let frame_type = frame.get("type").and_then(Value::as_str).unwrap_or("");
    if frame_type == "error" {
        let code = frame
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let message = frame
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("");
        tracing::warn!("[{ws_key}] dsh stream {stream_id} error: {code} {message}");
        if let Some(session_id) = stream_id.strip_prefix("follow-") {
            handle.note_follow_error(session_id, code);
            // An older dsh predates the `assistantStream` opt-in and refuses
            // the whole follow for it. A chat must never go dark over a nicer
            // stream: drop the opt-in and reopen on durable events alone.
            if handle.assistant_stream() && refuses_follow_shape(code, message) {
                handle.disable_assistant_stream();
                tracing::warn!(
                    "[{ws_key}] dsh refused the live assistant stream; reopening without it: {code}"
                );
                handle
                    .inner
                    .follow_errors
                    .lock()
                    .expect("dsh follow errors")
                    .remove(session_id);
                let _ = handle
                    .inner
                    .ws_tx
                    .try_send(json!({ "type": "cancel", "streamId": stream_id }).to_string());
                let open = follow_frame(session_id, handle.follow_address(session_id), None, false);
                let _ = handle.inner.ws_tx.try_send(open.to_string());
            }
        }
        return;
    }
    if frame_type != "item" {
        return;
    }
    let Some(value) = frame.get("value") else {
        return;
    };

    // the archive set: `session/list` keeps naming archived chats, so the
    // registry's own baseline is what keeps a deleted chat deleted
    if stream_id == WORKSPACE_STREAM {
        if let Some(ids) = value
            .pointer("/value/archivedSessionIds")
            .and_then(Value::as_array)
        {
            let ids: Vec<String> = ids
                .iter()
                .filter_map(|id| id.as_str().map(String::from))
                .collect();
            tracing::debug!("[{ws_key}] dsh archive baseline: {} ids", ids.len());
            handle.note_archived(&ids);
        }
        // the baseline is the whole answer; later `replace` frames keep it
        // current, and both carry the same field
        handle.mark_archived_seeded();
        return;
    }

    if stream_id == "events" {
        if value.get("type").and_then(Value::as_str) == Some("ready") {
            if let Some(client_id) = value.get("clientId").and_then(Value::as_str) {
                handle.set_client_id(client_id);
            }
            tracing::debug!("[{ws_key}] dsh $events ready");
            return;
        }
        for event in fold_remote_event(value) {
            if error_is_duplicate(handle, &event) {
                continue;
            }
            let _ = event_tx.send_blocking(UiEvent::Event {
                ws_key: ws_key.to_string(),
                event,
            });
        }
        // question waterfalls: fold stashed the payload for reply mapping;
        // move it onto the handle where answer_question reads it
        if value.get("type").and_then(Value::as_str) == Some("waterfall")
            && value.get("event").and_then(Value::as_str) == Some("user-questions/request")
            && let Some(event_id) = value.get("eventId").and_then(Value::as_str)
            && let Some(prompts) = take_stashed_questions(event_id)
        {
            handle
                .inner
                .pending_questions
                .lock()
                .expect("dsh questions")
                .insert(event_id.to_string(), prompts);
        }
        return;
    }

    let Some(session_id) = stream_id.strip_prefix("follow-") else {
        return;
    };
    let follow_kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    match follow_kind {
        "snapshot" => {
            let repair = {
                let mut sessions = handle.inner.sessions.lock().expect("dsh sessions");
                // a forgotten session's late snapshot must not recreate its state
                let Some(state) = sessions.get_mut(session_id) else {
                    return;
                };
                absorb_snapshot(state, value)
            };
            // an attempt the store has not drawn yet announces its row first:
            // text for an unknown message would render with no role and no time
            if let Some(message) = repair.message {
                let _ = event_tx.send_blocking(UiEvent::Event {
                    ws_key: ws_key.to_string(),
                    event: message,
                });
            }
            // live rows the rebuilt window now carries take its text; the rest
            // belong to an attempt that settled while we were disconnected
            for part in repair.replace {
                let _ = event_tx.send_blocking(UiEvent::Event {
                    ws_key: ws_key.to_string(),
                    event: json!({
                        "type": "message.part.updated",
                        "properties": { "part": part, "sessionID": session_id },
                    }),
                });
            }
            for part_id in repair.retract {
                let _ = event_tx.send_blocking(UiEvent::Event {
                    ws_key: ws_key.to_string(),
                    event: removed_part(session_id, &part_id),
                });
            }
            // the resumed attempt's text so far, after the retraction so a
            // reused part id is not deleted from under the new text
            for part in repair.live {
                let _ = event_tx.send_blocking(UiEvent::Event {
                    ws_key: ws_key.to_string(),
                    event: json!({
                        "type": "message.part.updated",
                        "properties": { "part": part, "sessionID": session_id },
                    }),
                });
            }
        }
        "event" => {
            let event = value.get("event").cloned().unwrap_or(Value::Null);
            if event.is_null() {
                return;
            }
            let outcome = {
                let mut sessions = handle.inner.sessions.lock().expect("dsh sessions");
                // a deleted chat's follow stream may still deliver a frame
                let Some(state) = sessions.get_mut(session_id) else {
                    return;
                };
                fold_event(state, session_id, &event)
            };
            send_fold(handle, ws_key, event_tx, session_id, outcome);
        }
        // dsh's live presentation of one model attempt: dense deltas that the
        // durable `assistant/message` will supersede on commit. Rendering them
        // is what makes a reply stream instead of landing all at once.
        "assistant-stream" => {
            let Some(frame) = value.get("frame") else {
                return;
            };
            let outcome = {
                let mut sessions = handle.inner.sessions.lock().expect("dsh sessions");
                let Some(state) = sessions.get_mut(session_id) else {
                    return;
                };
                fold_assistant_stream(state, session_id, frame)
            };
            send_fold(handle, ws_key, event_tx, session_id, outcome);
        }
        _ => {}
    }
}

/// Sends one fold's opencode-shaped frames to the store. The message info goes
/// first (like opencode's live order): a text part arriving before its role is
/// known would render a user echo as assistant text. The part frames carry the
/// session id because the store routes by it — the shared dsh server's stream
/// key ("dsh") never equals a session's workspace folder.
fn send_fold(
    handle: &DshHandle,
    ws_key: &str,
    event_tx: &async_channel::Sender<UiEvent>,
    session_id: &str,
    outcome: FoldOutcome,
) {
    if let Some(event) = outcome.message_updated {
        let _ = event_tx.send_blocking(UiEvent::Event {
            ws_key: ws_key.to_string(),
            event,
        });
    }
    for part in outcome.part_updated {
        let _ = event_tx.send_blocking(UiEvent::Event {
            ws_key: ws_key.to_string(),
            event: json!({
                "type": "message.part.updated",
                "properties": { "part": part, "sessionID": session_id },
            }),
        });
    }
    for delta in outcome.part_delta {
        let _ = event_tx.send_blocking(UiEvent::Event {
            ws_key: ws_key.to_string(),
            event: delta,
        });
    }
    for extra in outcome.extra {
        if error_is_duplicate(handle, &extra) {
            continue;
        }
        let _ = event_tx.send_blocking(UiEvent::Event {
            ws_key: ws_key.to_string(),
            event: extra,
        });
    }
}

/// Whether a follow error looks like the server refusing the request shape
/// itself (an older dsh that predates `assistantStream`) rather than a normal
/// session failure.
///
/// The gate is two-sided on purpose. A shape word alone ("invalid") also
/// appears in session errors that have nothing to do with the opt-in, and
/// turning the live stream off for one of those would cost the nicer stream for
/// the rest of the process; so the refusal must also name what it rejected —
/// the field we added, the endpoint, or the request body itself.
fn refuses_follow_shape(code: &str, message: &str) -> bool {
    let haystack = format!("{code} {message}").to_ascii_lowercase();
    let shape = [
        "invalid",
        "schema",
        "codec",
        "unrecognized",
        "unknown field",
        "unknown key",
        "additional propert",
        "not allowed",
        "unexpected",
        "must not",
    ]
    .iter()
    .any(|needle| haystack.contains(needle));
    let names_what_it_refused = [
        "assistantstream",
        "session/follow",
        "request",
        "body",
        "argument",
    ]
    .iter()
    .any(|needle| haystack.contains(needle));
    shape && names_what_it_refused
}

// ---- tests ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_event(event_type: &str, seq: i64, data: Value) -> Value {
        json!({ "type": event_type, "seq": seq, "time": 1793271000000i64 + seq, "data": data })
    }

    #[test]
    fn token_from_line_extracts_urlsafe_token() {
        let line =
            "dsh web: http://127.0.0.1:39871/?token=0gdgPb7dID15XjFBuBiGF_F6nR9eTeYnmEuJMxbawJs";
        assert_eq!(
            token_from_line(line),
            Some("0gdgPb7dID15XjFBuBiGF_F6nR9eTeYnmEuJMxbawJs")
        );
        assert_eq!(token_from_line("no token here"), None);
        assert_eq!(token_from_line("token="), None);
    }

    #[test]
    fn a_question_answer_uses_the_callers_question_id() {
        let question = QuestionPromptInfo {
            id: "caller-question-7".into(),
            question: "Which directory should I inspect?".into(),
            header: "Directory".into(),
            multiple: false,
            options: vec![QuestionOptionInfo {
                label: "docs".into(),
                description: String::new(),
            }],
        };
        assert_eq!(question_key(&question), "caller-question-7");

        // a malformed request with no id still correlates on its text
        let fallback = QuestionPromptInfo {
            id: String::new(),
            question: "Pick one".into(),
            header: String::new(),
            multiple: false,
            options: Vec::new(),
        };
        assert_eq!(question_key(&fallback), "Pick one");
    }

    #[test]
    fn folds_a_full_turn_into_opencode_shapes() {
        let mut state = DshSessionState::default();
        let sid = "session-1";

        // human prompt (injected contexts must be ignored)
        let prompt = fold_event(
            &mut state,
            sid,
            &wire_event(
                "user/message",
                8,
                json!({
                    "id": "msg-8",
                    "role": "user",
                    "content": [ { "type": "text", "text": "Say ready" } ],
                    "source": { "kind": "user" },
                }),
            ),
        );
        assert!(prompt.message_updated.is_some());
        assert_eq!(prompt.part_updated.len(), 1);
        let noise = fold_event(
            &mut state,
            sid,
            &wire_event(
                "user/message",
                9,
                json!({
                    "id": "msg-9",
                    "role": "user",
                    "content": [ { "type": "text", "text": "runtime context" } ],
                    "source": { "kind": "runtime-context" },
                }),
            ),
        );
        assert!(noise.message_updated.is_none());

        // tool call → running tool part on the step's virtual message
        let call = fold_event(
            &mut state,
            sid,
            &wire_event(
                "tool/call",
                10,
                json!({
                    "turn": 1, "step": 1, "callId": "call-1", "name": "write",
                    "arguments": "{\"path\":\"notes.txt\",\"content\":\"probe\"}",
                }),
            ),
        );
        let part = call.part_updated[0].clone();
        assert_eq!(part.pointer("/state/status"), Some(&json!("running")));
        assert_eq!(part.pointer("/state/input/path"), Some(&json!("notes.txt")));
        // no title stamped from the tool name: the row titles itself from input
        assert_eq!(part.pointer("/state/title"), None);

        // assistant message of the same step lands on the same message id
        let assistant = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/message",
                11,
                json!({
                    "turn": 1, "step": 1,
                    "message": {
                        "id": "msg-a", "role": "assistant",
                        "content": [
                            { "type": "reasoning", "text": "thinking" },
                            { "type": "text", "text": "ready" },
                            { "type": "tool-call", "id": "call-1", "name": "write", "arguments": "{}" },
                        ],
                        "source": {
                            "kind": "model", "provider": "zai", "model": "glm-5.3-flash",
                            "variant": "high",
                        },
                    },
                    "usage": { "inputTokens": 10, "outputTokens": 2, "cacheReadTokens": 5 },
                }),
            ),
        );
        let info = assistant
            .message_updated
            .as_ref()
            .unwrap()
            .pointer("/properties/info")
            .cloned()
            .unwrap();
        assert_eq!(info.get("providerID"), Some(&json!("zai")));
        assert_eq!(info.get("modelID"), Some(&json!("glm-5.3-flash")));
        assert_eq!(
            info.get("variant"),
            Some(&json!("high")),
            "the effort tier rides the message info when the source names it",
        );
        assert_eq!(info.pointer("/tokens/cache/read"), Some(&json!(5)));
        // tool-call blocks must not duplicate the event-driven tool part
        assert_eq!(assistant.part_updated.len(), 2); // reasoning + text only

        // result completes the same part
        let result = fold_event(
            &mut state,
            sid,
            &wire_event(
                "tool/result",
                12,
                json!({
                    "turn": 1, "step": 1,
                    "message": {
                        "id": "msg-tr", "role": "tool", "toolCallId": "call-1", "isError": false,
                        "content": [ { "type": "text", "text": "wrote 1 file" } ],
                    },
                }),
            ),
        );
        let part = result.part_updated[0].clone();
        assert_eq!(part.pointer("/state/status"), Some(&json!("completed")));
        assert_eq!(part.pointer("/state/output"), Some(&json!("wrote 1 file")));

        // turn lifecycle
        let start = fold_event(
            &mut state,
            sid,
            &wire_event("turn/start", 13, json!({ "turn": 1 })),
        );
        assert_eq!(start.extra[0].get("type"), Some(&json!("session.status")));
        assert!(!state.turn_done, "a started turn is not complete yet");
        let end = fold_event(
            &mut state,
            sid,
            &wire_event(
                "turn/end",
                14,
                json!({ "turn": 1, "reason": { "kind": "completed" } }),
            ),
        );
        assert_eq!(end.extra[0].get("type"), Some(&json!("session.idle")));
        assert!(state.turn_done, "turn/end is the backend completion marker");
        assert!(end.extra.len() == 1); // no error event on success

        // stored transcript: one user + one assistant message, three parts
        assert_eq!(state.messages.len(), 2);
        let assistant_message = state.messages.iter().find(|m| m.id == "dsh-1-1").unwrap();
        assert_eq!(assistant_message.parts.len(), 3); // reasoning, text, tool
    }

    #[test]
    fn turn_end_error_maps_to_session_error() {
        let mut state = DshSessionState::default();
        let outcome = fold_event(
            &mut state,
            "s",
            &wire_event(
                "turn/end",
                18,
                json!({
                    "turn": 1,
                    "reason": { "kind": "error", "error": { "message": "Insufficient Balance", "code": "ACCOUNT_QUOTA", "status": 402 } },
                }),
            ),
        );
        assert_eq!(outcome.extra[0].get("type"), Some(&json!("session.idle")));
        assert_eq!(outcome.extra[1].get("type"), Some(&json!("session.error")));
        assert_eq!(
            outcome.extra[1].pointer("/properties/error/message"),
            Some(&json!("Insufficient Balance"))
        );
    }

    #[test]
    fn a_session_title_reaches_the_tile_as_session_info() {
        let mut state = DshSessionState::default();
        let outcome = fold_event(
            &mut state,
            "session-1",
            &wire_event(
                "session/title",
                3,
                json!({ "title": "Fix the chat bubble" }),
            ),
        );
        assert_eq!(state.title.as_deref(), Some("Fix the chat bubble"));
        assert_eq!(outcome.extra.len(), 1);
        assert_eq!(
            outcome.extra[0].get("type"),
            Some(&json!("session.updated"))
        );
        assert_eq!(
            outcome.extra[0].pointer("/properties/info/id"),
            Some(&json!("session-1"))
        );
        assert_eq!(
            outcome.extra[0].pointer("/properties/info/title"),
            Some(&json!("Fix the chat bubble"))
        );
    }

    #[test]
    fn titles_read_from_a_list_row_and_a_snapshot() {
        // session/list flattens the projection to a plain string
        let listed = json!({ "projections": { "values": { "title": "A listed chat" } } });
        assert_eq!(projection_title(&listed), Some("A listed chat"));
        // a follow snapshot carries the projection object instead
        let snapshot = json!({ "projections": { "values": {
            "title": { "title": "A snapshot chat", "messageSeqs": [], "source": { "kind": "user" } }
        } } });
        assert_eq!(projection_title(&snapshot), Some("A snapshot chat"));
        assert_eq!(
            projection_title(&json!({ "projections": { "values": { "title": null } } })),
            None
        );
    }

    /// `models/catalog` lists no context window, so a dsh chat's readout
    /// used to collapse to a bare token count. The follow snapshot's
    /// `contextPressure` names the window and the routed model; both must be
    /// kept, and a window of 0 must never be reported as a real one.
    #[test]
    fn a_snapshot_teaches_the_context_window_and_its_model() {
        let snapshot = |window: Value| {
            json!({
                "type": "snapshot",
                "projections": { "values": {
                    "contextPressure": { "pressureTokens": 81_837, "contextWindow": window },
                    "modelSelection": { "lastUsed": {
                        "provider": "commandcode",
                        "model": "deepseek/deepseek-v4.1-flash",
                        "reasoningEffort": "max",
                    } },
                } },
                "records": [],
            })
        };
        let mut state = DshSessionState::default();
        absorb_snapshot(&mut state, &snapshot(json!(1_000_000)));
        assert_eq!(state.context_window, Some(1_000_000));
        assert_eq!(state.pressure_tokens, Some(81_837));
        assert_eq!(
            state.routed_model.as_deref(),
            Some("commandcode/deepseek/deepseek-v4.1-flash")
        );

        // a zero window is "unknown", never a division by zero and never a
        // readout that claims the whole window is used
        let mut zero = DshSessionState::default();
        absorb_snapshot(&mut zero, &snapshot(json!(0)));
        assert_eq!(zero.context_window, None);

        // a snapshot with no contextPressure at all leaves both unset
        let mut missing = DshSessionState::default();
        absorb_snapshot(
            &mut missing,
            &json!({ "projections": { "values": {} }, "records": [] }),
        );
        assert_eq!(missing.context_window, None);
        assert_eq!(missing.routed_model, None);
    }

    /// A follow answers one opening window and reports `hasMore`; the cursor
    /// that re-reads the whole log with `session/page` is the window's NEWEST
    /// sequence (that call answers "everything up to here"). Using the oldest
    /// sequence asked for the few records before the window and left a long
    /// chat truncated, which is exactly the bug this guards.
    #[test]
    fn a_truncated_window_names_the_cursor_that_reloads_the_whole_log() {
        let snapshot = |seqs: &[i64], has_more: bool| {
            json!({
                "type": "snapshot",
                "hasMore": has_more,
                "records": seqs
                    .iter()
                    .map(|seq| json!({ "event": { "type": "step/start", "seq": seq, "data": {} } }))
                    .collect::<Vec<_>>(),
            })
        };

        let mut truncated = DshSessionState::default();
        absorb_snapshot(&mut truncated, &snapshot(&[409, 410, 494], true));
        assert!(truncated.has_more);
        assert_eq!(truncated.newest_seq, Some(494), "page from the newest seq");

        // a complete window needs no page at all
        let mut whole = DshSessionState::default();
        absorb_snapshot(&mut whole, &snapshot(&[0, 1, 494], false));
        assert!(!whole.has_more);

        // an empty window names no cursor, so nothing asks for a page
        let mut empty = DshSessionState::default();
        absorb_snapshot(&mut empty, &snapshot(&[], true));
        assert_eq!(empty.newest_seq, None);
    }

    /// `api-session/added` is the live source of a child's parent and running
    /// state: a subagent created and finished inside one parent turn never
    /// waits for a list refresh to be seen.
    #[test]
    fn an_added_session_summary_carries_parent_origin_and_running() {
        let events = fold_remote_event(&json!({
            "type": "emit",
            "event": "api-session/added",
            "args": [{
                "sessionId": "child-1",
                "parentSessionId": "session-root",
                "origin": "subagent",
                "running": true,
                "blank": false,
                "updatedAt": 5,
                "agentAvailable": true,
            }],
        }));
        assert_eq!(events.len(), 2, "the row and its running state");
        assert_eq!(events[0].get("type"), Some(&json!("session.updated")));
        assert_eq!(
            events[0].pointer("/properties/info/parentID"),
            Some(&json!("session-root"))
        );
        assert_eq!(
            events[0].pointer("/properties/info/origin"),
            Some(&json!("subagent"))
        );
        assert_eq!(
            events[1].pointer("/properties/status/type"),
            Some(&json!("busy"))
        );

        // a finished child arrives idle, so its row keeps no live turn
        let done = fold_remote_event(&json!({
            "type": "emit",
            "event": "api-session/added",
            "args": [{ "sessionId": "child-2", "running": false, "blank": false }],
        }));
        assert_eq!(done[1].get("type"), Some(&json!("session.idle")));

        // a removed session leaves the registry
        let removed = fold_remote_event(&json!({
            "type": "emit", "event": "api-session/removed", "args": ["child-1"],
        }));
        assert_eq!(removed[0].get("type"), Some(&json!("session.deleted")));
        assert_eq!(
            removed[0].pointer("/properties/sessionID"),
            Some(&json!("child-1"))
        );
    }

    #[test]
    fn remote_status_emit_maps_both_ways() {
        let busy = fold_remote_event(&json!({
            "type": "emit", "event": "api-session/status", "args": ["s1", true],
        }));
        assert_eq!(
            busy[0].pointer("/properties/status/type"),
            Some(&json!("busy"))
        );
        let idle = fold_remote_event(&json!({
            "type": "emit", "event": "api-session/status", "args": ["s1", false],
        }));
        assert_eq!(idle[0].get("type"), Some(&json!("session.idle")));
    }

    #[test]
    fn waterfall_approval_maps_to_v2_permission() {
        let events = fold_remote_event(&json!({
            "type": "waterfall", "eventId": "evt-1", "event": "approval/request", "agentId": "s1",
            "request": { "toolName": "write", "reason": "writing notes.txt" },
        }));
        assert_eq!(events[0].get("type"), Some(&json!("permission.v2.asked")));
        assert_eq!(
            events[0].pointer("/properties/sessionID"),
            Some(&json!("s1"))
        );
        assert_eq!(
            events[0].pointer("/properties/action"),
            Some(&json!("write"))
        );
        assert_eq!(
            events[0].pointer("/properties/resources/0"),
            Some(&json!("writing notes.txt"))
        );
    }

    #[test]
    fn waterfall_question_stashes_payload_for_reply() {
        let events = fold_remote_event(&json!({
            "type": "waterfall", "eventId": "evt-2", "event": "user-questions/request", "agentId": "s1",
            "request": { "questions": [ { "id": "q-7", "question": "Which?", "multiSelect": false, "options": [
                { "label": "A", "description": "first" }, { "label": "B" },
            ] } ] },
        }));
        assert_eq!(events[0].get("type"), Some(&json!("question.asked")));
        let stashed = take_stashed_questions("evt-2").expect("the payload is stashed");
        assert_eq!(stashed[0].id, "q-7");
        assert_eq!(question_key(&stashed[0]), "q-7");
        assert!(take_stashed_questions("evt-2").is_none());
    }

    #[test]
    fn forgetting_a_session_drops_its_folded_state() {
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new("http://127.0.0.1:1", "token", tx);
        handle
            .inner
            .sessions
            .lock()
            .unwrap()
            .insert("chat-1".into(), DshSessionState::default());
        handle.forget_session("chat-1");
        assert!(!handle.inner.sessions.lock().unwrap().contains_key("chat-1"));
    }

    #[test]
    fn a_child_session_follows_through_its_parent_address() {
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new("http://127.0.0.1:1", "token", tx);
        // an unknown id is an ordinary session: the plain address is right
        assert_eq!(
            handle.follow_address("session-root"),
            json!({ "kind": "session", "sessionId": "session-root" })
        );
        handle.note_parent("child-1", "session-root");
        assert_eq!(
            handle.follow_address("child-1"),
            json!({
                "kind": "subagent",
                "parentSessionId": "session-root",
                "childSessionId": "child-1",
                "mode": "unknown",
            })
        );
    }

    #[tokio::test]
    async fn a_listed_subagent_session_learns_its_parent_address() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = fake_dsh(Arc::clone(&seen)).await;
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new(&base, "token", tx);

        let listed = list_sessions(&handle, None).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(
            handle.follow_address("child-1"),
            json!({
                "kind": "subagent",
                "parentSessionId": "session-root",
                "childSessionId": "child-1",
                "mode": "unknown",
            })
        );
        assert_eq!(
            handle.follow_address("session-root"),
            json!({ "kind": "session", "sessionId": "session-root" })
        );
    }

    /// One HTTP request from a reqwest client: returns (path, body).
    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String)> {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut header_end = None;
        loop {
            let mut chunk = [0u8; 4096];
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
            }
            let Some(end) = header_end else { continue };
            let headers = String::from_utf8_lossy(&buf[..end]).to_string();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if buf.len() < end + content_len {
                continue;
            }
            let body = String::from_utf8_lossy(&buf[end..end + content_len]).to_string();
            let path = headers.lines().next()?.split(' ').nth(1)?.to_string();
            return Some((path, body));
        }
    }

    /// A fake `dsh web` answering the two catalog RPCs and one command run.
    async fn fake_dsh(seen: Arc<Mutex<Vec<(String, Value)>>>) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let Some((path, body)) = read_request(&mut socket).await else {
                        return;
                    };
                    let method = path.trim_start_matches("/api/").to_string();
                    let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    seen.lock().unwrap().push((method.clone(), value));
                    let payload = match method.as_str() {
                        "commands/list" => json!({"result":{"ok":true,"value":[
                            {"name":"plan","description":"Enter plan mode"},
                            {"name":"compact","description":"Compact older conversation history"},
                        ]}}),
                        "skills/list" => json!({"result":{"ok":true,"value":{"skills":[
                            {"name":"rust","description":"Rust handbook"},
                            {"name":"plan","description":"a skill shadowed by the command"},
                        ]}}}),
                        "commands/execute" => json!({"result":{"ok":true,"value":{
                            "commandId":"cmd-1",
                            "result":{"kind":"error","text":"No compactable history yet."}
                        }}}),
                        "session/list" => json!({"result":{"ok":true,"value":{"items":[
                            {
                                "sessionId":"session-root",
                                "cwd":"/tmp/workspace",
                                "projections":{"values":{"title":"Root chat"}},
                            },
                            {
                                "sessionId":"child-1",
                                "cwd":"/tmp/workspace",
                                "parentSessionId":"session-root",
                                "origin":"subagent",
                                "projections":{"values":{"title":"Child chat"}},
                            },
                        ]}}}),
                        "models/catalog" => json!({"result":{"ok":true,"value":{
                            "default":{"provider":"deepseek-official","model":"deepseek-flash"},
                            "routableProviders":["deepseek-official"],
                            "groups":[{
                                "id":"deepseek-official",
                                "name":"DeepSeek",
                                "models":[{
                                    "id":"deepseek-flash",
                                    "name":"DeepSeek Flash",
                                    "reasoning":{"efforts":[
                                        {"id":"high","name":"High"},
                                        {"id":"low","name":"Low"},
                                    ]},
                                }],
                            }],
                            "failures":[],
                        }}}),
                        _ => {
                            json!({"result":{"ok":false,"error":{"message":"unknown","code":"test"}}})
                        }
                    };
                    let body = payload.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn command_catalog_uses_flat_agent_and_merges_skills() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = fake_dsh(Arc::clone(&seen)).await;
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new(&base, "token", tx);

        let catalog = commands(&handle, Some("ses_test")).await.unwrap();
        let names: Vec<&str> = catalog.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["compact", "plan", "rust"]);
        assert_eq!(catalog[0].source, "command");
        assert_eq!(catalog[2].source, "skill");

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "commands/list");
        assert_eq!(
            seen[0]
                .1
                .pointer("/payload/args/agentId")
                .and_then(Value::as_str),
            Some("ses_test")
        );
        assert_eq!(seen[1].0, "skills/list");
        assert_eq!(
            seen[1]
                .1
                .pointer("/payload/args/request/sessionId")
                .and_then(Value::as_str),
            Some("ses_test")
        );
    }

    #[tokio::test]
    async fn model_catalog_reads_the_models_namespace() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = fake_dsh(Arc::clone(&seen)).await;
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new(&base, "token", tx);

        let models = model_catalog(&handle).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].key, "deepseek-official/deepseek-flash");
        assert_eq!(
            models[0].variants,
            vec!["low".to_string(), "high".to_string()]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0].0, "models/catalog",
            "the catalog moved to the models namespace; the old session route is a 404"
        );
    }

    #[tokio::test]
    async fn command_error_text_reaches_the_caller() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = fake_dsh(Arc::clone(&seen)).await;
        let (tx, _rx) = async_channel::bounded(4);
        let handle = DshHandle::new(&base, "token", tx);

        let err = execute_command(&handle, "ses_test", "/compact")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("No compactable history yet."));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "commands/execute");
        assert_eq!(
            seen[0]
                .1
                .pointer("/payload/args/line")
                .and_then(Value::as_str),
            Some("/compact")
        );
    }

    // ---- the live assistant stream -------------------------------------

    fn stream_start(attempt: &str, turn: i64, step: i64) -> Value {
        json!({
            "type": "start",
            "attemptId": attempt,
            "revision": 1,
            "startedAfterSeq": -1,
            "turn": turn,
            "step": step,
        })
    }

    fn stream_chunk(attempt: &str, index: usize, chunk: Value) -> Value {
        json!({
            "type": "chunk",
            "attemptId": attempt,
            "revision": 1,
            "index": index,
            "time": 1_793_271_000_000i64 + index as i64,
            "chunk": chunk,
        })
    }

    /// Drains one live fold into the ids and texts a person would see.
    fn collect_live(outcome: FoldOutcome, ids: &mut Vec<String>, texts: &mut Vec<String>) {
        for part in outcome.part_updated {
            ids.push(part["id"].as_str().unwrap_or("").to_string());
            if part["type"] == "text" {
                texts.push(part["text"].as_str().unwrap_or("").to_string());
            }
        }
    }

    /// The part ids a live attempt renders must be the ids the durable commit
    /// writes, or the commit renders a second answer beside the streamed one.
    /// The shared ordinal is the load-bearing detail: a tool-call block takes a
    /// stream index but no part ordinal.
    #[test]
    fn a_live_attempt_uses_the_ids_its_commit_will_write() {
        let mut state = DshSessionState::default();
        let sid = "s";
        assert!(
            fold_assistant_stream(&mut state, sid, &stream_start("a1", 1, 1))
                .part_updated
                .is_empty()
        );

        let mut ids = Vec::new();
        let mut texts = Vec::new();
        let mut saw_message = false;
        let steps = [
            stream_chunk(
                "a1",
                0,
                json!({"type":"block-start","index":0,"blockType":"reasoning"}),
            ),
            stream_chunk(
                "a1",
                1,
                json!({"type":"reasoning-delta","index":0,"text":"think"}),
            ),
            stream_chunk(
                "a1",
                2,
                json!({"type":"block-end","index":0,"block":{"type":"reasoning","text":"think"}}),
            ),
            stream_chunk(
                "a1",
                3,
                json!({"type":"block-start","index":1,"blockType":"tool-call"}),
            ),
            stream_chunk(
                "a1",
                4,
                json!({"type":"block-start","index":2,"blockType":"text"}),
            ),
            // `revision` moves with every chunk in the real stream (the probe
            // saw 1 on start and 9 by the end frame), so it is not a cursor:
            // only the dense chunk index tells us the stream is intact
            json!({
                "type": "chunk",
                "attemptId": "a1",
                "revision": 4,
                "index": 5,
                "time": 1_793_271_000_005i64,
                "chunk": {"type":"text-delta","index":2,"text":"hello "},
            }),
            stream_chunk(
                "a1",
                6,
                json!({"type":"text-delta","index":2,"text":"world"}),
            ),
            stream_chunk(
                "a1",
                7,
                json!({"type":"block-end","index":2,"block":{"type":"text","text":"hello world"}}),
            ),
            // usage and finish are chunks too: they take an index, not a part
            stream_chunk("a1", 8, json!({"type":"usage","usage":{}})),
            stream_chunk("a1", 9, json!({"type":"finish","reason":{"kind":"stop"}})),
        ];
        for frame in steps {
            let outcome = fold_assistant_stream(&mut state, sid, &frame);
            saw_message |= outcome.message_updated.is_some();
            collect_live(outcome, &mut ids, &mut texts);
        }
        // the message row went out first, named exactly like the commit's
        assert!(saw_message, "the first chunk announces its message row");
        // text is never written into the folded history: it is presentation
        assert!(
            state.messages.is_empty(),
            "live text must not become history"
        );
        assert_eq!(
            ids,
            ["dsh-1-1-r0".to_string(), "dsh-1-1-t1".to_string()],
            "the tool-call block consumes a stream index but no part ordinal"
        );
        assert_eq!(texts.last().map(String::as_str), Some("hello world"));

        // the durable commit writes exactly those ids, and retracts nothing
        let commit = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/message",
                11,
                json!({
                    "turn": 1,
                    "step": 1,
                    "message": {
                        "id": "msg-a",
                        "role": "assistant",
                        "content": [
                            { "type": "reasoning", "text": "think" },
                            { "type": "text", "text": "hello world" },
                        ],
                        "source": { "kind": "model", "provider": "zai", "model": "glm-5.3-flash" },
                    },
                }),
            ),
        );
        let mut committed: Vec<String> = commit
            .part_updated
            .iter()
            .filter_map(|part| part["id"].as_str().map(String::from))
            .collect();
        committed.sort();
        let mut live = ids.clone();
        live.sort();
        assert_eq!(
            committed, live,
            "the commit replaces the live rows in place"
        );
        assert!(
            commit
                .extra
                .iter()
                .all(|event| event["type"] != "message.part.removed"),
            "a commit that wrote every live part retracts none: {:?}",
            commit.extra
        );
        assert!(state.live.is_none(), "the commit settles the attempt");

        // the end frame follows the commit in dsh's own order and carries a
        // later revision; it must be a no-op, not a rebaseline
        let end = fold_assistant_stream(
            &mut state,
            sid,
            &json!({
                "type": "end",
                "attemptId": "a1",
                "revision": 9,
                "index": 10,
                "outcome": {"kind": "committed", "eventType": "assistant/message", "seq": 11},
            }),
        );
        assert!(end.part_updated.is_empty() && end.extra.is_empty());
    }

    /// A failed attempt keeps what the model got through. The stream's own
    /// `end` must not pull the rows (the durable record is about to write the
    /// same text), and the record writes them under the ids the live rows used,
    /// so the answer a person watched arrive does not vanish when it settles.
    #[test]
    fn an_abandoned_attempt_keeps_the_text_it_produced() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a1", 2, 1),
            stream_chunk(
                "a1",
                0,
                json!({"type":"block-start","index":0,"blockType":"text"}),
            ),
            stream_chunk(
                "a1",
                1,
                json!({"type":"text-delta","index":0,"text":"half an answer"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        assert_eq!(ids, ["dsh-2-1-t0"], "the first chunk flushes at once");

        let end = fold_assistant_stream(
            &mut state,
            sid,
            &json!({"type":"end","attemptId":"a1","revision":1,"index":2,"outcome":{"kind":"abandoned"}}),
        );
        assert!(
            end.extra.is_empty(),
            "the end frame must not blink the answer"
        );
        assert!(state.live.is_some(), "the rows wait for the durable record");

        // the record that follows carries the same stream, so the parts land on
        // the live rows' ids instead of beside them
        let attempt = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/attempt",
                9,
                json!({
                    "turn": 2,
                    "step": 1,
                    "stream": [
                        { "type": "chunk", "time": 500, "chunk": {
                            "type": "block-start", "index": 0, "blockType": "text" } },
                        { "type": "text-chunks", "time0": 510, "index": 0, "dt": [],
                          "texts": ["half an answer"] },
                    ],
                }),
            ),
        );
        assert!(attempt.extra.is_empty(), "nothing is retracted");
        assert_eq!(attempt.part_updated.len(), 1);
        assert_eq!(attempt.part_updated[0]["id"], json!("dsh-2-1-t0"));
        assert_eq!(attempt.part_updated[0]["text"], json!("half an answer"));
        assert_eq!(
            attempt
                .message_updated
                .as_ref()
                .and_then(|event| event.pointer("/properties/info/id")),
            Some(&json!("dsh-2-1"))
        );
        assert!(state.live.is_none());
        // the row is durable now: a reload folds the same record
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].parts.len(), 1);
    }

    /// An attempt that produced no text writes nothing: the rows the failed
    /// stream left behind go, and no empty answer is created.
    #[test]
    fn an_attempt_with_no_text_writes_nothing() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a2", 3, 1),
            stream_chunk(
                "a2",
                0,
                json!({"type":"text-delta","index":0,"text":"orphan"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        let attempt = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/attempt",
                10,
                json!({ "turn": 3, "step": 1, "stream": [] }),
            ),
        );
        let removed: Vec<&str> = attempt
            .extra
            .iter()
            .filter(|event| event["type"] == "message.part.removed")
            .filter_map(|event| event.pointer("/properties/partID").and_then(Value::as_str))
            .collect();
        assert_eq!(removed, ["dsh-3-1-t0"]);
        assert!(attempt.part_updated.is_empty());
        assert!(attempt.message_updated.is_none());
        assert!(state.messages.is_empty());
    }

    /// A tool call's row appears while its arguments are still streaming: the
    /// model names the tool before the call commits, the row lands under the
    /// call's own id, and the durable `tool/call` replaces it in place. The tool
    /// block also consumes no text ordinal, so the text after it keeps `-t0`.
    #[test]
    fn a_streamed_tool_call_shows_its_row_before_it_commits() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a3", 4, 1),
            stream_chunk(
                "a3",
                0,
                json!({"type":"block-start","index":0,"blockType":"tool-call"}),
            ),
            stream_chunk(
                "a3",
                1,
                json!({"type":"tool-call-delta","index":0,"id":"call-9","name":"bash",
                       "argumentsDelta":"{\"command\":\"l"}),
            ),
            stream_chunk(
                "a3",
                2,
                json!({"type":"block-end","index":0,"block":{
                    "type":"tool-call","id":"call-9","name":"bash",
                    "arguments":"{\"command\":\"ls\"}"}}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        // the partial first delta is a row with no input yet, the completed
        // block is the same row carrying the arguments
        assert_eq!(
            ids,
            ["tool-call-9", "tool-call-9"],
            "one row, re-sent when the call completes"
        );

        let live = state.live.as_ref().expect("the attempt is still open");
        assert_eq!(live.tools.len(), 1);
        assert_eq!(live.next_ordinal, 0, "a tool block consumes no ordinal");

        // the text that follows the call still numbers from zero
        for frame in [
            stream_chunk(
                "a3",
                3,
                json!({"type":"block-start","index":1,"blockType":"text"}),
            ),
            stream_chunk(
                "a3",
                4,
                json!({"type":"block-end","index":1,"block":{
                    "type":"text","text":"done"}}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        assert_eq!(ids.last().map(String::as_str), Some("dsh-4-1-t0"));

        // the durable call writes the same part id: the row is replaced, not
        // duplicated
        fold_event(
            &mut state,
            sid,
            &wire_event(
                "tool/call",
                11,
                json!({
                    "turn": 4,
                    "step": 1,
                    "callId": "call-9",
                    "name": "bash",
                    "arguments": "{\"command\":\"ls\"}",
                }),
            ),
        );
        let tools: Vec<&Value> = state.messages[0]
            .parts
            .iter()
            .filter(|part| part["type"] == "tool")
            .collect();
        assert_eq!(tools.len(), 1, "the commit replaced the live row");
        assert_eq!(tools[0]["id"], json!("tool-call-9"));
    }

    /// A commit that does not write one of the live parts must retract that
    /// row: the live text was not what the log committed.
    #[test]
    fn a_commit_retracts_live_parts_it_does_not_write() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a1", 3, 1),
            stream_chunk(
                "a1",
                0,
                json!({"type":"block-start","index":0,"blockType":"text"}),
            ),
            stream_chunk(
                "a1",
                1,
                json!({"type":"text-delta","index":0,"text":"draft"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        let commit = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/message",
                12,
                json!({
                    "turn": 3,
                    "step": 1,
                    "message": {
                        "id": "msg-b",
                        "role": "assistant",
                        "content": [
                            { "type": "tool-call", "id": "call-1", "name": "write", "arguments": "{}" },
                        ],
                    },
                }),
            ),
        );
        let removed: Vec<&str> = commit
            .extra
            .iter()
            .filter(|event| event["type"] == "message.part.removed")
            .filter_map(|event| event.pointer("/properties/partID").and_then(Value::as_str))
            .collect();
        assert_eq!(removed, ["dsh-3-1-t0"]);
        assert!(state.live.is_none());
    }

    /// A chunk index we cannot append means the stream was rebaselined under
    /// us; splicing would fabricate a sentence, so the presentation is dropped
    /// and the durable commit is left to render the answer.
    #[test]
    fn a_chunk_gap_drops_the_live_text() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        collect_live(
            fold_assistant_stream(&mut state, sid, &stream_start("a1", 4, 1)),
            &mut ids,
            &mut texts,
        );
        collect_live(
            fold_assistant_stream(
                &mut state,
                sid,
                &stream_chunk(
                    "a1",
                    0,
                    json!({"type":"text-delta","index":0,"text":"start"}),
                ),
            ),
            &mut ids,
            &mut texts,
        );
        let gap = fold_assistant_stream(
            &mut state,
            sid,
            &stream_chunk(
                "a1",
                5,
                json!({"type":"text-delta","index":0,"text":"spliced"}),
            ),
        );
        assert!(gap.part_updated.is_empty(), "no fabricated text");
        let removed: Vec<&str> = gap
            .extra
            .iter()
            .filter(|event| event["type"] == "message.part.removed")
            .filter_map(|event| event.pointer("/properties/partID").and_then(Value::as_str))
            .collect();
        assert_eq!(removed, ["dsh-4-1-t0"]);
        assert!(state.live.is_none());
    }

    #[test]
    fn a_chunk_after_the_commit_is_ignored() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a1", 5, 1),
            stream_chunk(
                "a1",
                0,
                json!({"type":"text-delta","index":0,"text":"kept"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        let commit = fold_event(
            &mut state,
            sid,
            &wire_event(
                "assistant/message",
                13,
                json!({
                    "turn": 5,
                    "step": 1,
                    "message": {
                        "id": "msg-c",
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "kept" }],
                    },
                }),
            ),
        );
        assert!(
            commit
                .extra
                .iter()
                .all(|event| event["type"] != "message.part.removed")
        );
        let late = fold_assistant_stream(
            &mut state,
            sid,
            &stream_chunk(
                "a1",
                1,
                json!({"type":"text-delta","index":0,"text":" again"}),
            ),
        );
        assert!(late.part_updated.is_empty(), "the commit ended the attempt");
    }

    /// A restarted attempt (the server's rebaseline) replaces the one that was
    /// streaming: its rows would never settle into a commit, so they go.
    #[test]
    fn a_restarted_attempt_retracts_the_rows_it_replaces() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a1", 6, 1),
            stream_chunk(
                "a1",
                0,
                json!({"type":"text-delta","index":0,"text":"first try"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }

        let restart = fold_assistant_stream(&mut state, sid, &stream_start("a2", 6, 1));
        let removed: Vec<&str> = restart
            .extra
            .iter()
            .filter(|event| event["type"] == "message.part.removed")
            .filter_map(|event| event.pointer("/properties/partID").and_then(Value::as_str))
            .collect();
        assert_eq!(removed, ["dsh-6-1-t0"]);
        assert_eq!(
            state.live.as_ref().map(|live| live.attempt_id.as_str()),
            Some("a2")
        );
    }

    #[test]
    fn a_follow_asks_for_the_live_stream_only_when_allowed() {
        let address = json!({"kind":"session","sessionId":"s1"});
        let live = follow_frame("s1", address.clone(), None, true);
        assert_eq!(
            live.pointer("/payload/args/request/assistantStream"),
            Some(&json!(true))
        );
        let durable = follow_frame("s1", address, None, false);
        assert_eq!(
            durable.pointer("/payload/args/request/assistantStream"),
            None
        );
        // the rest of the request is unchanged either way
        assert_eq!(
            durable.pointer("/payload/args/request/turnWindow/minMessages"),
            live.pointer("/payload/args/request/turnWindow/minMessages")
        );
    }

    /// The live text reaches the store as an append after its first frame: only
    /// the new tail travels, the frame names the length the row must reach, and
    /// a completed block still sends the whole text so a lagging store heals.
    #[test]
    fn a_live_text_continues_as_an_append() {
        let mut state = DshSessionState::default();
        let sid = "s";
        let mut ids = Vec::new();
        let mut texts = Vec::new();
        for frame in [
            stream_start("a4", 7, 1),
            stream_chunk(
                "a4",
                0,
                json!({"type":"block-start","index":0,"blockType":"text"}),
            ),
            stream_chunk(
                "a4",
                1,
                json!({"type":"text-delta","index":0,"text":"first"}),
            ),
        ] {
            collect_live(
                fold_assistant_stream(&mut state, sid, &frame),
                &mut ids,
                &mut texts,
            );
        }
        // the first frame of a part is the whole text, like every adapter
        assert_eq!(ids, ["dsh-7-1-t0"]);
        assert_eq!(texts, ["first"]);

        // a burst past the cadence appends only the tail
        let burst = "y".repeat(LIVE_FLUSH_BYTES + 1);
        let appended = fold_assistant_stream(
            &mut state,
            sid,
            &stream_chunk("a4", 2, json!({"type":"text-delta","index":0,"text":burst})),
        );
        assert!(
            appended.part_updated.is_empty(),
            "a tail must not resend the whole answer"
        );
        assert_eq!(appended.part_delta.len(), 1);
        let delta = &appended.part_delta[0];
        assert_eq!(delta["type"], json!("message.part.delta"));
        assert_eq!(
            delta.pointer("/properties/part/id"),
            Some(&json!("dsh-7-1-t0"))
        );
        assert_eq!(delta.pointer("/properties/part/delta"), Some(&json!(burst)));
        assert_eq!(delta.pointer("/properties/part/type"), Some(&json!("text")));
        assert_eq!(
            delta
                .pointer("/properties/part/length")
                .and_then(Value::as_u64),
            Some((5 + LIVE_FLUSH_BYTES + 1) as u64),
            "the frame says how long the row must become"
        );

        // a completed block is authoritative: the whole text goes, so a store
        // that missed a delta is repaired by the next one
        let whole = fold_assistant_stream(
            &mut state,
            sid,
            &stream_chunk(
                "a4",
                3,
                json!({"type":"block-end","index":0,"block":{
                    "type":"text","text":"first and last"}}),
            ),
        );
        assert!(whole.part_delta.is_empty());
        assert_eq!(whole.part_updated.len(), 1);
        assert_eq!(whole.part_updated[0]["text"], json!("first and last"));
    }

    /// A reconnect rebuilds the folded state from a snapshot. The live rows
    /// still on screen are presentation the snapshot cannot rebuild, so they
    /// are either adopted (the attempt is still running) or reconciled against
    /// the durable window — never left as a ghost answer.
    #[test]
    fn a_reconnect_reconciles_the_live_rows_against_the_durable_window() {
        let sid = "s";
        let streaming = |state: &mut DshSessionState| {
            let mut ids = Vec::new();
            let mut texts = Vec::new();
            for frame in [
                stream_start("a1", 1, 1),
                stream_chunk(
                    "a1",
                    0,
                    json!({"type":"text-delta","index":0,"text":"live"}),
                ),
            ] {
                collect_live(
                    fold_assistant_stream(state, sid, &frame),
                    &mut ids,
                    &mut texts,
                );
            }
            ids
        };

        // still running: the server's baseline names the same attempt and
        // carries the compact stream, so the row is republished whole instead
        // of resuming at the delta this chat happened to see
        let mut state = DshSessionState::default();
        streaming(&mut state);
        let same_attempt = json!({
            "type": "snapshot",
            "records": [],
            "assistantStream": {
                "revision": 2,
                "activeAttempt": {
                    "attemptId": "a1",
                    "startedAfterSeq": -1,
                    "turn": 1,
                    "step": 1,
                    "nextIndex": 3,
                    "stream": [
                        {
                            "type": "text-chunks",
                            "time0": 1000,
                            "index": 0,
                            "dt": [10],
                            "texts": ["live", " and more"],
                        },
                    ],
                },
            },
        });
        let repair = absorb_snapshot(&mut state, &same_attempt);
        assert!(
            repair.replace.is_empty() && repair.retract.is_empty(),
            "a live attempt is adopted, not repaired"
        );
        assert!(repair.message.is_none(), "the store already knows the row");
        assert_eq!(repair.live.len(), 1);
        assert_eq!(repair.live[0]["id"], json!("dsh-1-1-t0"));
        assert_eq!(repair.live[0]["text"], json!("live and more"));
        assert!(state.live.is_some());
        assert_eq!(state.live.as_ref().map(|live| live.next_chunk), Some(3));

        // the stream resumes from the server's cursor, onto the replayed text
        let next = fold_assistant_stream(
            &mut state,
            sid,
            &stream_chunk("a1", 3, json!({"type":"text-delta","index":0,"text":"!"})),
        );
        assert!(next.part_updated.is_empty(), "the row is already drawn");
        assert_eq!(next.part_delta.len(), 1);
        assert_eq!(
            next.part_delta[0].pointer("/properties/part/delta"),
            Some(&json!("!"))
        );
        assert_eq!(
            next.part_delta[0]
                .pointer("/properties/part/length")
                .and_then(Value::as_u64),
            Some(14),
            "the append continues the replayed text"
        );

        // settled while disconnected, with its commit in the window: the
        // durable text replaces the live row
        let committed = json!({
            "type": "snapshot",
            "records": [{ "event": wire_event("assistant/message", 5, json!({
                "turn": 1,
                "step": 1,
                "message": {
                    "id": "msg-a",
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "final words" }],
                },
            })) }],
        });
        let repair = absorb_snapshot(&mut state, &committed);
        assert!(repair.retract.is_empty(), "the commit carries the row");
        assert_eq!(repair.replace.len(), 1);
        assert_eq!(repair.replace[0]["text"], json!("final words"));
        assert!(state.live.is_none());

        // settled with no durable text (a failed attempt): the row goes
        let mut state = DshSessionState::default();
        let id = streaming(&mut state).remove(0);
        let repair = absorb_snapshot(&mut state, &json!({ "type": "snapshot", "records": [] }));
        assert_eq!(repair.retract, vec![id]);
        assert!(repair.replace.is_empty());
        assert!(state.live.is_none());
    }

    /// A chat that opens while an attempt is streaming has no live rows of its
    /// own, and the durable log has no message for the running step yet: the
    /// follow's baseline is the only place the text so far exists, so the row is
    /// drawn from it rather than the answer starting at the next delta.
    #[test]
    fn a_chat_opened_mid_answer_starts_with_the_text_so_far() {
        let mut state = DshSessionState::default();
        let snapshot = json!({
            "type": "snapshot",
            "records": [],
            "assistantStream": {
                "revision": 7,
                "activeAttempt": {
                    "attemptId": "a9",
                    "startedAfterSeq": -1,
                    "turn": 3,
                    "step": 2,
                    "nextIndex": 5,
                    "stream": [
                        // the raw blocks carry the order, so the part ordinals
                        // land where the durable commit will put them
                        { "type": "chunk", "time": 1200, "chunk": {
                            "type": "block-start", "index": 0, "blockType": "text" } },
                        { "type": "text-chunks", "time0": 1210, "index": 0, "dt": [5],
                          "texts": ["Half an ", "answer"] },
                        // a tool block consumes no ordinal: its row is the
                        // durable `tool/call`'s
                        { "type": "tool-call-chunks", "time0": 1230, "index": 1, "dt": [],
                          "id": "call-1", "name": "bash", "args": ["{}"] },
                        { "type": "chunk", "time": 1240, "chunk": {
                            "type": "block-start", "index": 2, "blockType": "reasoning" } },
                        { "type": "reasoning-chunks", "time0": 1250, "index": 2, "dt": [],
                          "texts": ["then"] },
                    ],
                },
            },
        });
        let repair = absorb_snapshot(&mut state, &snapshot);
        let message = repair
            .message
            .expect("the row is announced before its text");
        assert_eq!(
            message
                .pointer("/properties/info/id")
                .and_then(Value::as_str),
            Some("dsh-3-2")
        );
        assert_eq!(
            message.pointer("/properties/info/time/created"),
            Some(&json!(1200)),
            "the earliest recorded chunk dates the answer"
        );
        let parts: Vec<(String, String)> = repair
            .live
            .iter()
            .map(|part| {
                (
                    part["id"].as_str().unwrap_or_default().to_string(),
                    part["text"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        assert_eq!(
            parts,
            [
                ("dsh-3-2-t0".to_string(), "Half an answer".to_string()),
                // the tool call streams too: its row is the call's own id, and
                // the durable `tool/call` will replace it in place
                ("tool-call-1".to_string(), String::new()),
                ("dsh-3-2-r1".to_string(), "then".to_string()),
            ]
        );
        assert_eq!(repair.live[1]["tool"], json!("bash"));
        assert_eq!(repair.live[1]["state"]["status"], json!("running"));
        assert_eq!(state.live.as_ref().map(|live| live.next_chunk), Some(5));
    }

    #[test]
    fn a_refused_follow_shape_is_recognised() {
        assert!(refuses_follow_shape(
            "gateway/invalid-request",
            "Unrecognized key: assistantStream"
        ));
        assert!(refuses_follow_shape(
            "protocol/error",
            "invalid session/follow body"
        ));
        assert!(refuses_follow_shape(
            "gateway/error",
            "additional properties in the request"
        ));
        // a drop-in that only says the body was refused still names the ask
        assert!(refuses_follow_shape(
            "gateway/invalid-request",
            "invalid request body"
        ));
        // normal session failures must not drop the live stream
        assert!(!refuses_follow_shape(
            "session/agent-busy",
            "owned by subagent routing"
        ));
        assert!(!refuses_follow_shape("session/not-found", "not attached"));
        // `invalid` alone is not the request shape: a session error that
        // happens to wear the word must not cost the stream for the process
        assert!(!refuses_follow_shape(
            "session/invalid",
            "invalid session id"
        ));
        assert!(!refuses_follow_shape(
            "gateway/unauthorized",
            "the token is invalid"
        ));
    }
}
