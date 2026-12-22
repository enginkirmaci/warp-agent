//! Read/query commands for `warp-agent-cli` (and dispatch to the action
//! subcommands `workspace open`, `chat new`, `harness start/stop/call`).
//!
//! The read implementations here open one authenticated protocol-4 connection
//! to an already-running host. They never start a host, create a lock/log/data
//! file, or launch a UI themselves; the connected host owns all state. The
//! action subcommands are delegated to the sibling `actions` module, which
//! owns the auto-start policy. Two explicit read queries can make the host do
//! more work:
//! - `models` may start the harness and rewrite the host model cache on a
//!   cache miss, an empty catalog, or `--refresh`;
//! - `chat show` may start that session's harness through the harness
//!   namespace, and the host may persist its child record.
//!
//! `status`, `runs`, `workspace list`, `chat list`, `harness list` and
//! `harness health` do not start a host or harness; their tests snapshot state
//! to prove it. Typed JSON and human output come from `warp_agent_core::query`.

use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use warp_agent_core::client::{DoorClient, DoorClientError};
use warp_agent_core::paths::AppPaths;
use warp_agent_core::query::{
    self, ChatEntry, ChatShowReport, ChatsReport, HarnessHealthView, HarnessesReport, ModelsReport,
    RunSnapshot, RunsReport, StatusReport, WorkspacesReport,
};

use super::{PROGRAM, command_help, parse_json_flag};

pub(crate) const READ_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const READ_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const NOT_RUNNING: &str = "Warp Agent is not running (run `warp-agent-cli start`)";

const STATUS_USAGE: &str = "Usage: warp-agent-cli status [--json]\n\nRead-only host snapshot: protocol, endpoint, pid, GUI attachment, workspaces/sessions, enabled harnesses and runtime run summary. Never starts a host.\n";

const MODELS_USAGE: &str = "Usage: warp-agent-cli models [--harness ID] [--refresh] [--json]\n\nRead model catalogs through the running host; never starts the host itself. Omitted --harness lists enabled harness catalogs. The connected host may start the harness and rewrite its model cache on a cache miss, an empty catalog or --refresh; --refresh is forwarded and the door requires --harness (otherwise `invalid: refresh requires a harness`, exit 1).\n";

const RUNS_USAGE: &str = "Usage: warp-agent-cli runs [--limit N] [--json]\n       warp-agent-cli runs show <RUN> [--json]\n\nList durable runs newest-first (default limit 20; --limit 0 lists all), or show one run snapshot. Summaries never contain prompts or transcripts; `runs show` may include a completed result. Read-only: never starts a host.\n";

pub(crate) const WORKSPACE_USAGE: &str = "Usage: warp-agent-cli workspace list [--json]\n       warp-agent-cli workspace open <PATH> [--json]\n\nList durable runtime workspaces from host status (passive): folders used by runtime sessions or runs, not every folder shown in a GUI sidebar. GUI-only folders in `ui.json` appear after a runtime session/run uses them; `workspace open` opens a folder in the attached GUI only and does not register it with the runtime. `workspace open` auto-starts the host, requires an attached GUI (`gui-required:` otherwise) and never launches the GUI.\n";

pub(crate) const CHAT_USAGE: &str = "Usage: warp-agent-cli chat list [--harness ID] [--json]\n       warp-agent-cli chat show <SESSION> [--json]\n       warp-agent-cli chat new --workspace PATH|general [--prefill TEXT] [--auto-send] [--harness ID] [--model M] [--variant V] [--json]\n\nList runtime-owned chats (external/unmanaged and hidden background sessions are excluded), show one session's metadata and bounded transcript, or ask an attached GUI to open a new chat. `chat new` auto-starts the host, requires an attached GUI (`gui-required:` otherwise) and never launches the GUI. `chat show` may cause the connected host to start that session's harness; the transcript is fetched from the door and then bounded to the newest 200 messages. Only explicit `chat show` prints transcript messages.\n";

