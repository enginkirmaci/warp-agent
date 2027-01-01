//! Action commands for `warp-agent-cli`: `run`, `cancel`, `workspace open`,
//! `chat new`, and the `harness start|stop|call` subcommands.
//!
//! Auto-start policy lives here: among action commands only `run`,
//! `workspace open`, `chat new` and `harness start` call the parent's
//! `ensure_host_started` helper before connecting. `cancel`, `harness stop`
//! and `harness call` use the passive
//! read client and never create host state. Usage is parsed before any
//! connection or side effect. The CLI never launches the GUI: `workspace open`
//! and `chat new` forward through the door and surface `gui-required:` when no
//! window is attached. A waiting `run` reconnects passively, requeries the
//! durable id, and resubmits with the same idempotency key only when the run
//! cannot be requeryied, so a dropped connection never creates a second turn.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use warp_agent_core::client::{DoorClient, DoorClientError};
use warp_agent_core::paths::AppPaths;
use warp_agent_core::query::RunSnapshot;

use super::PROGRAM;
use super::command_help;
use super::read::{
    CHAT_USAGE, HARNESS_USAGE, READ_CONNECT_TIMEOUT, READ_REQUEST_TIMEOUT, WORKSPACE_USAGE,
    connect_readonly, duplicate, flag_value, print_json, query_error, read_usage, request,
    request_harness,
};

const RUN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const RUN_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const RUN_USAGE: &str = "Usage: warp-agent-cli run --prompt TEXT [--workspace PATH|general] [--session SESSION] [--harness ID] [--model M] [--variant V] [--background] [--no-wait] [--json]\n\nSubmit a runtime-owned prompt turn through the door (new chat, or a follow-up with --session; external Flow sessions are refused by the door as invalid:). Auto-starts/ensures the host. --background hides the chat from GUI chat lists; --no-wait prints the accepted durable run id/state and exits 0 after acceptance. Default waits for a terminal state: human output is the final assistant text on completed (exit 0); failed/cancelled/interrupted states print state/error on stderr and exit 1. --json prints one snapshot document (or the acceptance object with --no-wait). If the connection drops while waiting, the CLI reconnects passively, requeries the durable run, and resubmits with the same idempotency key when needed; it never starts a second turn. Waits are bounded (300 s) with a named timeout error.\n";

const CANCEL_USAGE: &str = "Usage: warp-agent-cli cancel <RUN> [--json]\n\nCancel a durable run by id through the running host. Never auto-starts a host. The door cancel is reasserted and the CLI waits boundedly (60 s) for a pending cancel to reach a terminal state. Exit 0 only when the run is/ends cancelled; exit 1 for unknown ids, already-terminal non-cancelled states, refusals or timeout. JSON prints one report {run, state, cancelled, error?}; human output prints the same fields, with state/error errors on stderr.\n";

