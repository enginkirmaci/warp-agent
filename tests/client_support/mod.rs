//! A fake protocol-4 agent door for the GUI client-adapter probes.
//!
//! std-only loopback server (the client under test is the real adapter): it
//! publishes `ipc.port`/`ipc.token` in a scratch directory, authenticates,
//! answers protocol-4 ping, handles exclusive `gui-attach`/`focus`,
//! subscriptions, snapshots, runs, harness/ask calls, `gui-reply`, and lets a
//! probe push arbitrary frames, delay answers, close connections or rotate the
//! token. No GPUI and no runtime/harness process is involved.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};
use warpui_kit_platform::door;

pub mod runtime;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Conn {
    tx: mpsc::Sender<Value>,
    stream: TcpStream,
}

struct State {
    dir: PathBuf,
    token: String,
    reject_auth: bool,
    ping_version: u64,
    ping_app: String,
    silent_ping: bool,
    attached: Option<u64>,
    next_conn: u64,
    next_run: u64,
    connections: HashMap<u64, Conn>,
    subscriptions: HashMap<u64, Vec<Value>>,
    requests: Vec<Value>,
    close_on: Vec<String>,
    delay: HashMap<String, Duration>,
    delay_detach: Option<Duration>,
    spam_before_ping: Option<Duration>,
    command_errors: HashMap<String, String>,
    filter_subscriptions: bool,
    status_workspaces: Option<Value>,
    harness_errors: HashMap<String, String>,
    harness_delays: HashMap<String, Duration>,
    harness_responses: HashMap<String, Value>,
    transcript_messages: Vec<Value>,
    models_override: Option<Value>,
    settings_override: Option<Value>,
    persist_settings: bool,
    runs_override: Option<Vec<Value>>,
    asks_override: Option<Value>,
    runs: HashMap<String, Value>,
    run_order: Vec<String>,
}

/// A bound fake protocol-4 door. Drop (or [`Self::stop`]) closes it.
pub struct FakeDoor {
    dir: PathBuf,
    port: u16,
    running: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    accept: Option<JoinHandle<()>>,
}

