//! warp-agent-cli — console companion that owns and drives the headless
//! Warp Agent runtime. It imports only the headless core and suite platform
//! crates; it never imports the desktop application library.
//!
//! `--help`/`--version` answer before any path, door lookup, state or logging.
//! Only `serve` initializes shared logging. `start` spawns `serve` detached and
//! waits for an authenticated protocol-4 ping; `stop` sends `shutdown` and never
//! starts anything; `doctor` is standalone and read-only. No command launches a
//! desktop window.

use std::ffi::OsString;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use warp_agent_core::client::{self, DoorClient, EndpointProbe};
use warp_agent_core::doctor;
use warp_agent_core::host::{self, StartFlight, read_lock_info_in};
use warp_agent_core::paths::AppPaths;

#[path = "warp-agent-cli/actions.rs"]
mod actions;
#[path = "warp-agent-cli/read.rs"]
mod read;

const PROGRAM: &str = "warp-agent-cli";
const START_DEADLINE: Duration = Duration::from_secs(15);
const STOP_DEADLINE: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

const USAGE: &str = "\
Usage: warp-agent-cli <command> [options]

Commands:
  serve                    run the headless host in the foreground (owns the door)
  start [--json]           ensure one background host; never launches a window
  stop [--json]            stop the running host gracefully; never starts one
  status [--json]          read-only host snapshot (requires a host; never starts one)
  models [--harness ID] [--refresh] [--json]
                           model catalogs through the running host
  run --prompt TEXT [--workspace PATH|general] [--session SESSION]
      [--harness ID] [--model M] [--variant V] [--background] [--no-wait] [--json]
                           submit a runtime-owned prompt turn (auto-starts host)
  runs [--limit N] [--json]
                           list durable runs newest-first (default 20; 0 = all)
  runs show <RUN> [--json] show one durable run snapshot (result included)
  cancel <RUN> [--json]    cancel a durable run (passive; waits when pending)
  workspace list [--json]  durable runtime workspaces from host status (not GUI-only folders)
  workspace open <PATH> [--json]
                           open in the attached GUI; does not register a runtime workspace
  chat list [--harness ID] [--json]
                           runtime-owned chats (external/hidden excluded)
  chat show <SESSION> [--json]
                           session metadata + bounded transcript (explicit)
  chat new --workspace PATH|general [--prefill TEXT] [--auto-send]
           [--harness ID] [--model M] [--variant V] [--json]
                           ask an attached GUI to open a new chat (auto-starts host)
  harness list [--json]    enabled harnesses with availability/capabilities
  harness health <ID> [--json]
                           metadata + health for one enabled harness
  harness start <ID> [--json]
                           start/attach a harness (auto-starts host)
  harness stop <ID> [--json]
                           stop/detach a harness (passive)
  harness call <METHOD> [--params JSON] [--json]
                           low-level harness namespace call (passive)
  doctor [--json]          read-only diagnostics; creates and modifies nothing
  help                     show this help
  --version, -V            print the family support line

Aside from the explicit `start` command and foreground `serve`, only these
actions auto-start/ensure the host: `run`, `workspace open`, `chat new` and
`harness start`. Read/query commands, `cancel`, `harness stop` and `harness
call` never auto-start; when no host is running they print `Warp Agent is not
running (run `warp-agent-cli start`)` on stderr and exit 1. `stop` is passive
and reports its own not-running error; `doctor` is standalone and read-only.
`workspace open` and `chat new` require an attached GUI and otherwise report
`gui-required:` exit 1; the CLI never launches the GUI. `start --json` prints
one object with endpoint, protocol, pid and status. `stop --json` prints one
object with status and the stopped endpoint. `doctor --json` prints one JSON
array of checks (id, level/status, message, hint). Every finite `--json`
command prints exactly one JSON document on stdout; errors go to stderr. Exit
codes: 0 success, 1 command/state error, 2 usage.
";

const SERVE_USAGE: &str = "Usage: warp-agent-cli serve\n\nRun the headless host in the foreground until the door shuts down or an OS termination signal arrives. A live protocol-4 host makes this an idempotent exit 0; an old/unknown owner is refused and never replaced.\n";

const START_USAGE: &str = "Usage: warp-agent-cli start [--json]\n\nEnsure one background host. Spawns `warp-agent-cli serve` detached when no host is live, converges concurrent starts onto one owner, waits for an authenticated protocol-4 ping, and never launches the GUI.\n";