pub(crate) const HARNESS_USAGE: &str = "Usage: warp-agent-cli harness list [--json]\n       warp-agent-cli harness health <ID> [--json]\n       warp-agent-cli harness start <ID> [--json]\n       warp-agent-cli harness stop <ID> [--json]\n       warp-agent-cli harness call <METHOD> [--params JSON] [--json]\n\nList enabled harnesses, show one harness's metadata/health, start/attach a harness (`harness start` auto-starts the host), stop/detach one (passive) or make a low-level harness-namespace call (passive; `--params` must be a JSON object). `harness list`, `health`, `stop` and `call` never start a host; list/health never start a harness either.\n";

pub(crate) fn read_usage(message: &str, usage: &str) -> std::process::ExitCode {
    eprintln!("{PROGRAM}: {message}");
    eprint!("{usage}");
    std::process::ExitCode::from(2)
}

pub(crate) fn duplicate(flag: &str, usage: &str) -> std::process::ExitCode {
    read_usage(&format!("duplicate flag `{flag}`"), usage)
}

pub(crate) fn flag_value(
    rest: &[String],
    index: &mut usize,
    flag: &str,
    usage: &str,
) -> Result<String, std::process::ExitCode> {
    *index += 1;
    let Some(value) = rest.get(*index) else {
        return Err(read_usage(&format!("{flag} needs a value"), usage));
    };
    let trimmed = value.trim();
    if trimmed.is_empty() || (trimmed.starts_with('-') && trimmed != "-") {
        return Err(read_usage(&format!("{flag} needs a value"), usage));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn connect_readonly() -> Result<DoorClient, std::process::ExitCode> {
    match DoorClient::connect_in(&AppPaths::config_dir(), READ_CONNECT_TIMEOUT) {
        Ok(client) => Ok(client),
        Err(DoorClientError::NotRunning) => {
            eprintln!("{NOT_RUNNING}");
            Err(std::process::ExitCode::FAILURE)
        }
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            Err(std::process::ExitCode::FAILURE)
        }
    }
}

pub(crate) fn request(
    client: &mut DoorClient,
    command: &str,
    params: Value,
) -> Result<Value, std::process::ExitCode> {
    match client.request(command, params, READ_REQUEST_TIMEOUT) {
        Ok(answer) => Ok(answer),
        Err(DoorClientError::NotRunning) => {
            eprintln!("{NOT_RUNNING}");
            Err(std::process::ExitCode::FAILURE)
        }
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            Err(std::process::ExitCode::FAILURE)
        }
    }
}

pub(crate) fn request_harness(
    client: &mut DoorClient,
    method: &str,
    params: Value,
) -> Result<Value, std::process::ExitCode> {
    request(
        client,
        "harness",
        json!({"method": method, "params": params}),
    )
}

pub(crate) fn print_json<T: Serialize>(value: &T) -> std::process::ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{PROGRAM}: cannot serialize the report: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

pub(crate) fn query_error(error: String) -> std::process::ExitCode {
    eprintln!("{PROGRAM}: {error}");
    std::process::ExitCode::FAILURE
}