#[derive(Debug, Default)]
struct RunOptions {
    prompt: Option<String>,
    workspace: Option<String>,
    session: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    background: bool,
    no_wait: bool,
    json: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct RunAccepted {
    run: String,
    #[serde(default)]
    state: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CancelAnswer {
    #[serde(default)]
    run: String,
    state: String,
}

#[derive(Debug, Clone, Serialize)]
struct CancelReport {
    run: String,
    state: String,
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct HarnessActionReport {
    harness: String,
    action: &'static str,
    ok: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn ensure_action_host() -> Result<(), std::process::ExitCode> {
    match super::ensure_host_started() {
        Ok(_) => Ok(()),
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            Err(std::process::ExitCode::FAILURE)
        }
    }
}

fn text_flag_value(
    rest: &[String],
    index: &mut usize,
    flag: &str,
    usage: &str,
) -> Result<String, std::process::ExitCode> {
    *index += 1;
    let Some(value) = rest.get(*index) else {
        return Err(read_usage(&format!("{flag} needs a value"), usage));
    };
    if value.trim().is_empty() || (value.starts_with('-') && value != "-") {
        return Err(read_usage(&format!("{flag} needs a value"), usage));
    }
    Ok(value.clone())
}

fn positional_id(other: &str, usage: &str, what: &str) -> Result<String, std::process::ExitCode> {
    let trimmed = other.trim();
    if trimmed.is_empty() {
        return Err(read_usage(&format!("{what} needs a non-empty id"), usage));
    }
    Ok(trimmed.to_string())
}

/// A folder argument as the host must see it. `.` means this command's
/// directory, and the long-lived host runs in another one.
fn absolute_workspace(workspace: &str) -> String {
    let trimmed = workspace.trim();
    if trimmed.is_empty() || trimmed == "general" {
        return trimmed.to_string();
    }
    warp_agent_core::paths::absolute_folder(std::path::Path::new(trimmed))
        .to_string_lossy()
        .into_owned()
}

fn idempotency_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("cli-run-{}-{nanos}-{sequence}", std::process::id())
}

fn parse_run(rest: &[String]) -> Result<RunOptions, std::process::ExitCode> {
    let mut options = RunOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--prompt" => {
                if options.prompt.is_some() {
                    return Err(duplicate("--prompt", RUN_USAGE));
                }
                options.prompt = Some(text_flag_value(rest, &mut index, "--prompt", RUN_USAGE)?);
            }
            "--workspace" => {
                if options.workspace.is_some() {
                    return Err(duplicate("--workspace", RUN_USAGE));
                }
                options.workspace = Some(flag_value(rest, &mut index, "--workspace", RUN_USAGE)?);
            }
            "--session" => {
                if options.session.is_some() {
                    return Err(duplicate("--session", RUN_USAGE));
                }
                options.session = Some(flag_value(rest, &mut index, "--session", RUN_USAGE)?);
            }
            "--harness" => {
                if options.harness.is_some() {
                    return Err(duplicate("--harness", RUN_USAGE));
                }
                options.harness = Some(flag_value(rest, &mut index, "--harness", RUN_USAGE)?);
            }
            "--model" => {
                if options.model.is_some() {
                    return Err(duplicate("--model", RUN_USAGE));
                }
                options.model = Some(flag_value(rest, &mut index, "--model", RUN_USAGE)?);
            }
            "--variant" => {
                if options.variant.is_some() {
                    return Err(duplicate("--variant", RUN_USAGE));
                }
                options.variant = Some(flag_value(rest, &mut index, "--variant", RUN_USAGE)?);
            }
            "--background" => {
                if options.background {
                    return Err(duplicate("--background", RUN_USAGE));
                }
                options.background = true;
            }
            "--no-wait" => {
                if options.no_wait {
                    return Err(duplicate("--no-wait", RUN_USAGE));
                }
                options.no_wait = true;
            }
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", RUN_USAGE));
                }
                options.json = true;
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for run"),
                    RUN_USAGE,
                ));
            }
        }
        index += 1;
    }
    if options
        .prompt
        .as_deref()
        .is_none_or(|prompt| prompt.trim().is_empty())
    {
        return Err(read_usage("run needs --prompt TEXT", RUN_USAGE));
    }
    Ok(options)
}

fn run_params(options: &RunOptions, key: &str) -> Value {
    let mut params = Map::new();
    params.insert(
        "prompt".into(),
        json!(options.prompt.as_deref().expect("run prompt parsed")),
    );
    if let Some(workspace) = &options.workspace {
        params.insert("workspace".into(), json!(absolute_workspace(workspace)));
    }
    if let Some(session) = &options.session {
        params.insert("session".into(), json!(session));
    }
    if let Some(harness) = &options.harness {
        params.insert("harness".into(), json!(harness));
    }
    if let Some(model) = &options.model {
        params.insert("model".into(), json!(model));
    }
    if let Some(variant) = &options.variant {
        params.insert("variant".into(), json!(variant));
    }
    if options.background {
        params.insert("background".into(), json!(true));
    }
    params.insert("idempotency".into(), json!(key));
    Value::Object(params)
}