const STOP_USAGE: &str = "Usage: warp-agent-cli stop [--json]\n\nAsk the running host to shut down gracefully and wait for its endpoint to be removed. Never auto-starts a host and never kills or steals an old/unknown owner.\n";

const DOCTOR_USAGE: &str = "Usage: warp-agent-cli doctor [--json]\n\nStandalone read-only diagnostics: settings and runtime/run schema, private file permissions, endpoint live-owner protocol, enabled harness executables, orphaned managed children and data/log directory usability. Never starts the host, a harness or a GUI, and never creates or modifies files.\n";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Support line answers before paths, door lookup, state or logging.
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("{}", warp_agent_core::version_line());
        return ExitCode::SUCCESS;
    }
    let Some(first) = args.first() else {
        return usage_error(None);
    };
    let Some(first) = first.to_str() else {
        return usage_error(Some("command is not valid UTF-8"));
    };
    if matches!(first, "--help" | "-h" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let rest = match strings(&args[1..]) {
        Ok(rest) => rest,
        Err(error) => return usage_error(Some(&error)),
    };
    match first {
        "serve" => serve_command(&rest),
        "start" => start_command(&rest),
        "stop" => stop_command(&rest),
        "run" => actions::run_command(&rest),
        "cancel" => actions::cancel_command(&rest),
        "status" => read::status_command(&rest),
        "models" => read::models_command(&rest),
        "runs" => read::runs_command(&rest),
        "workspace" => read::workspace_command(&rest),
        "chat" => read::chat_command(&rest),
        "harness" => read::harness_command(&rest),
        "doctor" => doctor_command(&rest),
        other => usage_error(Some(&format!("unknown command `{other}`"))),
    }
}

fn strings(args: &[OsString]) -> Result<Vec<String>, String> {
    args.iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| "argument is not valid UTF-8".to_string())
        })
        .collect()
}

fn usage_error(message: Option<&str>) -> ExitCode {
    if let Some(message) = message {
        eprintln!("{PROGRAM}: {message}");
    }
    eprint!("{USAGE}");
    ExitCode::from(2)
}

fn command_help(rest: &[String], usage: &str) -> bool {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{usage}");
        true
    } else {
        false
    }
}

fn parse_json_flag(command: &str, rest: &[String], usage: &str) -> Result<bool, ExitCode> {
    let mut json = false;
    for arg in rest {
        if arg == "--json" {
            if json {
                eprintln!("{PROGRAM}: duplicate flag `--json`");
                eprint!("{usage}");
                return Err(ExitCode::from(2));
            }
            json = true;
        } else {
            eprintln!("{PROGRAM}: unexpected argument `{arg}` for {command}");
            eprint!("{usage}");
            return Err(ExitCode::from(2));
        }
    }
    Ok(json)
}

fn serve_command(rest: &[String]) -> ExitCode {
    if command_help(rest, SERVE_USAGE) {
        return ExitCode::SUCCESS;
    }
    if let Some(arg) = rest.first() {
        eprintln!("{PROGRAM}: unexpected argument `{arg}` for serve");
        eprint!("{SERVE_USAGE}");
        return ExitCode::from(2);
    }
    match host::serve() {
        Ok(
            host::ServeOutcome::Started
            | host::ServeOutcome::AlreadyRunning
            | host::ServeOutcome::Interrupted,
        ) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            ExitCode::FAILURE
        }
    }
}

