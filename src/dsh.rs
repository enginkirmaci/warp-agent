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

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use std::time::Duration;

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
    /// (`session/modelCatalog` carries id/name/reasoning only), so the live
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
    /// Whether more history exists before the window the follow delivered.
    /// dsh reports this per snapshot and expects the client to page; ignoring
    /// it opened long chats with their beginning silently missing.
    pub has_more: bool,
    /// The newest sequence the snapshot carries. `session/page` answers "every
    /// record up to `throughSeq`", so this is the cursor that re-reads the
    /// whole log; asking with the window's *oldest* sequence instead pages only
    /// the few records before it, which is how a long chat stayed truncated.
    pub newest_seq: Option<i64>,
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
    pub extra: Vec<Value>,
}

impl FoldOutcome {
    fn new() -> Self {
        Self {
            message_updated: None,
            part_updated: Vec::new(),
            extra: Vec::new(),
        }
    }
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
                rpc_counter: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.inner.base_url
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
    /// so this is how the learned capacity reaches `session/modelCatalog`'s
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
            match oldest {
                // no window can reach further back: stop rather than spin
                Some(oldest) if more && oldest > 0 && oldest < through => through = oldest,
                _ => break,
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
        *state = DshSessionState {
            snapshot_seen: true,
            title,
            context_window,
            pressure_tokens,
            routed_model,
            ..DshSessionState::default()
        };
        for record in &records {
            let event = record.get("event").cloned().unwrap_or(Value::Null);
            if !event.is_null() {
                let _ = fold_event(state, session_id, &event);
            }
        }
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
        let frame = follow_frame(session_id, self.follow_address(session_id), None);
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
                    *state = DshSessionState::default();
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
pub(crate) fn follow_frame(session_id: &str, address: Value, before: Option<i64>) -> Value {
    let mut request = json!({
        "address": address,
        "maxMessages": FOLLOW_WINDOW,
        "turnWindow": { "minMessages": FOLLOW_MIN_MESSAGES, "minTurns": 2 },
    });
    if let Some(before) = before {
        request["beforeSeq"] = json!(before);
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
    let value = handle.rpc("session/modelCatalog", json!({})).await?;
    // `session/modelCatalog` lists id, name and reasoning efforts only — no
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
            variants.sort_by_key(|v| (crate::store::variant_rank(v), v.to_lowercase()));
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
                "data": crate::oc::base64_encode(data),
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

/// Rebuilds one session's state from a follow snapshot: the records fold into
/// the message list, and the projections carry the facts the catalog cannot
/// name (the title, the routed model's context window and the server's own
/// metered conversation size).
fn absorb_snapshot(state: &mut DshSessionState, value: &Value) {
    let session_id = value
        .pointer("/header/id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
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
    state.newest_seq = value
        .get("records")
        .and_then(Value::as_array)
        .and_then(|records| {
            records
                .iter()
                .filter_map(|record| record.pointer("/event/seq").and_then(Value::as_i64))
                .max()
        });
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
            fold_assistant_message(state, session_id, seq, time, &data, &mut outcome)
        }
        "tool/call" => fold_tool_call(state, session_id, seq, time, &data, &mut outcome),
        "tool/result" => fold_tool_result(state, session_id, seq, time, &data, &mut outcome),
        "turn/start" => {
            outcome.extra.push(status_event(session_id, "busy"));
        }
        "turn/end" => {
            outcome.extra.push(json!({
                "type": "session.idle",
                "properties": { "sessionID": session_id },
            }));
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
    let info = json!({
        "id": id,
        "role": "assistant",
        "time": { "created": time },
        "providerID": source.get("provider").and_then(Value::as_str).unwrap_or(""),
        "modelID": source.get("model").and_then(Value::as_str).unwrap_or(""),
        "tokens": tokens,
        "cost": 0,
    });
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
        .chain(
            session_ids
                .iter()
                .map(|id| follow_frame(id, handle.follow_address(id), None)),
        );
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
            let mut sessions = handle.inner.sessions.lock().expect("dsh sessions");
            // a forgotten session's late snapshot must not recreate its state
            let Some(state) = sessions.get_mut(session_id) else {
                return;
            };
            absorb_snapshot(state, value);
            drop(sessions);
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
            // the part events carry the session id: the store routes by it,
            // and its focused-tile fallback cannot — the shared dsh server's
            // stream key ("dsh") never equals the session's workspace folder
            // the message info goes first (like opencode's live order): a
            // text part arriving before its role is known would render a user
            // echo as assistant text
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
        // "assistant-stream" carries dense deltas; the durable event on
        // commit carries the full text, so live streaming is skipped here.
        _ => {}
    }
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
                        "source": { "kind": "model", "provider": "zai", "model": "glm-5.3-flash" },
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

    /// `session/modelCatalog` lists no context window, so a dsh chat's readout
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
}