fn parse_accepted(value: Value) -> Result<RunAccepted, String> {
    let accepted: RunAccepted = serde_json::from_value(value)
        .map_err(|error| format!("invalid run-prompt answer: {error}"))?;
    if accepted.run.trim().is_empty() {
        return Err("invalid run-prompt answer: missing run id".into());
    }
    Ok(accepted)
}

fn parse_snapshot(value: Value) -> Result<RunSnapshot, String> {
    let snapshot: RunSnapshot =
        serde_json::from_value(value).map_err(|error| format!("invalid run snapshot: {error}"))?;
    if snapshot.run.trim().is_empty() || snapshot.state.trim().is_empty() {
        return Err("invalid run snapshot: missing run/state".into());
    }
    Ok(snapshot)
}

fn terminal_state(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "cancelled" | "interrupted")
}

fn connection_error(error: &DoorClientError) -> bool {
    matches!(
        error,
        DoorClientError::NotRunning
            | DoorClientError::AuthRefused
            | DoorClientError::Timeout { .. }
            | DoorClientError::Transport(_)
    )
}

fn sleep_poll(deadline: Instant) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        std::thread::sleep(RUN_POLL_INTERVAL.min(remaining));
    }
}

fn reconnect_timeout(what: &str, bound: Duration) -> std::process::ExitCode {
    eprintln!(
        "{PROGRAM}: timeout: {what} could not reconnect to the host within {}s",
        bound.as_secs()
    );
    std::process::ExitCode::FAILURE
}