fn doctor_command(rest: &[String]) -> ExitCode {
    if command_help(rest, DOCTOR_USAGE) {
        return ExitCode::SUCCESS;
    }
    let json = match parse_json_flag("doctor", rest, DOCTOR_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    let report = doctor::run();
    print!("{}", report.render(json));
    ExitCode::from(report.exit_code())
}

fn start_command(rest: &[String]) -> ExitCode {
    if command_help(rest, START_USAGE) {
        return ExitCode::SUCCESS;
    }
    let json = match parse_json_flag("start", rest, START_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    match ensure_host_started() {
        Ok(info) => {
            if json {
                let report = StartJson {
                    endpoint: info.endpoint,
                    port: info.port,
                    endpoint_dir: &info.agent_dir,
                    protocol: warp_agent_core::door::PROTOCOL,
                    pid: info.pid,
                    status: "ready",
                    started: info.started,
                };
                match serde_json::to_string(&report) {
                    Ok(text) => println!("{text}"),
                    Err(error) => {
                        eprintln!("{PROGRAM}: cannot serialize start report: {error}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                match info.pid {
                    Some(pid) => println!("Warp Agent host ready at {} (pid {pid})", info.endpoint),
                    None => println!("Warp Agent host ready at {}", info.endpoint),
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Serialize)]
struct StartJson<'a> {
    endpoint: String,
    port: u16,
    endpoint_dir: &'a str,
    protocol: u32,
    pid: Option<u64>,
    status: &'static str,
    started: bool,
}

#[derive(Serialize)]
struct StopJson {
    status: &'static str,
    endpoint: String,
    port: u16,
}

pub(crate) struct StartedHost {
    endpoint: String,
    port: u16,
    agent_dir: String,
    pid: Option<u64>,
    started: bool,
}

pub(crate) fn ensure_host_started() -> Result<StartedHost, String> {
    let agent_dir = AppPaths::config_dir();
    let started_at = Instant::now();
    let deadline = started_at + START_DEADLINE;
    let mut spawned = false;
    let mut started_now = false;
    let mut flight: Option<StartFlight> = None;
    loop {
        let left = remaining(deadline)?;
        match client::probe_in(&agent_dir, left.min(PROBE_TIMEOUT)) {
            EndpointProbe::Ready { .. } => {
                match DoorClient::connect_in(&agent_dir, left.min(PROBE_TIMEOUT)) {
                    Ok(mut client) => {
                        let port = client.port();
                        let status = client
                            .request("status", json!({}), left.min(REQUEST_TIMEOUT))
                            .unwrap_or_else(|_| json!({}));
                        let lock_pid = read_lock_info_in(&agent_dir).map(|info| info.pid);
                        let pid = status
                            .get("pid")
                            .and_then(Value::as_u64)
                            .or_else(|| lock_pid.map(u64::from));
                        return Ok(StartedHost {
                            endpoint: format!("127.0.0.1:{port}"),
                            port,
                            agent_dir: agent_dir.to_string_lossy().into_owned(),
                            pid,
                            started: started_now,
                        });
                    }
                    Err(error) => {
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "the live Warp Agent host stopped answering: {error}"
                            ));
                        }
                    }
                }
            }
            EndpointProbe::OldProtocol { version } => return Err(old_owner_message(version)),
            EndpointProbe::AuthRefused => {
                // A token rotation can race the probe; never spawn while a
                // live listener keeps refusing the published token.
                if Instant::now() >= deadline {
                    return Err(
                        "old Warp Agent window owns the door; close/update it (the endpoint token was refused for the whole start deadline)"
                            .into(),
                    );
                }
            }
            EndpointProbe::Timeout => {
                if Instant::now() >= deadline {
                    return Err(
                        "old Warp Agent window owns the door; close/update it (no protocol-4 ping answer within the start deadline)"
                            .into(),
                    );
                }
            }
            EndpointProbe::NotRunning => {
                if !spawned {
                    if flight.is_none() {
                        let acquired =
                            StartFlight::try_acquire_in(&agent_dir).map_err(|error| {
                                format!("cannot take the start flight lock: {error}")
                            })?;
                        if let Some(acquired) = acquired {
                            flight = Some(acquired);
                            // Another start may have finished between our probe
                            // and taking the flight; re-check before spawning.
                            match client::probe_in(&agent_dir, left.min(PROBE_TIMEOUT)) {
                                EndpointProbe::Ready { .. } => continue,
                                EndpointProbe::OldProtocol { version } => {
                                    return Err(old_owner_message(version));
                                }
                                EndpointProbe::NotRunning => {
                                    spawn_serve()?;
                                    spawned = true;
                                    started_now = true;
                                }
                                EndpointProbe::AuthRefused | EndpointProbe::Timeout => {}
                            }
                        }
                    } else {
                        // The flight leader is gone or the live listener
                        // vanished; this invocation now spawns the one host.
                        spawn_serve()?;
                        spawned = true;
                        started_now = true;
                    }
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "the Warp Agent host did not become ready within {START_DEADLINE:?}"
                    ));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100).min(remaining(deadline)?));
    }
}

fn spawn_serve() -> Result<(), String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot locate warp-agent-cli: {error}"))?;
    let mut command = Command::new(executable);
    command
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // A parent capturing `start`'s output (test harness, PowerShell, ...)
        // hands this process inheritable stdout/stderr pipes. `serve` is meant
        // to be detached with NUL stdio, but `Command::spawn` also lets it
        // inherit every other inheritable handle unless we clear the flag on
        // our own standard handles first. Otherwise the pipe's write end stays
        // open in `serve` for as long as the host lives and the capturing
        // parent waits forever for EOF even though `start` already exited.
        detach_standard_handle_inheritance();
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start the background host: {error}"))?;
    // Reap the detached child when it exits so it never lingers as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Clear `HANDLE_FLAG_INHERIT` on this process's three standard handles so a
/// detached child cannot keep a capturing parent's stdout/stderr pipes open.
/// The handles stay usable in this process; `serve` gets fresh NUL handles
/// from its explicit `Stdio::null()` configuration.
#[cfg(windows)]
fn detach_standard_handle_inheritance() {
    use std::os::windows::io::AsRawHandle as _;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    let invalid_handle = -1isize as *mut core::ffi::c_void;
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() || handle == invalid_handle {
            continue;
        }
        // SAFETY: standard handles are valid kernel handle values for this
        // process; clearing only the inherit flag neither closes the handle
        // nor changes where this process's own stdio writes go.
        unsafe {
            let _ = SetHandleInformation(handle as *mut core::ffi::c_void, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

fn stop_command(rest: &[String]) -> ExitCode {
    if command_help(rest, STOP_USAGE) {
        return ExitCode::SUCCESS;
    }
    let json = match parse_json_flag("stop", rest, STOP_USAGE) {
        Ok(json) => json,
        Err(code) => return code,
    };
    match stop_host() {
        Ok(port) => {
            if json {
                let report = StopJson {
                    status: "stopped",
                    endpoint: format!("127.0.0.1:{port}"),
                    port,
                };
                match serde_json::to_string(&report) {
                    Ok(text) => println!("{text}"),
                    Err(error) => {
                        eprintln!("{PROGRAM}: cannot serialize stop report: {error}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                println!("Warp Agent host stopped (127.0.0.1:{port})");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{PROGRAM}: {error}");
            ExitCode::FAILURE
        }
    }
}

fn stop_host() -> Result<u16, String> {
    let agent_dir = AppPaths::config_dir();
    match client::probe_in(&agent_dir, PROBE_TIMEOUT) {
        EndpointProbe::Ready { port } => {
            let mut client = DoorClient::connect_in(&agent_dir, REQUEST_TIMEOUT)
                .map_err(|error| format!("cannot connect to the Warp Agent host: {error}"))?;
            if let Err(error) = client.shutdown(REQUEST_TIMEOUT) {
                // The answer may race the close; if the endpoint disappears the
                // host did stop cleanly.
                if !matches!(error, client::DoorClientError::NotRunning) {
                    return Err(format!("the Warp Agent host refused shutdown: {error}"));
                }
            }
            drop(client);
            let deadline = Instant::now() + STOP_DEADLINE;
            loop {
                let endpoint_gone = !warpui_kit_platform::door::port_file_in(&agent_dir).exists()
                    && !warpui_kit_platform::door::token_file_in(&agent_dir).exists();
                let probe = client::probe_in(&agent_dir, Duration::from_millis(200));
                if endpoint_gone && matches!(probe, EndpointProbe::NotRunning) {
                    return Ok(port);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "the Warp Agent host did not stop cleanly within {STOP_DEADLINE:?}"
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        EndpointProbe::NotRunning => {
            Err("Warp Agent host is not running (run `warp-agent-cli start` or `serve`)".into())
        }
        EndpointProbe::OldProtocol { version } => Err(old_owner_message(version)),
        EndpointProbe::AuthRefused => Err(
            "the Warp Agent endpoint token was refused; stop will not kill an old/unknown owner"
                .into(),
        ),
        EndpointProbe::Timeout => Err(
            "the Warp Agent door did not answer protocol-4 ping; stop will not kill an old/unknown owner"
                .into(),
        ),
    }
}

fn old_owner_message(version: Option<u32>) -> String {
    match version {
        Some(version) => {
            format!("old Warp Agent window owns the door (protocol {version}); close/update it")
        }
        None => "old Warp Agent window owns the door; close/update it".into(),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    let now = Instant::now();
    if now >= deadline {
        return Err(
            "the Warp Agent start deadline expired before a protocol-4 host became ready".into(),
        );
    }
    Ok(deadline.saturating_duration_since(now))
}