pub fn status_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, STATUS_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let json = match parse_json_flag("status", rest, STATUS_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let value = match request(&mut client, "status", json!({})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report = match query::status_report(client.port(), value) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    print_status_human(&report);
    std::process::ExitCode::SUCCESS
}

fn print_status_human(report: &StatusReport) {
    println!("endpoint: {}", report.endpoint);
    println!("protocol: {}", report.protocol);
    if let Some(pid) = report.pid {
        println!("pid: {pid}");
    }
    println!("gui_attached: {}", report.gui_attached);
    println!("workspaces: {}", report.workspaces.len());
    for workspace in &report.workspaces {
        println!(
            "  {} ({}) general={} connected={} running={} sessions={}",
            workspace.path,
            workspace.name,
            workspace.general,
            workspace.connected,
            workspace.running,
            workspace.sessions.len()
        );
        for session in &workspace.sessions {
            println!(
                "    chat {} harness={} running={} ownership={} title={}",
                session.id, session.harness, session.running, session.ownership, session.title
            );
        }
    }
    println!("harnesses: {}", report.harnesses.len());
    for harness in &report.harnesses {
        println!(
            "  {} state={} connection={} enabled={} available={} executable={}",
            harness.id,
            harness.state,
            harness.connection,
            harness.enabled,
            harness.available,
            harness.executable
        );
    }
    println!(
        "runs: total={} active={} queued={} running={} waiting={} completed={} failed={} cancelled={} interrupted={}",
        report.runs.total,
        report.runs.active,
        report.runs.queued,
        report.runs.running,
        report.runs.waiting,
        report.runs.completed,
        report.runs.failed,
        report.runs.cancelled,
        report.runs.interrupted
    );
}

pub fn models_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, MODELS_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let mut json = false;
    let mut refresh = false;
    let mut harness: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if json {
                    return duplicate("--json", MODELS_USAGE);
                }
                json = true;
            }
            "--refresh" => {
                if refresh {
                    return duplicate("--refresh", MODELS_USAGE);
                }
                refresh = true;
            }
            "--harness" => {
                if harness.is_some() {
                    return duplicate("--harness", MODELS_USAGE);
                }
                match flag_value(rest, &mut index, "--harness", MODELS_USAGE) {
                    Ok(value) => harness = Some(value),
                    Err(code) => return code,
                }
            }
            other => {
                return read_usage(
                    &format!("unexpected argument `{other}` for models"),
                    MODELS_USAGE,
                );
            }
        }
        index += 1;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let mut params = serde_json::Map::new();
    if let Some(harness) = &harness {
        params.insert("harness".into(), json!(harness));
    }
    if refresh {
        params.insert("refresh".into(), json!(true));
    }
    let value = match request(&mut client, "models", Value::Object(params)) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: ModelsReport = match query::models_report(value) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    print_models_human(&report);
    std::process::ExitCode::SUCCESS
}

fn print_models_human(report: &ModelsReport) {
    println!(
        "harnesses: {}",
        report
            .harnesses
            .iter()
            .map(|harness| format!("{}({})", harness.id, harness.label))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("models: {}", report.models.len());
    if report.catalog.is_empty() {
        for model in &report.models {
            println!("  {model}");
        }
        return;
    }
    for model in &report.catalog {
        if model.variants.is_empty() {
            println!(
                "  {}  harness={}  context_limit={}",
                model.key, model.harness, model.context_limit
            );
        } else {
            println!(
                "  {}  harness={}  variants={}  context_limit={}",
                model.key,
                model.harness,
                model.variants.join(","),
                model.context_limit
            );
        }
    }
}

pub fn runs_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, RUNS_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let mut json = false;
    let mut limit: Option<u64> = None;
    let mut show = false;
    let mut run: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        match arg {
            "--json" => {
                if json {
                    return duplicate("--json", RUNS_USAGE);
                }
                json = true;
            }
            "--limit" => {
                if show || limit.is_some() {
                    return read_usage(
                        "--limit is only valid for `runs`, not `runs show`",
                        RUNS_USAGE,
                    );
                }
                let value = match flag_value(rest, &mut index, "--limit", RUNS_USAGE) {
                    Ok(value) => value,
                    Err(code) => return code,
                };
                match value.parse::<u64>() {
                    Ok(parsed) => limit = Some(parsed),
                    Err(_) => {
                        return read_usage(
                            &format!("--limit `{value}` is not a non-negative integer"),
                            RUNS_USAGE,
                        );
                    }
                }
            }
            "show" if !show && run.is_none() => {
                if limit.is_some() {
                    return read_usage("runs show does not accept --limit", RUNS_USAGE);
                }
                show = true;
            }
            other if show && run.is_none() && !other.starts_with('-') => {
                let trimmed = other.trim();
                if trimmed.is_empty() {
                    return read_usage("runs show needs a non-empty run id", RUNS_USAGE);
                }
                run = Some(trimmed.to_string());
            }
            other => {
                return read_usage(
                    &format!("unexpected argument `{other}` for runs"),
                    RUNS_USAGE,
                );
            }
        }
        index += 1;
    }
    if show {
        let Some(run) = run else {
            return read_usage("runs show needs a run id", RUNS_USAGE);
        };
        return runs_show(&run, json);
    }
    if run.is_some() {
        return read_usage("runs accepts only `show <RUN>` or list flags", RUNS_USAGE);
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let params = match limit {
        Some(limit) => json!({"limit": limit}),
        None => json!({}),
    };
    let value = match request(&mut client, "runs", params) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: RunsReport = match query::runs_report(value) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    print_runs_human(&report);
    std::process::ExitCode::SUCCESS
}