fn wait_reconnect(
    deadline: Instant,
    what: &str,
    _bound: Duration,
) -> Result<DoorClient, std::process::ExitCode> {
    // Reconnect attempts are bounded by the overall wait and by a dedicated
    // reconnect window so a vanished host produces a prompt named timeout.
    let reconnect_deadline = deadline.min(Instant::now() + RECONNECT_TIMEOUT);
    loop {
        match DoorClient::connect_in(&AppPaths::config_dir(), READ_CONNECT_TIMEOUT) {
            Ok(client) => return Ok(client),
            Err(error) if connection_error(&error) && Instant::now() < reconnect_deadline => {
                sleep_poll(reconnect_deadline);
            }
            Err(error) if connection_error(&error) => {
                return Err(reconnect_timeout(what, RECONNECT_TIMEOUT));
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
    }
}

fn run_wait_timeout(
    run: &str,
    last: Option<&RunSnapshot>,
    bound: Duration,
) -> std::process::ExitCode {
    let detail = last
        .map(|snapshot| format!(" (last state: {})", snapshot.state))
        .unwrap_or_default();
    eprintln!(
        "{PROGRAM}: timeout: run {run} did not reach a terminal state within {}s{detail}",
        bound.as_secs()
    );
    std::process::ExitCode::FAILURE
}

fn submit_run(
    client: &mut DoorClient,
    params: &Value,
    deadline: Instant,
) -> Result<RunAccepted, std::process::ExitCode> {
    loop {
        if Instant::now() >= deadline {
            return Err(run_wait_timeout("submission", None, RUN_WAIT_TIMEOUT));
        }
        match client.request("run-prompt", params.clone(), READ_REQUEST_TIMEOUT) {
            Ok(value) => return parse_accepted(value).map_err(query_error),
            Err(error) if connection_error(&error) => {
                *client = wait_reconnect(deadline, "run submission", RUN_WAIT_TIMEOUT)?;
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
    }
}

fn resubmit_same(
    client: &mut DoorClient,
    params: &Value,
    deadline: Instant,
) -> Result<RunAccepted, std::process::ExitCode> {
    loop {
        if Instant::now() >= deadline {
            return Err(run_wait_timeout("submission", None, RUN_WAIT_TIMEOUT));
        }
        match client.request("run-prompt", params.clone(), READ_REQUEST_TIMEOUT) {
            Ok(value) => return parse_accepted(value).map_err(query_error),
            Err(error) if connection_error(&error) => {
                *client = wait_reconnect(deadline, "run submission", RUN_WAIT_TIMEOUT)?;
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
    }
}

enum Reconnected {
    Snapshot(Box<RunSnapshot>),
    Resubmitted(RunAccepted),
}

fn reconnect_and_requery(
    client: &mut DoorClient,
    run_id: &str,
    params: &Value,
    deadline: Instant,
) -> Result<Reconnected, std::process::ExitCode> {
    loop {
        if Instant::now() >= deadline {
            return Err(run_wait_timeout(run_id, None, RUN_WAIT_TIMEOUT));
        }
        let mut fresh = wait_reconnect(deadline, &format!("run {run_id}"), RUN_WAIT_TIMEOUT)?;
        match fresh.request("run", json!({"run": run_id}), READ_REQUEST_TIMEOUT) {
            Ok(value) => {
                let snapshot = parse_snapshot(value).map_err(query_error)?;
                *client = fresh;
                return Ok(Reconnected::Snapshot(Box::new(snapshot)));
            }
            Err(DoorClientError::Door(message)) if message.starts_with("not-found:") => {
                // The durable run is gone from this host (for example after a
                // restart): resubmit the original request with the same
                // idempotency key instead of creating an unrelated turn.
                match fresh.request("run-prompt", params.clone(), READ_REQUEST_TIMEOUT) {
                    Ok(value) => {
                        let accepted = parse_accepted(value).map_err(query_error)?;
                        *client = fresh;
                        return Ok(Reconnected::Resubmitted(accepted));
                    }
                    Err(error) if connection_error(&error) => sleep_poll(deadline),
                    Err(error) => {
                        eprintln!("{PROGRAM}: {error}");
                        return Err(std::process::ExitCode::FAILURE);
                    }
                }
            }
            Err(error) if connection_error(&error) => sleep_poll(deadline),
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
    }
}

fn finish_run(snapshot: RunSnapshot, json: bool) -> std::process::ExitCode {
    if json {
        let code = print_json(&snapshot);
        if code != std::process::ExitCode::SUCCESS {
            return code;
        }
    }
    if snapshot.state == "completed" {
        if !json && let Some(result) = snapshot.result.as_deref() {
            println!("{result}");
        }
        std::process::ExitCode::SUCCESS
    } else {
        let detail = snapshot
            .error
            .as_deref()
            .map(|error| format!(": {error}"))
            .unwrap_or_default();
        eprintln!("{PROGRAM}: run {} {}{detail}", snapshot.run, snapshot.state);
        std::process::ExitCode::FAILURE
    }
}

pub fn run_command(rest: &[String]) -> std::process::ExitCode {
    use std::process::ExitCode;
    if command_help(rest, RUN_USAGE) {
        return ExitCode::SUCCESS;
    }
    let options = match parse_run(rest) {
        Ok(options) => options,
        Err(code) => return code,
    };
    if let Err(code) = ensure_action_host() {
        return code;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let key = idempotency_key();
    let params = run_params(&options, &key);
    let deadline = Instant::now() + RUN_WAIT_TIMEOUT;
    let accepted = match submit_run(&mut client, &params, deadline) {
        Ok(accepted) => accepted,
        Err(code) => return code,
    };
    if options.no_wait {
        if options.json {
            return print_json(&accepted);
        }
        println!("run: {}", accepted.run);
        println!("state: {}", accepted.state);
        return ExitCode::SUCCESS;
    }
    let mut run_id = accepted.run;
    let mut last_snapshot: Option<RunSnapshot> = None;
    loop {
        if Instant::now() >= deadline {
            return run_wait_timeout(&run_id, last_snapshot.as_ref(), RUN_WAIT_TIMEOUT);
        }
        match client.request("run", json!({"run": run_id}), READ_REQUEST_TIMEOUT) {
            Ok(value) => {
                let snapshot = match parse_snapshot(value) {
                    Ok(snapshot) => snapshot,
                    Err(error) => return query_error(error),
                };
                if terminal_state(&snapshot.state) {
                    return finish_run(snapshot, options.json);
                }
                last_snapshot = Some(snapshot);
            }
            Err(error) if connection_error(&error) => {
                match reconnect_and_requery(&mut client, &run_id, &params, deadline) {
                    Ok(Reconnected::Snapshot(snapshot)) => {
                        let snapshot = *snapshot;
                        if terminal_state(&snapshot.state) {
                            return finish_run(snapshot, options.json);
                        }
                        last_snapshot = Some(snapshot);
                    }
                    Ok(Reconnected::Resubmitted(accepted)) => {
                        run_id = accepted.run;
                        last_snapshot = None;
                    }
                    Err(code) => return code,
                }
            }
            Err(DoorClientError::Door(message)) if message.starts_with("not-found:") => {
                match resubmit_same(&mut client, &params, deadline) {
                    Ok(accepted) => {
                        run_id = accepted.run;
                        last_snapshot = None;
                    }
                    Err(code) => return code,
                }
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return ExitCode::FAILURE;
            }
        }
        sleep_poll(deadline);
    }
}

#[derive(Debug, Default)]
struct CancelOptions {
    run: Option<String>,
    json: bool,
}

fn parse_cancel(rest: &[String]) -> Result<CancelOptions, std::process::ExitCode> {
    let mut options = CancelOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", CANCEL_USAGE));
                }
                options.json = true;
            }
            other if !other.starts_with('-') && options.run.is_none() => {
                options.run = Some(positional_id(other, CANCEL_USAGE, "cancel")?);
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for cancel"),
                    CANCEL_USAGE,
                ));
            }
        }
        index += 1;
    }
    if options.run.is_none() {
        return Err(read_usage("cancel needs a run id", CANCEL_USAGE));
    }
    Ok(options)
}

fn send_cancel(
    client: &mut DoorClient,
    run: &str,
    deadline: Instant,
) -> Result<CancelAnswer, std::process::ExitCode> {
    loop {
        if Instant::now() >= deadline {
            return Err(cancel_wait_timeout(run, None));
        }
        match client.request("cancel", json!({"run": run}), READ_REQUEST_TIMEOUT) {
            Ok(value) => {
                return serde_json::from_value(value)
                    .map_err(|error| query_error(format!("invalid cancel answer: {error}")));
            }
            Err(error) if connection_error(&error) => {
                *client = wait_reconnect(deadline, &format!("cancel {run}"), CANCEL_WAIT_TIMEOUT)?;
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
    }
}

fn cancel_wait_timeout(run: &str, last: Option<&RunSnapshot>) -> std::process::ExitCode {
    let detail = last
        .map(|snapshot| format!(" (last state: {})", snapshot.state))
        .unwrap_or_default();
    eprintln!(
        "{PROGRAM}: timeout: run {run} did not reach a terminal state within {}s{detail}",
        CANCEL_WAIT_TIMEOUT.as_secs()
    );
    std::process::ExitCode::FAILURE
}

fn cancel_report_from_snapshot(snapshot: &RunSnapshot) -> CancelReport {
    CancelReport {
        run: snapshot.run.clone(),
        state: snapshot.state.clone(),
        cancelled: snapshot.state == "cancelled",
        error: snapshot.error.clone(),
    }
}

fn finish_cancel(report: CancelReport, json: bool) -> std::process::ExitCode {
    if json {
        let code = print_json(&report);
        if code != std::process::ExitCode::SUCCESS {
            return code;
        }
    } else {
        println!("run: {}", report.run);
        println!("state: {}", report.state);
        println!("cancelled: {}", report.cancelled);
        if let Some(error) = &report.error {
            println!("error: {error}");
        }
    }
    if report.cancelled {
        std::process::ExitCode::SUCCESS
    } else {
        let detail = report
            .error
            .as_deref()
            .map(|error| format!(": {error}"))
            .unwrap_or_default();
        eprintln!(
            "{PROGRAM}: run {} did not end cancelled (state: {}){detail}",
            report.run, report.state
        );
        std::process::ExitCode::FAILURE
    }
}

fn wait_cancel_terminal(
    client: &mut DoorClient,
    run: &str,
    deadline: Instant,
) -> Result<RunSnapshot, std::process::ExitCode> {
    let mut last: Option<RunSnapshot> = None;
    loop {
        if Instant::now() >= deadline {
            return Err(cancel_wait_timeout(run, last.as_ref()));
        }
        match client.request("run", json!({"run": run}), READ_REQUEST_TIMEOUT) {
            Ok(value) => {
                let snapshot = parse_snapshot(value).map_err(query_error)?;
                if terminal_state(&snapshot.state) {
                    return Ok(snapshot);
                }
                last = Some(snapshot);
            }
            Err(error) if connection_error(&error) => {
                *client = wait_reconnect(deadline, &format!("cancel {run}"), CANCEL_WAIT_TIMEOUT)?;
            }
            Err(error) => {
                eprintln!("{PROGRAM}: {error}");
                return Err(std::process::ExitCode::FAILURE);
            }
        }
        sleep_poll(deadline);
    }
}

pub fn cancel_command(rest: &[String]) -> std::process::ExitCode {
    use std::process::ExitCode;
    if command_help(rest, CANCEL_USAGE) {
        return ExitCode::SUCCESS;
    }
    let options = match parse_cancel(rest) {
        Ok(options) => options,
        Err(code) => return code,
    };
    let run = options.run.expect("cancel run parsed");
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let deadline = Instant::now() + CANCEL_WAIT_TIMEOUT;
    let answer = match send_cancel(&mut client, &run, deadline) {
        Ok(answer) => answer,
        Err(code) => return code,
    };
    let run_id = if answer.run.trim().is_empty() {
        run
    } else {
        answer.run
    };
    if terminal_state(&answer.state) {
        let cancelled = answer.state == "cancelled";
        return finish_cancel(
            CancelReport {
                run: run_id,
                state: answer.state,
                cancelled,
                error: None,
            },
            options.json,
        );
    }
    // A pending cancel is bounded to a terminal state by polling the durable
    // run; never auto-start the host if the connection drops.
    let snapshot = match wait_cancel_terminal(&mut client, &run_id, deadline) {
        Ok(snapshot) => snapshot,
        Err(code) => return code,
    };
    finish_cancel(cancel_report_from_snapshot(&snapshot), options.json)
}

fn answer_payload(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
        object.remove("ok");
    }
    value
}

fn output_ui_result(value: Value, json: bool, fallback: &str) -> std::process::ExitCode {
    let value = answer_payload(value);
    if json {
        return print_json(&value);
    }
    print_value_human(&value, fallback);
    std::process::ExitCode::SUCCESS
}

fn render_human_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "-".to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "?".into()),
    }
}