impl FakeDoor {
    pub fn start(dir: &Path) -> Self {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).expect("fake endpoint dir");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake door");
        let port = listener.local_addr().expect("fake addr").port();
        let token = format!("probe-token-{port}");
        publish_endpoint(dir, port, &token);
        listener.set_nonblocking(true).expect("nonblocking");
        let state = Arc::new(Mutex::new(State {
            dir: dir.to_path_buf(),
            token,
            reject_auth: false,
            ping_version: 4,
            ping_app: "warp-agent".into(),
            silent_ping: false,
            attached: None,
            next_conn: 0,
            next_run: 0,
            connections: HashMap::new(),
            subscriptions: HashMap::new(),
            requests: Vec::new(),
            close_on: Vec::new(),
            delay: HashMap::new(),
            delay_detach: None,
            spam_before_ping: None,
            command_errors: HashMap::new(),
            filter_subscriptions: false,
            status_workspaces: None,
            harness_errors: HashMap::new(),
            harness_delays: HashMap::new(),
            harness_responses: HashMap::new(),
            transcript_messages: Vec::new(),
            models_override: None,
            settings_override: None,
            persist_settings: false,
            runs_override: None,
            asks_override: None,
            runs: HashMap::new(),
            run_order: Vec::new(),
        }));
        let running = Arc::new(AtomicBool::new(true));
        let accept = {
            let running = Arc::clone(&running);
            let state = Arc::clone(&state);
            std::thread::Builder::new()
                .name("fake-agent-door".into())
                .spawn(move || accept_loop(listener, running, state))
                .expect("fake door accept thread")
        };
        Self {
            dir: dir.to_path_buf(),
            port,
            running,
            state,
            accept: Some(accept),
        }
    }

    pub fn endpoint_dir(&self) -> &Path {
        &self.dir
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> String {
        lock(&self.state).token.clone()
    }

    pub fn set_reject_auth(&self, reject: bool) {
        lock(&self.state).reject_auth = reject;
    }

    /// Rotate the published token. A live connection already authenticated on
    /// the old token is unaffected (as in the real door); the next reconnect
    /// must re-read the endpoint.
    pub fn rotate_token(&self, token: &str) {
        let mut state = lock(&self.state);
        state.token = token.to_string();
        publish_endpoint(&self.dir, self.port, &state.token);
    }

    pub fn set_ping(&self, version: u64, app: &str) {
        let mut state = lock(&self.state);
        state.ping_version = version;
        state.ping_app = app.to_string();
    }

    pub fn set_silent_ping(&self, silent: bool) {
        lock(&self.state).silent_ping = silent;
    }

    /// Make one command answer `ok:false` with this named error.
    pub fn fail_command(&self, command: &str, error: &str) {
        lock(&self.state)
            .command_errors
            .insert(command.to_string(), error.to_string());
    }

    /// Clear a harness-method failure injected by [`Self::fail_harness`].
    pub fn clear_harness_failure(&self, method: &str) {
        lock(&self.state).harness_errors.remove(method);
    }

    /// Clear a command failure injected by [`Self::fail_command`].
    pub fn clear_command_failure(&self, command: &str) {
        lock(&self.state).command_errors.remove(command);
    }

    /// Make one harness method answer `ok:false` with this named error.
    pub fn fail_harness(&self, method: &str, error: &str) {
        lock(&self.state)
            .harness_errors
            .insert(method.to_string(), error.to_string());
    }

    /// Clear a delay injected by [`Self::delay_harness`].
    pub fn clear_harness_delay(&self, method: &str) {
        lock(&self.state).harness_delays.remove(method);
    }

    /// Hold one harness method's answer for this long, as a cold opencode v1
    /// start (or its interactive login) would.
    pub fn delay_harness(&self, method: &str, delay: Duration) {
        lock(&self.state)
            .harness_delays
            .insert(method.to_string(), delay);
    }

    /// Make one harness method answer this exact payload.
    pub fn set_harness_response(&self, method: &str, response: Value) {
        lock(&self.state)
            .harness_responses
            .insert(method.to_string(), response);
    }

    /// Use a custom `status.workspaces` snapshot.
    pub fn set_workspaces(&self, workspaces: Value) {
        lock(&self.state).status_workspaces = Some(workspaces);
    }

    /// Serve this transcript from the harness `transcript` method.
    pub fn set_transcript(&self, messages: Vec<Value>) {
        lock(&self.state).transcript_messages = messages;
    }

    /// Serve this document from the door's `models` command.
    pub fn set_models(&self, models: Value) {
        lock(&self.state).models_override = Some(models);
    }

    /// Use a custom `asks` snapshot (asks pending across a GUI reconnect).
    pub fn set_asks(&self, asks: Value) {
        lock(&self.state).asks_override = Some(asks);
    }

    /// Replace the `runs` snapshot and make each durable run cancelable by
    /// seeding the fake run table (used by reconnect/cancel probes).
    pub fn set_runs(&self, runs: Vec<Value>) {
        let mut state = lock(&self.state);
        for run in &runs {
            if let Some(id) = run.get("run").and_then(Value::as_str) {
                state.runs.insert(id.to_string(), run.clone());
            }
        }
        state.runs_override = Some(runs);
    }

    /// Append one durable run to the `runs` override (after an initial snapshot).
    pub fn add_run(&self, run: Value) {
        let mut state = lock(&self.state);
        if let Some(id) = run.get("run").and_then(Value::as_str) {
            state.runs.insert(id.to_string(), run.clone());
        }
        state.runs_override.get_or_insert_with(Vec::new).push(run);
    }

    /// Use a full custom runtime settings snapshot.
    pub fn set_settings(&self, settings: Value) {
        lock(&self.state).settings_override = Some(settings);
    }

    /// Persist accepted `settings-set` snapshots to `settings.json` in the
    /// endpoint directory, as the real CLI runtime does. Off by default so the
    /// client-adapter probes can still prove the GUI itself writes no settings
    /// file; the runtime probe harness turns it on for settings UI probes.
    pub fn persist_settings(&self, persist: bool) {
        lock(&self.state).persist_settings = persist;
    }

    /// Honor subscriptions for harness/run pushes exactly like the real door.
    pub fn filter_subscriptions(&self, filter: bool) {
        lock(&self.state).filter_subscriptions = filter;
    }

    pub fn close_on_next(&self, command: &str) {
        lock(&self.state).close_on.push(command.to_string());
    }

    pub fn delay_command(&self, command: &str, delay: Duration) {
        lock(&self.state).delay.insert(command.to_string(), delay);
    }

    /// Hold a closed connection's server-side state (including the exclusive
    /// GUI attachment) for this long before the reader task's EOF is processed.
    pub fn delay_detach(&self, delay: Duration) {
        lock(&self.state).delay_detach = Some(delay);
    }

    /// Continuously send `status` pushes after the ping arrives and never
    /// answer the ping. Proves the client's handshake has one absolute bound.
    pub fn spam_before_ping(&self, interval: Duration) {
        lock(&self.state).spam_before_ping = Some(interval);
    }

    /// Write raw bytes to the attached connection without adding a newline.
    /// Used to prove the adapter bounds one line before the terminator arrives.
    pub fn write_raw_attached(&self, bytes: &[u8]) {
        let stream = {
            let state = lock(&self.state);
            state
                .attached
                .and_then(|id| state.connections.get(&id))
                .and_then(|conn| conn.stream.try_clone().ok())
        };
        if let Some(mut stream) = stream {
            let _ = stream.write_all(bytes);
            let _ = stream.flush();
        }
    }

    pub fn requests(&self) -> Vec<Value> {
        lock(&self.state).requests.clone()
    }

    pub fn request_count(&self, command: &str) -> usize {
        lock(&self.state)
            .requests
            .iter()
            .filter(|frame| frame.get("cmd").and_then(Value::as_str) == Some(command))
            .count()
    }

    pub fn connection_count(&self) -> usize {
        lock(&self.state).connections.len()
    }

    pub fn attached_connection_count(&self) -> usize {
        lock(&self.state).attached.is_some() as usize
    }

    fn senders(&self, only_attached: bool) -> Vec<mpsc::Sender<Value>> {
        let state = lock(&self.state);
        if only_attached {
            state
                .attached
                .and_then(|id| state.connections.get(&id))
                .map(|conn| vec![conn.tx.clone()])
                .unwrap_or_default()
        } else {
            state
                .connections
                .values()
                .map(|conn| conn.tx.clone())
                .collect()
        }
    }

    /// Push one frame to every live connection.
    pub fn push_all(&self, frame: Value) {
        for tx in self.senders(false) {
            let _ = tx.send(frame.clone());
        }
    }

    /// Push one frame only to the attached GUI connection. With
    /// `filter_subscriptions`, harness/run pushes are dropped unless a
    /// matching subscribe exists (and carry its id), like the real door.
    pub fn push_attached(&self, frame: Value) {
        let filtered = {
            let state = lock(&self.state);
            if !state.filter_subscriptions {
                None
            } else {
                let event = frame.get("event").and_then(Value::as_str).unwrap_or("");
                if event != "harness-event" && event != "run-state" && event != "run-progress" {
                    None
                } else {
                    let attached = state.attached;
                    let mut matched = Vec::new();
                    if let Some(id) = attached {
                        for sub in state.subscriptions.get(&id).into_iter().flatten() {
                            let harness = sub.get("harness").and_then(Value::as_str);
                            let session = sub.get("session").and_then(Value::as_str);
                            let run = sub.get("run").and_then(Value::as_str);
                            if harness.is_some_and(|h| {
                                frame.get("harness").and_then(Value::as_str) != Some(h)
                            }) || session.is_some_and(|sess| {
                                frame.get("session").and_then(Value::as_str) != Some(sess)
                            }) || run.is_some_and(|r| {
                                frame.get("run").and_then(Value::as_str) != Some(r)
                            }) {
                                continue;
                            }
                            let mut out = frame.clone();
                            if let Some(sub_id) = sub.get("subscription").or_else(|| sub.get("id"))
                            {
                                out["subscription"] = sub_id.clone();
                            }
                            matched.push(out);
                        }
                    }
                    Some(matched)
                }
            }
        };
        if let Some(frames) = filtered {
            for frame in frames {
                for tx in self.senders(true) {
                    let _ = tx.send(frame.clone());
                }
            }
        } else {
            for tx in self.senders(true) {
                let _ = tx.send(frame.clone());
            }
        }
    }

    /// Push one frame to one connection.
    pub fn push_to(&self, connection: u64, frame: Value) {
        let tx = lock(&self.state)
            .connections
            .get(&connection)
            .map(|conn| conn.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.send(frame);
        }
    }

    pub fn push_focus(&self, reason: &str) {
        self.push_attached(json!({"event": "focus", "reason": reason}));
    }

    pub fn push_gui_call(&self, correlation: &str, command: &str, params: Value) {
        let mut frame = json!({
            "event": "gui-call",
            "correlation": correlation,
            "cmd": command,
            "params": params,
        });
        if let Some(object) = params.as_object() {
            for (key, value) in object {
                if key != "id" && key != "cmd" && key != "event" && key != "correlation" {
                    frame[key] = value.clone();
                }
            }
        }
        self.push_attached(frame);
    }

    /// Send `subscribe-closed` on every connection, as a graceful host stop
    /// does before closing.
    pub fn push_subscribe_closed(&self, reason: &str) {
        self.push_all(json!({"event": "subscribe-closed", "reason": reason}));
    }

    pub fn close_connections(&self) {
        let streams: Vec<TcpStream> = lock(&self.state)
            .connections
            .values()
            .map(|conn| conn.stream.try_clone())
            .filter_map(Result::ok)
            .collect();
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let mut state = lock(&self.state);
        state.subscriptions.clear();
        state.attached = None;
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self.close_connections();
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeDoor {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self.close_connections();
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn publish_endpoint(dir: &Path, port: u16, token: &str) {
    std::fs::write(dir.join("ipc.token"), format!("{token}\n")).expect("fake token file");
    std::fs::write(dir.join("ipc.port"), format!("{port}\n")).expect("fake port file");
}

fn accept_loop(listener: TcpListener, running: Arc<AtomicBool>, state: Arc<Mutex<State>>) {
    while running.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // On Windows an accepted socket inherits the listener's
                // non-blocking mode; the connection worker uses blocking
                // read_line/write_all, so put the stream back in blocking mode.
                let _ = stream.set_nonblocking(false);
                let conn_id = {
                    let mut state = lock(&state);
                    state.next_conn += 1;
                    state.next_conn
                };
                let shared = Arc::clone(&state);
                let _ = std::thread::Builder::new()
                    .name(format!("fake-agent-conn-{conn_id}"))
                    .spawn(move || handle_connection(stream, conn_id, shared));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(3));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(stream: TcpStream, conn_id: u64, shared: Arc<Mutex<State>>) {
    let (tx, rx) = mpsc::channel::<Value>();
    let writer_stream = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let _writer = std::thread::Builder::new()
        .name(format!("fake-agent-write-{conn_id}"))
        .spawn(move || writer_loop(writer_stream, rx));
    let read_stream = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let auth = serde_json::from_str::<Value>(line.trim()).unwrap_or(Value::Null);
    let accepted = {
        let state = lock(&shared);
        !state.reject_auth && auth.get("auth").and_then(Value::as_str) == Some(state.token.as_str())
    };
    if !accepted {
        let _ = tx.send(json!({"ok": false, "error": "auth"}));
        return;
    }
    {
        let mut state = lock(&shared);
        state.connections.insert(
            conn_id,
            Conn {
                tx: tx.clone(),
                stream: match stream.try_clone() {
                    Ok(stream) => stream,
                    Err(_) => return,
                },
            },
        );
        state.subscriptions.entry(conn_id).or_default();
    }
    let _ = tx.send(json!({"ok": true}));
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let frame = match serde_json::from_str::<Value>(line.trim()) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        let command = frame
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let close = {
            let mut state = lock(&shared);
            state.requests.push(frame.clone());
            if state.silent_ping && command == "ping" {
                continue;
            }
            if let Some(index) = state.close_on.iter().position(|name| name == &command) {
                state.close_on.remove(index);
                true
            } else {
                false
            }
        };
        if close {
            let _ = stream.shutdown(Shutdown::Both);
            break;
        }
        let spam = if command == "ping" {
            lock(&shared).spam_before_ping
        } else {
            None
        };
        if let Some(interval) = spam {
            let spam_tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("fake-agent-spam-{conn_id}"))
                .spawn(move || {
                    let mut sequence = 0u64;
                    loop {
                        sequence += 1;
                        if spam_tx
                            .send(json!({
                                "event": "status",
                                "data": {"pre_ping": sequence}
                            }))
                            .is_err()
                        {
                            break;
                        }
                        std::thread::sleep(interval);
                    }
                });
            continue;
        }
        // A harness-method delay models a cold harness start (the method may
        // be the first request that wakes it); `delay_command` still holds a
        // whole command, which is how the client probes bound a deadline.
        let method_delay = (command == "harness")
            .then(|| {
                frame
                    .get("method")
                    .and_then(Value::as_str)
                    .and_then(|method| lock(&shared).harness_delays.get(method).copied())
            })
            .flatten();
        let delay = method_delay.or_else(|| lock(&shared).delay.get(&command).copied());
        let handler_shared = Arc::clone(&shared);
        let handler_tx = tx.clone();
        if let Some(delay) = delay {
            let _ = std::thread::Builder::new()
                .name(format!("fake-agent-delay-{conn_id}"))
                .spawn(move || {
                    std::thread::sleep(delay);
                    handle_request(&frame, conn_id, &handler_tx, &handler_shared);
                });
        } else {
            handle_request(&frame, conn_id, &tx, &shared);
        }
    }
    let detach_delay = lock(&shared).delay_detach;
    if let Some(delay) = detach_delay {
        std::thread::sleep(delay);
    }
    let mut state = lock(&shared);
    state.connections.remove(&conn_id);
    state.subscriptions.remove(&conn_id);
    if state.attached == Some(conn_id) {
        state.attached = None;
    }
}

fn writer_loop(mut stream: TcpStream, rx: mpsc::Receiver<Value>) {
    while let Ok(frame) = rx.recv() {
        let mut line = frame.to_string();
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
            break;
        }
    }
}