fn runs_show(run: &str, json: bool) -> std::process::ExitCode {
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let value = match request(&mut client, "run", json!({"run": run})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let snapshot: RunSnapshot = match query::run_snapshot_report(value) {
        Ok(snapshot) => snapshot,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&snapshot);
    }
    print_run_snapshot_human(&snapshot);
    std::process::ExitCode::SUCCESS
}

fn print_runs_human(report: &RunsReport) {
    println!("runs: {} (newest first)", report.runs.len());
    for run in &report.runs {
        let mut line = format!(
            "{}  state={}  harness={}  workspace={}  created={}  updated={}",
            run.run,
            run.state,
            run.harness,
            run.workspace.as_deref().unwrap_or("-"),
            run.created_at,
            run.updated_at
        );
        if let Some(model) = &run.model {
            line.push_str(&format!("  model={model}"));
        }
        if let Some(variant) = &run.variant {
            line.push_str(&format!("  variant={variant}"));
        }
        if let Some(session) = &run.session {
            line.push_str(&format!("  session={session}"));
        }
        if run.background {
            line.push_str("  background=true");
        }
        if let Some(error) = &run.error {
            line.push_str(&format!("  error={error}"));
        }
        println!("{line}");
    }
}

fn print_run_snapshot_human(snapshot: &RunSnapshot) {
    println!("run: {}", snapshot.run);
    println!("state: {}", snapshot.state);
    println!("owner: {}", snapshot.owner);
    println!("harness: {}", snapshot.harness);
    println!(
        "workspace: {}",
        snapshot.workspace.as_deref().unwrap_or("-")
    );
    if let Some(model) = &snapshot.model {
        println!("model: {model}");
    }
    if let Some(variant) = &snapshot.variant {
        println!("variant: {variant}");
    }
    if let Some(session) = &snapshot.session {
        println!("session: {session}");
    }
    println!("background: {}", snapshot.background);
    println!("created_at: {}", snapshot.created_at);
    println!("updated_at: {}", snapshot.updated_at);
    println!("recovery_attempts: {}", snapshot.recovery_attempts);
    println!("cancel_requested: {}", snapshot.cancel_requested);
    println!("accepted: {}", snapshot.accepted);
    println!("sent: {}", snapshot.sent);
    if let Some(progress) = &snapshot.last_progress {
        println!("last_progress: {progress}");
    }
    if let Some(result) = &snapshot.result {
        println!("result: {result}");
    }
    if let Some(error) = &snapshot.error {
        println!("error: {error}");
    }
}

pub fn workspace_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, WORKSPACE_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let Some(subcommand) = rest.first() else {
        return read_usage("workspace needs `list` or `open <PATH>`", WORKSPACE_USAGE);
    };
    if subcommand == "open" {
        return super::actions::workspace_open(&rest[1..]);
    }
    if subcommand != "list" {
        return read_usage(
            &format!("unknown workspace command `{subcommand}`"),
            WORKSPACE_USAGE,
        );
    }
    let json = match parse_json_flag("workspace list", &rest[1..], WORKSPACE_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let value = match request(&mut client, "status", json!({})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let status = match query::status_report(client.port(), value) {
        Ok(status) => status,
        Err(error) => return query_error(error),
    };
    let report: WorkspacesReport = query::workspaces_report(&status);
    if json {
        return print_json(&report);
    }
    println!("workspaces: {}", report.workspaces.len());
    for workspace in &report.workspaces {
        println!(
            "{}  ({})  general={}  connected={}  running={}  sessions={}",
            workspace.path,
            workspace.name,
            workspace.general,
            workspace.connected,
            workspace.running,
            workspace.sessions.len()
        );
    }
    std::process::ExitCode::SUCCESS
}

pub fn chat_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, CHAT_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let Some(subcommand) = rest.first() else {
        return read_usage(
            "chat needs `list`, `show <SESSION>` or `new --workspace <PATH|general>`",
            CHAT_USAGE,
        );
    };
    match subcommand.as_str() {
        "list" => chat_list(&rest[1..]),
        "show" => chat_show(&rest[1..]),
        "new" => super::actions::chat_new(&rest[1..]),
        other => read_usage(&format!("unknown chat command `{other}`"), CHAT_USAGE),
    }
}