fn print_value_human(value: &Value, fallback: &str) {
    if let Some(object) = value.as_object() {
        if object.is_empty() {
            println!("{fallback}");
            return;
        }
        for (key, value) in object {
            println!("{key}: {}", render_human_value(value));
        }
    } else {
        println!("{}", render_human_value(value));
    }
}

#[derive(Debug, Default)]
struct WorkspaceOpenOptions {
    path: Option<String>,
    json: bool,
}

fn parse_workspace_open(rest: &[String]) -> Result<WorkspaceOpenOptions, std::process::ExitCode> {
    let mut options = WorkspaceOpenOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", WORKSPACE_USAGE));
                }
                options.json = true;
            }
            other if !other.starts_with('-') && options.path.is_none() => {
                let trimmed = other.trim();
                if trimmed.is_empty() {
                    return Err(read_usage(
                        "workspace open needs a non-empty path",
                        WORKSPACE_USAGE,
                    ));
                }
                options.path = Some(trimmed.to_string());
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for workspace open"),
                    WORKSPACE_USAGE,
                ));
            }
        }
        index += 1;
    }
    if options.path.is_none() {
        return Err(read_usage("workspace open needs a path", WORKSPACE_USAGE));
    }
    Ok(options)
}

pub fn workspace_open(rest: &[String]) -> std::process::ExitCode {
    let options = match parse_workspace_open(rest) {
        Ok(options) => options,
        Err(code) => return code,
    };
    if let Err(code) = ensure_action_host() {
        return code;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let path = options.path.expect("workspace path parsed");
    let path = absolute_workspace(&path);
    let value = match request(&mut client, "open-workspace", json!({"path": path})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    output_ui_result(value, options.json, "workspace opened")
}

#[derive(Debug, Default)]
struct ChatNewOptions {
    workspace: Option<String>,
    prefill: Option<String>,
    auto_send: bool,
    harness: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    json: bool,
}

fn parse_chat_new(rest: &[String]) -> Result<ChatNewOptions, std::process::ExitCode> {
    let mut options = ChatNewOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--workspace" => {
                if options.workspace.is_some() {
                    return Err(duplicate("--workspace", CHAT_USAGE));
                }
                options.workspace = Some(flag_value(rest, &mut index, "--workspace", CHAT_USAGE)?);
            }
            "--prefill" => {
                if options.prefill.is_some() {
                    return Err(duplicate("--prefill", CHAT_USAGE));
                }
                options.prefill = Some(text_flag_value(rest, &mut index, "--prefill", CHAT_USAGE)?);
            }
            "--auto-send" => {
                if options.auto_send {
                    return Err(duplicate("--auto-send", CHAT_USAGE));
                }
                options.auto_send = true;
            }
            "--harness" => {
                if options.harness.is_some() {
                    return Err(duplicate("--harness", CHAT_USAGE));
                }
                options.harness = Some(flag_value(rest, &mut index, "--harness", CHAT_USAGE)?);
            }
            "--model" => {
                if options.model.is_some() {
                    return Err(duplicate("--model", CHAT_USAGE));
                }
                options.model = Some(flag_value(rest, &mut index, "--model", CHAT_USAGE)?);
            }
            "--variant" => {
                if options.variant.is_some() {
                    return Err(duplicate("--variant", CHAT_USAGE));
                }
                options.variant = Some(flag_value(rest, &mut index, "--variant", CHAT_USAGE)?);
            }
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", CHAT_USAGE));
                }
                options.json = true;
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for chat new"),
                    CHAT_USAGE,
                ));
            }
        }
        index += 1;
    }
    if options.workspace.is_none() {
        return Err(read_usage(
            "chat new needs --workspace PATH|general",
            CHAT_USAGE,
        ));
    }
    Ok(options)
}