fn send_answer(tx: &mpsc::Sender<Value>, id: Option<u64>, result: Result<Value, String>) {
    if let Some(id) = id {
        let _ = tx.send(door::answer_frame(id, result));
    }
}

fn handle_request(
    frame: &Value,
    conn_id: u64,
    tx: &mpsc::Sender<Value>,
    shared: &Arc<Mutex<State>>,
) {
    let id = frame.get("id").and_then(Value::as_u64);
    let command = frame
        .get("cmd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(error) = lock(shared).command_errors.get(&command).cloned() {
        return send_answer(tx, id, Err(error));
    }
    let result: Result<Value, String> = match command.as_str() {
        "ping" => {
            let state = lock(shared);
            Ok(json!({"version": state.ping_version, "app": state.ping_app}))
        }
        "gui-attach" => {
            let (attached, old_tx) = {
                let mut state = lock(shared);
                if state.attached == Some(conn_id) {
                    (true, None)
                } else if let Some(old) = state.attached {
                    let old_tx = state.connections.get(&old).map(|conn| conn.tx.clone());
                    if old_tx.is_none() {
                        state.attached = Some(conn_id);
                        (true, None)
                    } else {
                        (false, old_tx)
                    }
                } else {
                    state.attached = Some(conn_id);
                    (true, None)
                }
            };
            if let Some(old_tx) = old_tx {
                let _ = old_tx.send(json!({
                    "event": "focus",
                    "reason": "gui-already-attached"
                }));
            }
            if attached {
                Ok(json!({"attached": true, "gui_attached": true}))
            } else {
                Err("gui-already-attached: another Warp Agent window is attached".into())
            }
        }
        "status" => {
            let (gui_attached, custom) = {
                let state = lock(shared);
                (state.attached.is_some(), state.status_workspaces.clone())
            };
            let default_workspaces = json!([{
                "path": "/tmp/client-work",
                "name": "client-work",
                "general": false,
                "connected": true,
                "running": false,
                "sessions": [{
                    "id": "s-1",
                    "harness": "opencode",
                    "title": "Client chat",
                    "ownership": "runtime",
                    "running": false
                }]
            }]);
            let workspaces = custom.unwrap_or(default_workspaces);
            Ok(json!({
                "protocol": 4,
                "pid": 4242,
                "gui_attached": gui_attached,
                "workspaces": workspaces,
                "harnesses": [{"id": "opencode", "label": "OpenCode", "enabled": true}],
                "run_summary": {"total": 0, "queued": 0, "running": 0, "waiting": 0,
                                 "completed": 0, "failed": 0, "cancelled": 0, "interrupted": 0}
            }))
        }
        "asks" => {
            let override_asks = lock(shared).asks_override.clone();
            let auto_enabled = lock(shared)
                .settings_override
                .as_ref()
                .and_then(|settings| settings.get("auto_allow_always"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(override_asks.unwrap_or_else(|| {
                json!({
                    "asks": [],
                    "auto_allow": {
                        "enabled": auto_enabled,
                        "instant": false,
                        "default_min_seconds": 12, "default_max_seconds": 20,
                        "away_min_seconds": 30, "away_max_seconds": 60,
                        "workday_start_hour": 8, "lunch_start_hour": 12,
                        "lunch_end_hour": 13, "off_hours_start_hour": 18
                    }
                })
            }))
        }
        "settings" => {
            let mut settings = lock(shared).settings_override.clone().unwrap_or_else(|| {
                serde_json::to_value(warp_agent_core::settings::AppSettings::default())
                    .unwrap_or_else(|_| json!({}))
            });
            if let Some(object) = settings.as_object_mut() {
                object.entry("marker").or_insert(json!("settings-snapshot"));
            }
            Ok(json!({"settings": settings}))
        }
        "settings-set" => {
            let settings = frame.get("settings").cloned().unwrap_or(Value::Null);
            let persist = lock(shared).persist_settings;
            if !persist {
                lock(shared).settings_override = Some(settings.clone());
                Ok(json!({"settings": settings}))
            } else {
                let parsed: warp_agent_core::settings::AppSettings =
                    match serde_json::from_value(settings.clone()) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            return send_answer(tx, id, Err(format!("invalid: settings: {error}")));
                        }
                    };
                let mut value = serde_json::to_value(&parsed).unwrap_or_else(|_| settings.clone());
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        warpui_kit_platform::config::VERSION_KEY.into(),
                        json!(warpui_kit_platform::config::CURRENT_VERSION),
                    );
                }
                let path = lock(shared).dir.join("settings.json");
                if let Err(error) =
                    std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap_or_default())
                {
                    return send_answer(
                        tx,
                        id,
                        Err(format!("invalid: settings could not be saved: {error}")),
                    );
                }
                lock(shared).settings_override = Some(value.clone());
                Ok(json!({"settings": value}))
            }
        }
        "models" => {
            if let Some(response) = lock(shared).models_override.clone() {
                return send_answer(tx, id, Ok(response));
            }
            let harness = frame
                .get("harness")
                .and_then(Value::as_str)
                .unwrap_or("opencode");
            if harness == "opencode-v2" {
                Ok(json!({
                    "models": ["model-v2"],
                    "catalog": [{"key": "model-v2", "harness": "opencode-v2", "variants": ["low"], "context_limit": 2000}],
                    "harnesses": [
                        {"id": "opencode", "label": "OpenCode"},
                        {"id": "opencode-v2", "label": "opencode v2"}
                    ]
                }))
            } else {
                Ok(json!({
                    "models": ["model-a"],
                    "catalog": [{"key": "model-a", "harness": "opencode", "variants": ["low"], "context_limit": 1000}],
                    "harnesses": [{"id": "opencode", "label": "OpenCode"}]
                }))
            }
        }
        "runs" => {
            let state = lock(shared);
            let runs: Vec<Value> = if let Some(runs) = state.runs_override.clone() {
                runs.iter()
                    .map(|snapshot| {
                        json!({
                            "run": snapshot["run"],
                            "state": snapshot["state"],
                            "owner": snapshot["owner"],
                            "harness": snapshot["harness"],
                            "workspace": snapshot["workspace"],
                            "session": snapshot["session"],
                            "background": snapshot["background"],
                            "created_at": snapshot["created_at"],
                            "updated_at": snapshot["updated_at"],
                            "error": snapshot["error"],
                        })
                    })
                    .collect()
            } else {
                state
                    .run_order
                    .iter()
                    .filter_map(|run| state.runs.get(run))
                    .map(|snapshot| {
                        json!({
                            "run": snapshot["run"],
                            "state": snapshot["state"],
                            "owner": snapshot["owner"],
                            "harness": snapshot["harness"],
                            "workspace": snapshot["workspace"],
                            "model": snapshot["model"],
                            "variant": snapshot["variant"],
                            "session": snapshot["session"],
                            "background": snapshot["background"],
                            "created_at": snapshot["created_at"],
                            "updated_at": snapshot["updated_at"],
                            "error": snapshot["error"],
                            "recovery_attempts": snapshot["recovery_attempts"],
                            "cancel_requested": snapshot["cancel_requested"],
                        })
                    })
                    .collect()
            };
            Ok(json!({"runs": runs}))
        }
        "run" => {
            let run = frame.get("run").and_then(Value::as_str).unwrap_or("");
            let state = lock(shared);
            if let Some(detail) = state.runs_override.as_ref().and_then(|runs| {
                runs.iter()
                    .find(|entry| entry.get("run").and_then(Value::as_str) == Some(run))
                    .cloned()
            }) {
                Ok(detail)
            } else {
                state
                    .runs
                    .get(run)
                    .cloned()
                    .ok_or_else(|| format!("not-found: run {run}"))
            }
        }
        "run-prompt" => {
            let mut state = lock(shared);
            state.next_run += 1;
            let id = format!("run-{}", state.next_run);
            let snapshot = json!({
                "run": id,
                "state": "running",
                "owner": "runtime",
                "harness": frame.get("harness").cloned().unwrap_or(json!("opencode")),
                "workspace": frame.get("workspace").cloned().unwrap_or(json!("/tmp/client-work")),
                "model": frame.get("model").cloned().unwrap_or(Value::Null),
                "variant": frame.get("variant").cloned().unwrap_or(Value::Null),
                "session": frame.get("session").cloned().unwrap_or(json!("s-new")),
                "background": frame.get("background").cloned().unwrap_or(json!(false)),
                "created_at": 10,
                "updated_at": 20,
                "result": null,
                "error": null,
                "recovery_attempts": 0,
                "cancel_requested": false,
                "accepted": true,
                "sent": true,
                "last_progress": null
            });
            state.runs.insert(id.clone(), snapshot);
            state.run_order.push(id.clone());
            Ok(json!({"run": id, "state": "running"}))
        }
        "cancel" => {
            let run = frame.get("run").and_then(Value::as_str).unwrap_or("");
            let mut state = lock(shared);
            let Some(snapshot) = state.runs.get_mut(run) else {
                return send_answer(tx, id, Err(format!("not-found: run {run}")));
            };
            snapshot["state"] = json!("cancelled");
            snapshot["cancel_requested"] = json!(true);
            snapshot["error"] = json!("cancelled by client");
            Ok(json!({"run": run, "cancelled": true, "state": "cancelled"}))
        }
        "subscribe" => {
            let subscription = frame
                .get("subscription")
                .cloned()
                .unwrap_or_else(|| json!(id.map(|value| value.to_string()).unwrap_or_default()));
            let mut entry = frame.clone();
            entry["subscription"] = subscription.clone();
            let mut state = lock(shared);
            if let Some(list) = state.subscriptions.get_mut(&conn_id) {
                list.retain(|existing| existing.get("subscription") != Some(&subscription));
                list.push(entry);
            }
            Ok(json!({"subscription": subscription}))
        }
        "unsubscribe" => {
            let subscription = frame.get("subscription").cloned().unwrap_or(Value::Null);
            let mut state = lock(shared);
            if let Some(list) = state.subscriptions.get_mut(&conn_id) {
                list.retain(|entry| entry.get("subscription") != Some(&subscription));
            }
            Ok(json!({"subscription": subscription, "unsubscribed": true}))
        }
        "gui-reply" => {
            let correlation = frame
                .get("correlation")
                .and_then(Value::as_str)
                .unwrap_or("");
            if correlation.is_empty() {
                Err("invalid: correlation is required".into())
            } else if frame.get("result").is_none() && frame.get("error").is_none() {
                Err("invalid: gui-reply requires result or error".into())
            } else {
                Ok(json!({"correlation": correlation, "acknowledged": true}))
            }
        }
        "harness" => {
            let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
            let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
            if let Some(error) = lock(shared).harness_errors.get(method).cloned() {
                return send_answer(tx, id, Err(error));
            }
            if let Some(response) = lock(shared).harness_responses.get(method).cloned() {
                return send_answer(tx, id, Ok(response));
            }
            match method {
                "transcript" => {
                    let messages = lock(shared).transcript_messages.clone();
                    if messages.is_empty() {
                        Ok(json!({"messages": [{
                            "message": {"id": "m-1", "session": "s-1", "role": "assistant"},
                            "parts": [{"id": "p-1", "payload": {"kind": "text", "text": "canned"}}]
                        }]}))
                    } else {
                        Ok(json!({"messages": messages}))
                    }
                }
                "sessions" => Ok(json!({"sessions": [{
                    "id": "s-1",
                    "session": "s-1",
                    "session_id": "s-1",
                    "title": "Client chat",
                    "harness": "opencode",
                    "workspace": "/tmp/client-work",
                    "ownership": "runtime",
                    "running": false
                }]})),
                "session" => Ok(json!({
                    "id": params.get("session").and_then(Value::as_str).unwrap_or("s-1"),
                    "session": params.get("session").and_then(Value::as_str).unwrap_or("s-1"),
                    "session_id": params.get("session").and_then(Value::as_str).unwrap_or("s-1"),
                    "title": "Client chat",
                    "harness": "opencode",
                    "ownership": "runtime",
                    "running": false
                })),
                "metadata" => Ok(json!({"harnesses": [{
                    "id": "opencode", "label": "OpenCode", "enabled": true,
                    "available": true, "state": "stopped"
                }]})),
                "agents" => Ok(json!({"agents": [{
                    "name": "build", "mode": "primary", "hidden": false
                }]})),
                "permissions" => Ok(json!({"permissions": [{
                    "id": "perm-1",
                    "session": params.get("session").cloned().unwrap_or(json!("s-1")),
                    "action": "bash",
                    "resources": ["ls"],
                    "message": "Allow?"
                }]})),
                "forms" => Ok(json!({"forms": [{
                    "id": "form-1",
                    "session": params.get("session").cloned().unwrap_or(json!("s-1")),
                    "title": "Proceed?",
                    "fields": []
                }]})),
                "reply_permission" | "reply_form" | "send_prompt" | "create" | "start" | "stop"
                | "delete" => Ok(json!({})),
                _ => Ok(json!({})),
            }
        }
        other => Err(format!("invalid: unknown command: {other}")),
    };
    if command != "ping" || !lock(shared).silent_ping {
        send_answer(tx, id, result);
    }
}