fn chat_list(rest: &[String]) -> std::process::ExitCode {
    let mut json = false;
    let mut harness: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if json {
                    return duplicate("--json", CHAT_USAGE);
                }
                json = true;
            }
            "--harness" => {
                if harness.is_some() {
                    return duplicate("--harness", CHAT_USAGE);
                }
                match flag_value(rest, &mut index, "--harness", CHAT_USAGE) {
                    Ok(value) => harness = Some(value),
                    Err(code) => return code,
                }
            }
            other => {
                return read_usage(
                    &format!("unexpected argument `{other}` for chat list"),
                    CHAT_USAGE,
                );
            }
        }
        index += 1;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    if let Some(harness_id) = &harness {
        // The read-only health method validates enabled/unknown/disabled ids
        // with the door's canonical error prefixes and never starts a harness.
        if let Err(code) = request_harness(&mut client, "health", json!({"harness": harness_id})) {
            return code;
        }
    }
    let params = match &harness {
        Some(harness) => json!({"harness": harness}),
        None => json!({}),
    };
    let value = match request_harness(&mut client, "sessions", params) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: ChatsReport = match query::chats_report(value) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    println!("chats: {}", report.chats.len());
    for chat in &report.chats {
        println!(
            "{}  harness={}  workspace={}  running={}  title={}",
            chat.id,
            chat.harness,
            chat.workspace.as_deref().unwrap_or("-"),
            chat.running,
            chat.title
        );
    }
    std::process::ExitCode::SUCCESS
}