pub fn chat_new(rest: &[String]) -> std::process::ExitCode {
    let options = match parse_chat_new(rest) {
        Ok(options) => options,
        Err(code) => return code,
    };
    if let Err(code) = ensure_action_host() {
        return code;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let mut params = Map::new();
    params.insert(
        "workspace".into(),
        json!(absolute_workspace(
            options.workspace.as_deref().expect("chat workspace parsed")
        )),
    );
    if let Some(prefill) = &options.prefill {
        params.insert("prefill".into(), json!(prefill));
    }
    if options.auto_send {
        params.insert("auto_send".into(), json!(true));
    }
    if let Some(harness) = &options.harness {
        params.insert("harness".into(), json!(harness));
    }
    if let Some(model) = &options.model {
        params.insert("model".into(), json!(model));
    }
    if let Some(variant) = &options.variant {
        params.insert("variant".into(), json!(variant));
    }
    let value = match request(&mut client, "new-chat", Value::Object(params)) {
        Ok(value) => value,
        Err(code) => return code,
    };
    output_ui_result(value, options.json, "chat created")
}

#[derive(Debug, Default)]
struct HarnessActionOptions {
    harness: Option<String>,
    json: bool,
}

fn parse_harness_action(
    rest: &[String],
    usage: &str,
    action: &str,
) -> Result<HarnessActionOptions, std::process::ExitCode> {
    let mut options = HarnessActionOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", usage));
                }
                options.json = true;
            }
            other if !other.starts_with('-') && options.harness.is_none() => {
                options.harness = Some(positional_id(other, usage, &format!("harness {action}"))?);
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for harness {action}"),
                    usage,
                ));
            }
        }
        index += 1;
    }
    if options.harness.is_none() {
        return Err(read_usage(&format!("harness {action} needs an id"), usage));
    }
    Ok(options)
}

fn harness_action(
    rest: &[String],
    action: &'static str,
    auto_start: bool,
) -> std::process::ExitCode {
    use std::process::ExitCode;
    let options = match parse_harness_action(rest, HARNESS_USAGE, action) {
        Ok(options) => options,
        Err(code) => return code,
    };
    if auto_start && let Err(code) = ensure_action_host() {
        return code;
    }
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let harness = options.harness.expect("harness id parsed");
    let value = match request_harness(&mut client, action, json!({"harness": harness})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let mut extra = value.as_object().cloned().unwrap_or_default();
    let ok = extra
        .remove("ok")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    extra.remove("id");
    let report = HarnessActionReport {
        harness: harness.clone(),
        action,
        ok,
        extra,
    };
    if options.json {
        let code = print_json(&report);
        if code != ExitCode::SUCCESS {
            return code;
        }
    } else {
        println!("harness: {}", report.harness);
        println!("action: {}", report.action);
        println!("ok: {}", report.ok);
        for (key, value) in &report.extra {
            println!("{key}: {}", render_human_value(value));
        }
    }
    if report.ok {
        ExitCode::SUCCESS
    } else {
        eprintln!("{PROGRAM}: harness {} {action} failed", report.harness);
        ExitCode::FAILURE
    }
}

pub fn harness_start(rest: &[String]) -> std::process::ExitCode {
    harness_action(rest, "start", true)
}

pub fn harness_stop(rest: &[String]) -> std::process::ExitCode {
    harness_action(rest, "stop", false)
}

#[derive(Debug, Default)]
struct HarnessCallOptions {
    method: Option<String>,
    params: Option<Map<String, Value>>,
    json: bool,
}

fn parse_harness_call(rest: &[String]) -> Result<HarnessCallOptions, std::process::ExitCode> {
    let mut options = HarnessCallOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if options.json {
                    return Err(duplicate("--json", HARNESS_USAGE));
                }
                options.json = true;
            }
            "--params" => {
                if options.params.is_some() {
                    return Err(duplicate("--params", HARNESS_USAGE));
                }
                let raw = flag_value(rest, &mut index, "--params", HARNESS_USAGE)?;
                let parsed: Value = serde_json::from_str(&raw).map_err(|error| {
                    read_usage(
                        &format!("--params is not valid JSON: {error}"),
                        HARNESS_USAGE,
                    )
                })?;
                let Some(object) = parsed.as_object() else {
                    return Err(read_usage("--params must be a JSON object", HARNESS_USAGE));
                };
                options.params = Some(object.clone());
            }
            other if !other.starts_with('-') && options.method.is_none() => {
                let trimmed = other.trim();
                if trimmed.is_empty() {
                    return Err(read_usage(
                        "harness call needs a non-empty method",
                        HARNESS_USAGE,
                    ));
                }
                options.method = Some(trimmed.to_string());
            }
            other => {
                return Err(read_usage(
                    &format!("unexpected argument `{other}` for harness call"),
                    HARNESS_USAGE,
                ));
            }
        }
        index += 1;
    }
    if options.method.is_none() {
        return Err(read_usage("harness call needs a method", HARNESS_USAGE));
    }
    Ok(options)
}

pub fn harness_call(rest: &[String]) -> std::process::ExitCode {
    use std::process::ExitCode;
    let options = match parse_harness_call(rest) {
        Ok(options) => options,
        Err(code) => return code,
    };
    let mut client = match connect_readonly() {
        Ok(client) => client,
        Err(code) => return code,
    };
    let method = options.method.expect("harness method parsed");
    let params = Value::Object(options.params.unwrap_or_default());
    let value = match request_harness(&mut client, &method, params) {
        Ok(value) => value,
        Err(code) => return code,
    };
    let value = answer_payload(value);
    if options.json {
        return print_json(&value);
    }
    print_value_human(&value, "ok");
    ExitCode::SUCCESS
}