fn chat_show(rest: &[String]) -> std::process::ExitCode {
    let mut json = false;
    let mut session: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        match arg {
            "--json" => {
                if json {
                    return duplicate("--json", CHAT_USAGE);
                }
                json = true;
            }
            other if !other.starts_with('-') && session.is_none() => {
                let trimmed = other.trim();
                if trimmed.is_empty() {
                    return read_usage("chat show needs a non-empty session id", CHAT_USAGE);
                }
                session = Some(trimmed.to_string());
            }
            other => {
                return read_usage(
                    &format!("unexpected argument `{other}` for chat show"),
                    CHAT_USAGE,
                );
            }
        }
        index += 1;
    }
    let Some(session) = session else {
        return read_usage("chat show needs a session id", CHAT_USAGE);
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let metadata = match request_harness(&mut client, "session", json!({"session": session})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let metadata: ChatEntry = match query::session_report(metadata) {
        Ok(metadata) => metadata,
        Err(error) => return query_error(error),
    };
    let transcript = match request_harness(
        &mut client,
        "transcript",
        json!({"session": session, "harness": metadata.harness}),
    ) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: ChatShowReport = match query::chat_show_report(metadata, transcript) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    print_chat_show_human(&report);
    std::process::ExitCode::SUCCESS
}

fn message_text(message: &Value) -> String {
    let mut pieces = Vec::new();
    if let Some(parts) = message.get("parts").and_then(Value::as_array) {
        for part in parts {
            let Some(payload) = part.get("payload") else {
                continue;
            };
            match payload.get("kind").and_then(Value::as_str) {
                Some("text") | Some("reasoning") => {
                    if let Some(text) = payload.get("text").and_then(Value::as_str) {
                        pieces.push(text.to_string());
                    }
                }
                Some("tool") => {
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let state = payload
                        .get("state")
                        .and_then(|state| state.get("kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    pieces.push(format!("[tool {name} {state}]"));
                }
                Some("file") => {
                    if let Some(filename) = payload.get("filename").and_then(Value::as_str) {
                        pieces.push(format!("[file {filename}]"));
                    }
                }
                _ => {}
            }
        }
    }
    if pieces.is_empty() {
        if let Some(error) = message
            .get("message")
            .and_then(|message| message.get("error"))
            .and_then(Value::as_str)
        {
            return format!("[error {error}]");
        }
        return "[no text]".into();
    }
    pieces.join(" ")
}

fn print_chat_show_human(report: &ChatShowReport) {
    println!("session: {}", report.id);
    println!("title: {}", report.title);
    println!("harness: {}", report.harness);
    println!("workspace: {}", report.workspace.as_deref().unwrap_or("-"));
    println!("running: {}", report.running);
    println!("ownership: {}", report.ownership);
    println!(
        "transcript: {} message(s), showing {} (truncated={})",
        report.message_count, report.shown_messages, report.truncated
    );
    for message in &report.messages {
        let role = message
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let id = message
            .get("message")
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        println!("[{role}] {id}: {}", message_text(message));
    }
    if report.truncated {
        println!(
            "transcript truncated to the newest {} of {} messages",
            report.shown_messages, report.message_count
        );
    }
}

pub fn harness_command(rest: &[String]) -> std::process::ExitCode {
    if command_help(rest, HARNESS_USAGE) {
        return std::process::ExitCode::SUCCESS;
    }
    let Some(subcommand) = rest.first() else {
        return read_usage(
            "harness needs `list`, `health <ID>`, `start <ID>`, `stop <ID>` or `call <METHOD>`",
            HARNESS_USAGE,
        );
    };
    match subcommand.as_str() {
        "list" => harness_list(&rest[1..]),
        "health" => harness_health(&rest[1..]),
        "start" => super::actions::harness_start(&rest[1..]),
        "stop" => super::actions::harness_stop(&rest[1..]),
        "call" => super::actions::harness_call(&rest[1..]),
        other => read_usage(&format!("unknown harness command `{other}`"), HARNESS_USAGE),
    }
}

fn harness_list(rest: &[String]) -> std::process::ExitCode {
    let json = match parse_json_flag("harness list", rest, HARNESS_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let value = match request_harness(&mut client, "metadata", json!({})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: HarnessesReport = match query::harnesses_report(value) {
        Ok(report) => report,
        Err(error) => return query_error(error),
    };
    if json {
        return print_json(&report);
    }
    println!("harnesses: {}", report.harnesses.len());
    for harness in &report.harnesses {
        println!(
            "{}  label={}  state={}  connection={}  enabled={}  available={}  executable={}",
            harness.id,
            harness.label,
            harness.state,
            harness.connection,
            harness.enabled,
            harness.available,
            harness.executable
        );
        println!(
            "  capabilities={}",
            serde_json::to_string(&harness.capabilities).unwrap_or_else(|_| "{}".into())
        );
    }
    std::process::ExitCode::SUCCESS
}

fn harness_health(rest: &[String]) -> std::process::ExitCode {
    let mut json = false;
    let mut harness: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        match arg {
            "--json" => {
                if json {
                    return duplicate("--json", HARNESS_USAGE);
                }
                json = true;
            }
            other if !other.starts_with('-') && harness.is_none() => {
                let trimmed = other.trim();
                if trimmed.is_empty() {
                    return read_usage("harness health needs a non-empty id", HARNESS_USAGE);
                }
                harness = Some(trimmed.to_string());
            }
            other => {
                return read_usage(
                    &format!("unexpected argument `{other}` for harness health"),
                    HARNESS_USAGE,
                );
            }
        }
        index += 1;
    }
    let Some(harness_id) = harness else {
        return read_usage("harness health needs an id", HARNESS_USAGE);
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let health = match request_harness(&mut client, "health", json!({"harness": harness_id})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let metadata = match request_harness(&mut client, "metadata", json!({})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let report: HarnessHealthView =
        match query::harness_health_report(&harness_id, health, metadata) {
            Ok(report) => report,
            Err(error) => return query_error(error),
        };
    if json {
        return print_json(&report);
    }
    println!("harness: {}", report.id);
    println!("label: {}", report.label);
    println!("state: {}", report.state);
    if let Some(detail) = &report.detail {
        println!("detail: {detail}");
    }
    println!("connection: {}", report.connection);
    println!("enabled: {}", report.enabled);
    println!("available: {}", report.available);
    println!("executable: {}", report.executable);
    println!(
        "capabilities: {}",
        serde_json::to_string(&report.capabilities).unwrap_or_else(|_| "{}".into())
    );
    std::process::ExitCode::SUCCESS
}
