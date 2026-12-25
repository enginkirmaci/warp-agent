//! Real-binary probes for `warp-agent-cli`: help/version/no files, strict usage,
//! headless serve/start/stop/serve-idempotence, concurrent start, old-owner
//! refusal, stale endpoints, read-only doctor and the source/packaging guard.
//! Every probe uses a scratch HOME and no display; `WARP_AGENT_DISABLE_REAP`
//! keeps host tests from sweeping the developer machine's process table.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use warp_agent_core::client::{self, DoorClient, EndpointProbe};
use warp_agent_core::harness::HarnessRegistry;
use warp_agent_core::host::{INSTANCE_LOCK_FILE, read_lock_info_in};
use warp_agent_core::settings::{AppSettings, HarnessEntry};

const BIN: &str = env!("CARGO_BIN_EXE_warp-agent-cli");

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "warp-agent-cli-probe-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("scratch root");
    root
}

struct CliEnv {
    root: PathBuf,
    home: PathBuf,
}

impl CliEnv {
    fn new(tag: &str) -> Self {
        let root = scratch(tag);
        let home = root.join("home");
        fs::create_dir_all(&home).expect("scratch home");
        Self { root, home }
    }

    fn agent_dir(&self) -> PathBuf {
        self.home.join(".warp").join("agent")
    }

    fn logs_dir(&self) -> PathBuf {
        self.home.join(".warp").join("logs")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("WARP_AGENT_DISABLE_REAP", "1")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .current_dir(&self.home);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        capture_command(self.command(args), Duration::from_secs(60))
            .unwrap_or_else(|error| panic!("run warp-agent-cli {args:?}: {error}"))
    }
}

impl Drop for CliEnv {
    fn drop(&mut self) {
        for _ in 0..5 {
            if !self.agent_dir().join("ipc.port").exists()
                && !self.agent_dir().join("ipc.token").exists()
            {
                break;
            }
            let _ = capture_command(self.command(&["stop"]), Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn logs_text(env: &CliEnv) -> String {
    let mut text = String::new();
    let Ok(entries) = fs::read_dir(env.logs_dir()) else {
        return text;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        if path.is_file()
            && let Ok(log) = fs::read_to_string(&path)
        {
            text.push_str(&log);
        }
    }
    text
}

fn json_doc<T: serde::de::DeserializeOwned>(output: &Output) -> T {
    assert!(
        output.status.success(),
        "command failed: stdout={} stderr={}",
        stdout(output),
        stderr(output)
    );
    serde_json::from_str(stdout(output).trim()).unwrap_or_else(|error| {
        panic!(
            "stdout is not exactly one JSON document ({error}): {:?}",
            stdout(output)
        )
    })
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = entry.metadata().expect("metadata");
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.is_file() {
                files.insert(path.clone(), fs::read(&path).unwrap_or_default());
            }
        }
    }
    files
}

fn write_fake_executable(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("executable parent");
    }
    fs::write(path, b"#!/bin/sh\nexit 0\n").expect("fake harness");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("exec mode");
    }
}

fn write_clean_settings(env: &CliEnv, fake_executable: &Path) {
    let agent_dir = env.agent_dir();
    fs::create_dir_all(&agent_dir).expect("agent dir");
    let mut settings = AppSettings::default();
    let registry = HarnessRegistry::builtin();
    let mut first = true;
    for descriptor in registry.iter() {
        let enabled = first;
        if first {
            settings.default_harness = descriptor.id.clone();
            first = false;
        }
        settings.harnesses.insert(
            descriptor.id.as_str().to_string(),
            HarnessEntry::new(enabled, fake_executable.to_string_lossy().into_owned()),
        );
    }
    let mut value = serde_json::to_value(&settings).expect("settings JSON");
    value[warpui_kit_platform::config::VERSION_KEY] =
        json!(warpui_kit_platform::config::CURRENT_VERSION);
    fs::write(
        agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&value).expect("pretty settings"),
    )
    .expect("settings file");
}

fn wait_with_timeout(command: Command, timeout: Duration) -> Result<Output, String> {
    capture_command(command, timeout)
}

/// Run one CLI command with bounded wall time, capturing stdout/stderr into
/// private scratch files instead of pipes. A detached host that accidentally
/// kept inherited pipe handles open could otherwise keep `Command::output()`
/// (and PowerShell capture) waiting for EOF after the CLI already exited; file
/// captures make the wait depend only on the direct child exiting.
fn capture_command(mut command: Command, timeout: Duration) -> Result<Output, String> {
    static CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let capture_id = CAPTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "warp-agent-cli-capture-{}-{capture_id}",
        std::process::id()
    ));
    let out_path = base.with_extension("out");
    let err_path = base.with_extension("err");
    let out_file = fs::File::create(&out_path)
        .map_err(|error| format!("create stdout capture {}: {error}", out_path.display()))?;
    let err_file = fs::File::create(&err_path)
        .map_err(|error| format!("create stderr capture {}: {error}", err_path.display()))?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    drop(command);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return Err(format!("process did not exit within {timeout:?}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = fs::read(&out_path).unwrap_or_default();
    let stderr = fs::read(&err_path).unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Like [`capture_command`], but through real OS pipes (`Command::output`
/// shape). The pipe reader threads are awaited with a bound so a regression
/// where the detached host inherits and keeps the capture pipes open fails
/// fast instead of hanging the probe.
fn capture_pipes_bounded(mut command: Command, timeout: Duration) -> Result<Output, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    drop(command);
    let stdout_pipe = child.stdout.take().ok_or("stdout pipe unavailable")?;
    let stderr_pipe = child.stderr.take().ok_or("stderr pipe unavailable")?;
    let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (err_tx, err_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut reader = stdout_pipe;
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        let _ = out_tx.send(bytes);
    });
    std::thread::spawn(move || {
        let mut reader = stderr_pipe;
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        let _ = err_tx.send(bytes);
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("process did not exit within {timeout:?}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let eof_bound = Duration::from_secs(5);
    let stdout = out_rx.recv_timeout(eof_bound).map_err(|_| {
        "stdout pipe stayed open after the CLI exited (detached child inherited it)".to_string()
    })?;
    let stderr = err_rx.recv_timeout(eof_bound).map_err(|_| {
        "stderr pipe stayed open after the CLI exited (detached child inherited it)".to_string()
    })?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// A fake live door speaking an older protocol version, used to prove serve,
/// start and doctor never steal or kill it.
struct FakeOldOwner {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    port: u16,
}

impl FakeOldOwner {
    fn start(env: &CliEnv, version: u32, token: &str) -> Self {
        let endpoint = env.agent_dir();
        fs::create_dir_all(&endpoint).expect("endpoint dir");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("fake listener");
        let port = listener.local_addr().expect("fake addr").port();
        fs::write(endpoint.join("ipc.port"), format!("{port}\n")).expect("port file");
        fs::write(endpoint.join("ipc.token"), format!("{token}\n")).expect("token file");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_fake_connection(stream, version);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
            port,
        }
    }
}

impl Drop for FakeOldOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_fake_connection(stream: std::net::TcpStream, version: u32) -> std::io::Result<()> {
    // On Windows an accepted socket inherits the nonblocking mode of a
    // nonblocking listener; the fake door must block on its reads instead.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    writeln!(writer, "{}", json!({"ok": true}))?;
    writer.flush()?;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(frame) => frame,
            Err(_) => return Ok(()),
        };
        let id = frame.get("id").cloned().unwrap_or(json!(1));
        let answer = match frame.get("cmd").and_then(Value::as_str) {
            Some("ping") => json!({"id": id, "ok": true, "version": version, "app": "warp-agent"}),
            Some("shutdown") => {
                // An old owner that ignores shutdown must not be killed/stolen.
                json!({"id": id, "ok": false, "error": "old owner refuses"})
            }
            _ => json!({"id": id, "ok": false, "error": "old owner"}),
        };
        writeln!(writer, "{}", answer)?;
        writer.flush()?;
    }
}

fn host_pid(env: &CliEnv) -> Option<u32> {
    read_lock_info_in(&env.agent_dir()).map(|info| info.pid)
}

#[test]
fn help_version_and_usage_errors_answer_before_state_and_create_no_files() {
    let env = CliEnv::new("help");
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["help"],
        vec!["doctor", "--help"],
        vec!["start", "--help"],
        vec!["stop", "--help"],
        vec!["serve", "--help"],
    ] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(stdout(&output).contains("Usage:"), "{args:?}");
        assert!(stderr(&output).is_empty(), "{args:?}: {}", stderr(&output));
    }
    for args in [vec!["--version"], vec!["-V"], vec!["doctor", "--version"]] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(stdout(&output).trim(), warp_agent_core::version_line());

        let line = stdout(&output);
        assert!(line.starts_with("Warp Agent "), "{line}");
        assert!(line.contains(" ("), "{line}");
        assert!(line.contains(") · "), "{line}");
    }
    assert_eq!(
        stdout(&env.run(&["--version"])).trim(),
        warp_agent_core::version_line()
    );
    // Version flags take precedence over help and commands anywhere they appear.
    for args in [
        vec!["--help", "--version"],
        vec!["help", "--version"],
        vec!["--version", "--help"],
        vec!["start", "--version"],
    ] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(
            stdout(&output).trim(),
            warp_agent_core::version_line(),
            "{args:?}"
        );
        assert!(stderr(&output).is_empty(), "{args:?}");
    }

    assert!(
        env.home.read_dir().expect("home").next().is_none(),
        "help/version create no files"
    );

    let no_args = env.run(&[]);
    assert_eq!(no_args.status.code(), Some(2));
    assert!(stdout(&no_args).is_empty());
    assert!(stderr(&no_args).contains("Usage:"));

    for args in [
        vec!["unknown-command"],
        vec!["start", "--bogus"],
        vec!["start", "--json", "extra"],
        vec!["stop", "--bogus"],
        vec!["doctor", "--bogus"],
        vec!["doctor", "--json", "--json"],
        vec!["serve", "--json"],
        vec!["serve", "extra"],
    ] {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?} leaks stdout");
        assert!(!stderr(&output).is_empty(), "{args:?} missing stderr");
        assert!(
            env.home.read_dir().expect("home").next().is_none(),
            "usage error {args:?} creates no files"
        );
    }

    let absent_stop = env.run(&["stop"]);
    assert_eq!(absent_stop.status.code(), Some(1));
    assert!(stdout(&absent_stop).is_empty());
    assert!(stderr(&absent_stop).contains("not running"));
    assert!(
        env.home.read_dir().expect("home").next().is_none(),
        "stop never auto-starts or creates files"
    );
}

#[test]
fn start_reports_protocol_endpoint_pid_is_idempotent_and_stop_removes_endpoint() {
    let env = CliEnv::new("lifecycle");
    let started = env.run(&["start", "--json"]);
    let value: Value = json_doc(&started);
    assert_eq!(value["protocol"], 4);
    assert_eq!(value["status"], "ready");
    assert_eq!(value["started"], true);
    let port = value["port"].as_u64().expect("port") as u16;
    let endpoint = value["endpoint"].as_str().expect("endpoint");
    assert_eq!(endpoint, format!("127.0.0.1:{port}"));
    let pid = value["pid"].as_u64().expect("pid") as u32;
    assert_eq!(host_pid(&env), Some(pid));
    assert!(stderr(&started).is_empty(), "{}", stderr(&started));
    assert!(env.agent_dir().join("ipc.port").exists());
    assert!(env.agent_dir().join("ipc.token").exists());

    // The published endpoint speaks exact protocol 4 and reports the same pid.
    let mut client = DoorClient::connect_in(&env.agent_dir(), Duration::from_secs(2))
        .expect("protocol-4 client");
    assert_eq!(client.port(), port);
    let ping = client
        .request("ping", json!({}), Duration::from_secs(2))
        .expect("ping");
    assert_eq!(ping["version"], 4);
    assert_eq!(ping["app"], "warp-agent");
    let status = client
        .request("status", json!({}), Duration::from_secs(2))
        .expect("status");
    assert_eq!(status["pid"], pid);
    drop(client);

    // A second start is idempotent: same host/port/pid, no second runtime.
    let again = env.run(&["start", "--json"]);
    let again: Value = json_doc(&again);
    assert_eq!(again["pid"], pid);
    assert_eq!(again["port"], port);
    assert_eq!(again["started"], false);

    // Foreground serve against a live protocol-4 host exits 0 idempotently.
    let serve = wait_with_timeout(env.command(&["serve"]), Duration::from_secs(8))
        .expect("serve exits idempotently");
    assert!(
        serve.status.success(),
        "serve idempotence: stderr={} ",
        stderr(&serve)
    );
    assert_eq!(
        host_pid(&env),
        Some(pid),
        "no second host replaced the owner"
    );

    // Human start output carries the endpoint and pid.
    let human = env.run(&["start"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(stdout(&human).contains(&format!("127.0.0.1:{port}")));
    assert!(stdout(&human).contains(&pid.to_string()));

    let stopped_output = env.run(&["stop", "--json"]);
    let stopped: Value = json_doc(&stopped_output);
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["endpoint"], endpoint);
    assert_eq!(stopped["port"], port);
    assert!(stderr(&stopped_output).is_empty());
    assert!(!env.agent_dir().join("ipc.port").exists());
    assert!(!env.agent_dir().join("ipc.token").exists());
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_millis(300)),
        EndpointProbe::NotRunning
    );

    let absent = env.run(&["stop", "--json"]);
    assert_eq!(absent.status.code(), Some(1));
    assert!(stdout(&absent).is_empty());
    assert!(stderr(&absent).contains("not running"));
    assert!(
        !env.agent_dir().join("ipc.port").exists(),
        "stop after stop does not start a host"
    );
}

#[test]
fn start_json_returns_under_pipe_capture_while_detached_host_stays_alive() {
    let env = CliEnv::new("start-pipe-capture");
    let started = Instant::now();
    let output = capture_pipes_bounded(env.command(&["start", "--json"]), Duration::from_secs(20))
        .expect("start returns while the detached host stays alive under pipe capture");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "start answered within its own deadline: {:?}",
        started.elapsed()
    );
    let value: Value = json_doc(&output);
    assert_eq!(value["protocol"], 4);
    assert_eq!(value["status"], "ready");
    assert_eq!(value["started"], true);
    let port = value["port"].as_u64().expect("port") as u16;
    let pid = value["pid"].as_u64().expect("pid") as u32;
    assert_eq!(host_pid(&env), Some(pid));
    // The capture pipes reached EOF and start exited, yet the host is alive.
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { port }
    );
    let stopped = env.run(&["stop", "--json"]);
    let stopped: Value = json_doc(&stopped);
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["port"], port);
    assert!(!env.agent_dir().join("ipc.port").exists());
    assert!(!env.agent_dir().join("ipc.token").exists());
}

#[test]
fn concurrent_starts_converge_on_one_live_host() {
    let env = Arc::new(CliEnv::new("concurrent"));
    let mut threads = Vec::new();
    for _ in 0..3 {
        let env = Arc::clone(&env);
        threads.push(std::thread::spawn(move || env.run(&["start", "--json"])));
    }
    let outputs: Vec<Output> = threads
        .into_iter()
        .map(|thread| thread.join().expect("start thread"))
        .collect();
    let values: Vec<Value> = outputs.iter().map(json_doc).collect();
    let first = &values[0];
    assert_eq!(first["protocol"], 4);
    let pid = first["pid"].as_u64().expect("pid");
    let port = first["port"].as_u64().expect("port");
    for value in &values[1..] {
        assert_eq!(value["pid"], pid, "all starts converge on one owner");
        assert_eq!(value["port"], port);
        assert_eq!(value["status"], "ready");
    }
    let starters = values
        .iter()
        .filter(|value| value["started"] == true)
        .count();
    assert_eq!(
        starters, 1,
        "start.lock lets exactly one start spawn the host"
    );
    assert_eq!(host_pid(&env), Some(pid as u32));
    // One protocol-4 endpoint remains and shutdown works.
    let client =
        DoorClient::connect_in(&env.agent_dir(), Duration::from_secs(2)).expect("converged client");
    assert_eq!(client.port() as u64, port);
    drop(client);
    let stop = env.run(&["stop", "--json"]);
    assert!(stop.status.success(), "{}", stderr(&stop));
    assert!(!env.agent_dir().join("ipc.port").exists());
    assert!(!env.agent_dir().join("ipc.token").exists());
}

#[test]
fn serve_refuses_a_live_old_v3_owner_without_stealing_or_killing() {
    let env = CliEnv::new("old-v3");
    let owner = FakeOldOwner::start(&env, 3, "old-token");
    let mut serve = env.command(&["serve"]);
    serve.env_remove("RUST_LOG");
    let output =
        wait_with_timeout(serve, Duration::from_secs(8)).expect("serve exits on old owner");
    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    assert!(
        error.contains("old Warp Agent window owns the door"),
        "named old-owner error: {error}"
    );
    assert!(stdout(&output).is_empty());
    assert!(
        !env.agent_dir().join(INSTANCE_LOCK_FILE).exists(),
        "refused serve never takes ownership"
    );
    let logs = logs_text(&env);
    assert!(
        logs.contains("ERROR") && logs.contains("Warp Agent host failed"),
        "failed serve writes an error line to the shared daily log: {logs}"
    );
    assert!(
        logs.contains("old Warp Agent window owns the door"),
        "the logged error names the refusal: {logs}"
    );
    assert_eq!(
        fs::read_to_string(env.agent_dir().join("ipc.port")).expect("old port remains"),
        format!("{}\n", owner.port)
    );
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: Some(3) },
        "old owner stays live and unmodified"
    );
    let start = env.run(&["start", "--json"]);
    assert_eq!(start.status.code(), Some(1));
    assert!(stdout(&start).is_empty());
    assert!(stderr(&start).contains("old Warp Agent window owns the door"));
    let stop = env.run(&["stop", "--json"]);
    assert_eq!(stop.status.code(), Some(1));
    assert!(stdout(&stop).is_empty());
    assert!(stderr(&stop).contains("old Warp Agent window owns the door"));
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: Some(3) },
        "stop never kills or steals the old owner"
    );
    drop(owner);
}

#[test]
fn start_replaces_stale_endpoint_files_with_one_live_host() {
    let env = CliEnv::new("stale");
    // Publish endpoint files for a port that was closed immediately.
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let stale_port = listener.local_addr().expect("addr").port();
    drop(listener);
    fs::create_dir_all(env.agent_dir()).expect("agent dir");
    fs::write(env.agent_dir().join("ipc.port"), format!("{stale_port}\n")).expect("stale port");
    fs::write(env.agent_dir().join("ipc.token"), "stale-token\n").expect("stale token");

    let started = env.run(&["start", "--json"]);
    let value: Value = json_doc(&started);
    let port = value["port"].as_u64().expect("port") as u16;
    assert_eq!(value["protocol"], 4);
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { port }
    );
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
    assert!(!env.agent_dir().join("ipc.port").exists());
}

#[test]
fn cli_source_packaging_and_ci_guard_has_no_ui_dependency() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source =
        fs::read_to_string(manifest_dir.join("src/bin/warp-agent-cli.rs")).expect("cli source");
    let lower = source.to_ascii_lowercase();
    assert!(
        !lower.contains("gpui"),
        "CLI source must not mention or link the UI framework"
    );
    assert!(
        !source.contains("warp_agent::"),
        "CLI must not import the desktop app library"
    );
    assert!(
        !source.contains("use warp_agent "),
        "CLI must not import the desktop app library"
    );
    assert!(source.contains("warp_agent_core"));
    let read_source = fs::read_to_string(manifest_dir.join("src/bin/warp-agent-cli/read.rs"))
        .expect("read module");
    let read_lower = read_source.to_ascii_lowercase();
    assert!(
        !read_lower.contains("gpui"),
        "read module must not mention the UI framework"
    );
    assert!(!read_source.contains("warp_agent::"));
    assert!(read_source.contains("warp_agent_core::query"));

    let cargo = fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("Cargo.toml");
    assert!(
        cargo.contains("default-run = \"warp-agent\""),
        "default-run is the GUI"
    );
    let app = fs::read_to_string(manifest_dir.join("app.toml")).expect("app.toml");
    assert!(app.contains("gui_bin = \"warp-agent\""), "explicit gui_bin");
    let ci = fs::read_to_string(manifest_dir.join(".github/workflows/ci.yml")).expect("ci.yml");
    for needle in [
        "core_crate: warp-agent-core",
        "build_bins: true",
        "windows: true",
    ] {
        assert!(ci.contains(needle), "CI missing {needle}");
    }
}

fn check<'a>(checks: &'a [Value], id: &str) -> &'a Value {
    checks
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("missing doctor check {id}: {checks:?}"))
}

#[test]
fn doctor_clean_is_read_only_and_emits_one_stable_json_document() {
    let env = CliEnv::new("doctor-clean");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let before = snapshot(&env.home);

    let output = env.run(&["doctor", "--json"]);
    let checks: Vec<Value> = json_doc(&output);
    assert!(output.status.success(), "stderr={}", stderr(&output));
    assert!(stderr(&output).is_empty());
    for id in [
        "settings",
        "runtime_state",
        "run_files",
        "permissions",
        "endpoint",
        "harness_executables",
        "orphaned_children",
        "data_dir",
        "log_dir",
    ] {
        let check = check(&checks, id);
        assert_eq!(check["level"], check["status"], "{id}: {check}");
        let status = check["status"].as_str().expect("status");
        assert!(matches!(status, "ok" | "warn" | "fail"), "{id}: {check}");
        assert!(!check["message"].as_str().expect("message").is_empty());
        assert!(!check["hint"].as_str().expect("hint").is_empty());
        assert_ne!(status, "fail", "clean doctor failed {id}: {check}");
    }
    assert_eq!(check(&checks, "settings")["status"], "ok");
    assert_eq!(check(&checks, "runtime_state")["status"], "ok");
    assert_eq!(check(&checks, "run_files")["status"], "ok");
    assert_eq!(check(&checks, "permissions")["status"], "ok");
    assert_eq!(check(&checks, "endpoint")["status"], "ok");
    assert_eq!(check(&checks, "harness_executables")["status"], "ok");
    assert_eq!(check(&checks, "data_dir")["status"], "ok");
    assert_eq!(check(&checks, "log_dir")["status"], "ok");
    assert!(
        !env.agent_dir().join("ipc.port").exists(),
        "doctor never starts a host"
    );
    assert!(!env.logs_dir().exists(), "doctor never initializes logs");
    assert_eq!(
        snapshot(&env.home),
        before,
        "doctor created or modified a file"
    );

    let human = env.run(&["doctor"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(stdout(&human).contains("warp-agent doctor: 0 failure(s)"));
    assert!(stderr(&human).is_empty());
    assert_eq!(
        snapshot(&env.home),
        before,
        "human doctor also writes nothing"
    );
}

#[test]
fn doctor_reports_invalid_settings_and_leaves_the_file_untouched() {
    let env = CliEnv::new("doctor-settings");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let settings_path = env.agent_dir().join("settings.json");

    for (index, content) in [
        "{ this is not json".to_string(),
        json!({"schema_version": 999, "harnesses": {}}).to_string(),
        {
            let mut value: Value =
                serde_json::from_str(&fs::read_to_string(&settings_path).expect("settings"))
                    .expect("settings json");
            value["sidebar_chats_per_workspace"] = json!(0);
            value.to_string()
        },
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(&settings_path, &content).expect("write invalid settings");
        let before = snapshot(&env.home);
        let output = env.run(&["doctor", "--json"]);
        assert_eq!(
            output.status.code(),
            Some(1),
            "case {index}: {}",
            stderr(&output)
        );
        let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
        let settings = check(&checks, "settings");
        assert_eq!(settings["status"], "fail", "case {index}: {settings}");
        assert_eq!(settings["level"], "fail");
        assert_eq!(
            fs::read_to_string(&settings_path).expect("settings after"),
            content
        );
        assert_eq!(
            snapshot(&env.home),
            before,
            "case {index}: doctor changed files"
        );
    }
}

#[test]
fn doctor_reports_invalid_runtime_state_run_files_and_private_permissions_read_only() {
    let env = CliEnv::new("doctor-state");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let agent = env.agent_dir();
    let runtime = agent.join("runtime.json");
    let runs = agent.join("runs");

    // Corrupt runtime.json.
    fs::write(&runtime, "{ broken runtime").expect("runtime");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o600)).expect("runtime mode");
    }
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    assert_eq!(check(&checks, "runtime_state")["status"], "fail");
    assert_eq!(
        fs::read_to_string(&runtime).expect("runtime after"),
        "{ broken runtime"
    );
    assert_eq!(snapshot(&env.home), before);

    // Valid runtime index with a corrupt run file.
    fs::write(&runtime, "{\"schema_version\":1}\n").expect("valid runtime");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o600)).expect("runtime mode");
    }
    fs::create_dir_all(&runs).expect("runs dir");
    let run = runs.join("run-bad.json");
    fs::write(&run, "{ broken run").expect("run");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&run, fs::Permissions::from_mode(0o600)).expect("run mode");
    }
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    assert_eq!(check(&checks, "runtime_state")["status"], "ok");
    assert_eq!(check(&checks, "run_files")["status"], "fail");
    assert_eq!(fs::read_to_string(&run).expect("run after"), "{ broken run");
    assert_eq!(snapshot(&env.home), before);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // A loose state file is reported by the permissions check even when
        // the document itself is valid; the doctor still does not rewrite it.
        fs::remove_file(&run).expect("remove run");
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o644)).expect("loose mode");
        let before = snapshot(&env.home);
        let output = env.run(&["doctor", "--json"]);
        assert_eq!(output.status.code(), Some(1));
        let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
        let permissions = check(&checks, "permissions");
        assert_eq!(permissions["status"], "fail", "{permissions}");
        assert_eq!(
            fs::read_to_string(&runtime).expect("runtime after"),
            "{\"schema_version\":1}\n"
        );
        assert_eq!(snapshot(&env.home), before);
    }
}

#[test]
fn doctor_reports_missing_or_non_executable_enabled_harness() {
    let env = CliEnv::new("doctor-harness");
    let missing = env.root.join("bin").join("does-not-exist");
    write_clean_settings(&env, &missing);
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    let harness = check(&checks, "harness_executables");
    assert_eq!(harness["status"], "fail", "{harness}");
    assert!(
        harness["message"]
            .as_str()
            .expect("message")
            .contains("does-not-exist"),
        "names the missing executable: {harness}"
    );
    assert_eq!(
        snapshot(&env.home),
        before,
        "doctor never creates/changes harness files"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let non_exec = env.root.join("bin").join("not-executable");
        fs::create_dir_all(non_exec.parent().expect("bin parent")).expect("bin dir");
        fs::write(&non_exec, b"plain file").expect("non-exec");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("mode");
        write_clean_settings(&env, &non_exec);
        let before = snapshot(&env.home);
        let output = env.run(&["doctor", "--json"]);
        assert_eq!(output.status.code(), Some(1));
        let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
        let harness = check(&checks, "harness_executables");
        assert_eq!(harness["status"], "fail", "{harness}");
        assert!(
            harness["message"]
                .as_str()
                .expect("message")
                .contains("not-executable")
        );
        assert_eq!(snapshot(&env.home), before);
    }
}

#[test]
fn doctor_reports_a_live_old_v3_owner_without_killing_or_stealing_it() {
    let env = CliEnv::new("doctor-old");
    let fake_exec = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake_exec);
    write_clean_settings(&env, &fake_exec);
    let owner = FakeOldOwner::start(&env, 3, "doctor-old-token");
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    let endpoint = check(&checks, "endpoint");
    assert_eq!(endpoint["status"], "fail", "{endpoint}");
    let message = endpoint["message"].as_str().expect("message");
    assert!(
        message.contains("old Warp Agent window owns the door"),
        "{endpoint}"
    );
    assert!(message.contains("protocol 3"), "{endpoint}");
    assert!(!env.logs_dir().exists(), "doctor does not initialize logs");
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: Some(3) },
        "doctor leaves the old owner live"
    );
    assert_eq!(
        snapshot(&env.home),
        before,
        "doctor did not alter the endpoint or state"
    );
    drop(owner);
}

#[cfg(unix)]
#[test]
fn doctor_reports_unusable_data_and_log_directories_without_writing() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = CliEnv::new("doctor-dirs");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    // Logs directory exists but is read-only/unusable.
    fs::create_dir_all(env.logs_dir()).expect("logs dir");
    fs::set_permissions(env.logs_dir(), fs::Permissions::from_mode(0o555)).expect("logs mode");
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    let log_dir = check(&checks, "log_dir");
    assert_eq!(log_dir["status"], "fail", "{log_dir}");
    assert_eq!(check(&checks, "data_dir")["status"], "ok");
    assert_eq!(snapshot(&env.home), before);
    fs::set_permissions(env.logs_dir(), fs::Permissions::from_mode(0o755)).expect("restore logs");

    // Agent data directory exists but cannot be written.
    fs::set_permissions(env.agent_dir(), fs::Permissions::from_mode(0o555)).expect("agent mode");
    let before = snapshot(&env.home);
    let output = env.run(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let checks: Vec<Value> = serde_json::from_str(stdout(&output).trim()).expect("json");
    let data_dir = check(&checks, "data_dir");
    assert_eq!(data_dir["status"], "fail", "{data_dir}");
    assert_eq!(
        snapshot(&env.home),
        before,
        "doctor wrote nothing into the read-only home"
    );
    fs::set_permissions(env.agent_dir(), fs::Permissions::from_mode(0o755)).expect("restore agent");
}

#[cfg(unix)]
fn wait_for_foreground_ready(env: &CliEnv, child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("foreground serve exited before ready: {status}");
        }
        if client::probe_in(&env.agent_dir(), Duration::from_millis(200)).is_ready() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("foreground serve never became ready");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn wait_for_child_exit(env: &CliEnv, child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = env.run(&["stop"]);
            let _ = child.kill();
            let _ = child.wait();
            panic!("foreground serve did not exit cleanly in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn foreground_serve_handles_door_shutdown_and_unix_termination_signals() {
    // Door `shutdown` (through `stop`) stops a foreground serve cleanly.
    {
        let env = CliEnv::new("serve-door");
        let mut child = env
            .command(&["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn serve");
        wait_for_foreground_ready(&env, &mut child);
        assert!(env.agent_dir().join("ipc.port").exists());
        let stop = env.run(&["stop", "--json"]);
        assert!(stop.status.success(), "{}", stderr(&stop));
        let status = wait_for_child_exit(&env, &mut child);
        assert!(status.success(), "foreground serve exits 0: {status}");
        assert_eq!(
            client::probe_in(&env.agent_dir(), Duration::from_millis(300)),
            EndpointProbe::NotRunning
        );
        assert!(!env.agent_dir().join("ipc.port").exists());
        assert!(!env.agent_dir().join("ipc.token").exists());
    }

    // SIGTERM and SIGINT each unpublish and exit 0.
    for (tag, signal) in [
        ("serve-sigterm", libc::SIGTERM),
        ("serve-sigint", libc::SIGINT),
    ] {
        let env = CliEnv::new(tag);
        let mut child = env
            .command(&["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn serve");
        wait_for_foreground_ready(&env, &mut child);
        let pid = child.id() as libc::pid_t;
        // SAFETY: kill sends a signal to the child we just spawned.
        let sent = unsafe { libc::kill(pid, signal) };
        assert_eq!(sent, 0, "signal the foreground host");
        let status = wait_for_child_exit(&env, &mut child);
        assert!(status.success(), "serve exits 0 after signal: {status}");
        assert!(
            !env.agent_dir().join("ipc.port").exists(),
            "signal shutdown unpublishes the endpoint"
        );
        assert_eq!(
            client::probe_in(&env.agent_dir(), Duration::from_millis(300)),
            EndpointProbe::NotRunning
        );
    }
}

fn write_large_runtime_state(env: &CliEnv, workspaces: usize) {
    let agent = env.agent_dir();
    fs::create_dir_all(&agent).expect("agent dir");
    let mut document = String::from("{\"schema_version\":1,\"workspaces\":[");
    for index in 0..workspaces {
        if index > 0 {
            document.push(',');
        }
        document.push_str(&format!(
            "{{\"path\":\"/tmp/warp-agent-startup-{index}\",\"created_ms\":{index},\"updated_ms\":{index}}}"
        ));
    }
    document.push_str("]}");
    let runtime = agent.join("runtime.json");
    fs::write(&runtime, document).expect("large runtime state");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o600)).expect("runtime mode");
    }
}

fn wait_for_instance_lock(env: &CliEnv, child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("serve exited before acquiring the instance lock: {status}");
        }
        if read_lock_info_in(&env.agent_dir()).is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve never acquired the instance lock");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_child_output(child: &mut std::process::Child, timeout: Duration) -> Result<Output, String> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            let mut out = Vec::new();
            let mut err = Vec::new();
            if let Some(mut pipe) = child.stdout.take() {
                let _ = pipe.read_to_end(&mut out);
            }
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_end(&mut err);
            }
            let _ = child.wait();
            return Ok(Output {
                status,
                stdout: out,
                stderr: err,
            });
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("process did not exit within {timeout:?}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Bind a fake old-protocol listener without publishing endpoint files; the
/// test publishes them at the moment a foreign owner "appears" during startup.
fn start_unpublished_fake_owner(version: u32) -> (u16, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("fake listener");
    let port = listener.local_addr().expect("fake addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        while !thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = handle_fake_connection(stream, version);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, thread)
}

fn publish_endpoint_files(env: &CliEnv, port: u16, token: &str) {
    fs::create_dir_all(env.agent_dir()).expect("agent dir");
    fs::write(env.agent_dir().join("ipc.port"), format!("{port}\n")).expect("port");
    fs::write(env.agent_dir().join("ipc.token"), format!("{token}\n")).expect("token");
}

#[test]
fn serve_refuses_a_foreign_owner_that_publishes_during_startup() {
    let env = CliEnv::new("startup-race");
    write_large_runtime_state(&env, 120_000);
    let (fake_port, stop, thread) = start_unpublished_fake_owner(3);
    let mut thread = Some(thread);
    let mut child = env
        .command(&["serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    wait_for_instance_lock(&env, &mut child);
    // The initial post-lock probe has passed; the host is loading/recovering.
    std::thread::sleep(Duration::from_millis(20));
    publish_endpoint_files(&env, fake_port, "late-old-token");
    let result = wait_child_output(&mut child, Duration::from_secs(10));
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            stop.store(true, Ordering::SeqCst);
            if let Some(thread) = thread.take() {
                let _ = thread.join();
            }
            panic!("serve must refuse the late foreign owner instead of overwriting it: {error}");
        }
    };
    assert_eq!(output.status.code(), Some(1), "stderr={}", stderr(&output));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("old Warp Agent window owns the door"),
        "named refusal: {}",
        stderr(&output)
    );
    assert_eq!(
        fs::read_to_string(env.agent_dir().join("ipc.port")).expect("fake port remains"),
        format!("{fake_port}\n"),
        "the foreign owner's endpoint was not overwritten"
    );
    assert_eq!(
        fs::read_to_string(env.agent_dir().join("ipc.token")).expect("fake token remains"),
        "late-old-token\n"
    );
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(3)),
        EndpointProbe::OldProtocol { version: Some(3) },
        "the foreign owner remains live and unmodified"
    );
    stop.store(true, Ordering::SeqCst);
    if let Some(thread) = thread.take() {
        let _ = thread.join();
    }
}

#[cfg(unix)]
#[test]
fn foreground_serve_handles_sigterm_arriving_during_recovery_cleanly() {
    let env = CliEnv::new("startup-signal");
    write_large_runtime_state(&env, 120_000);
    let mut child = env
        .command(&["serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    wait_for_instance_lock(&env, &mut child);
    std::thread::sleep(Duration::from_millis(20));
    let pid = child.id() as libc::pid_t;
    // SAFETY: signal the foreground child we just spawned during recovery.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0, "send SIGTERM");
    let output = wait_child_output(&mut child, Duration::from_secs(10))
        .expect("serve handles SIGTERM during startup");
    assert!(
        output.status.success(),
        "signal during recovery must exit 0 cleanly, status={:?}, stderr={}",
        output.status,
        stderr(&output)
    );
    assert!(
        !env.agent_dir().join("ipc.port").exists(),
        "an interrupted startup must not publish an endpoint"
    );
    assert!(!env.agent_dir().join("ipc.token").exists());
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_millis(200)),
        EndpointProbe::NotRunning
    );
}

#[test]
fn t15_read_commands_absent_host_report_named_error_and_never_autostart() {
    let env = CliEnv::new("read-absent");
    let commands: &[&[&str]] = &[
        &["status", "--json"],
        &["models", "--json"],
        &["runs", "--json"],
        &["runs", "show", "run-missing", "--json"],
        &["workspace", "list", "--json"],
        &["chat", "list", "--json"],
        &["chat", "show", "session-missing", "--json"],
        &["harness", "list", "--json"],
        &["harness", "health", "opencode", "--json"],
    ];
    for args in commands {
        let output = env.run(args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?} must exit 1 without a host: stdout={} stderr={}",
            stdout(&output),
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?} must not print data");
        assert_eq!(
            stderr(&output).trim(),
            "Warp Agent is not running (run `warp-agent-cli start`)",
            "{args:?}"
        );
        assert!(
            env.home.read_dir().expect("home").next().is_none(),
            "{args:?} must not create state or spawn a host"
        );
    }
    // Passive reads never create the start flight, instance lock or logs.
    assert!(!env.agent_dir().join("start.lock").exists());
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.logs_dir().exists());
}

fn builtin_harness_ids() -> Vec<String> {
    HarnessRegistry::builtin()
        .iter()
        .map(|descriptor| descriptor.id.as_str().to_string())
        .collect()
}

struct ReadFixture {
    enabled: String,
    disabled: Option<String>,
    workspace_a: String,
    workspace_b: String,
    model_enabled: String,
    result_new: String,
    result_old: String,
    prompt_secret: String,
}

fn write_read_fixture(env: &CliEnv) -> ReadFixture {
    let ids = builtin_harness_ids();
    let enabled = ids[0].clone();
    let disabled = ids.get(1).cloned();
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(env, &fake);

    let agent = env.agent_dir();
    let ws_a_dir = env.root.join("project-a");
    let ws_b_dir = env.root.join("project-b");
    fs::create_dir_all(&ws_a_dir).expect("project a");
    fs::create_dir_all(&ws_b_dir).expect("project b");
    let workspace_a = fs::canonicalize(&ws_a_dir)
        .expect("canonical a")
        .to_string_lossy()
        .into_owned();
    let workspace_b = fs::canonicalize(&ws_b_dir)
        .expect("canonical b")
        .to_string_lossy()
        .into_owned();
    let model_enabled = "model-enabled".to_string();
    let result_new = "FINAL_RESULT_NEW".to_string();
    let result_old = "FINAL_RESULT_OLD".to_string();
    let prompt_secret = "SECRET_PROMPT_TEXT".to_string();

    // Runtime index: two workspaces, runtime/external/unmanaged sessions and
    // three durable runs. The run files carry prompt text/results; door read
    // summaries expose neither prompts nor results.
    let runtime = json!({
        "schema_version": 1,
        "workspaces": [
            {"path": workspace_a, "created_ms": 10, "updated_ms": 10},
            {"path": workspace_b, "created_ms": 20, "updated_ms": 20}
        ],
        "sessions": [
            {"id": "chat-runtime", "harness": enabled, "workspace": workspace_a,
             "title": "Runtime chat", "running": true, "ownership": "runtime",
             "created_ms": 10, "updated_ms": 200},
            {"id": "chat-second", "harness": enabled, "workspace": workspace_b,
             "title": "Second chat", "running": false, "ownership": "runtime",
             "created_ms": 20, "updated_ms": 100},
            {"id": "chat-external", "harness": enabled, "workspace": workspace_a,
             "title": "External chat", "running": false, "ownership": "external",
             "created_ms": 30, "updated_ms": 300},
            {"id": "chat-unmanaged", "harness": enabled, "workspace": workspace_b,
             "title": "Unmanaged chat", "running": false, "ownership": "unmanaged",
             "created_ms": 40, "updated_ms": 400}
        ],
        "runs": [
            {"run": "run-new", "owner": "runtime", "harness": enabled,
             "workspace": workspace_a, "session": "chat-runtime", "state": "completed",
             "background": false, "cancel_requested": false,
             "created_ms": 300, "updated_ms": 310},
            {"run": "run-mid", "owner": "runtime", "harness": enabled,
             "workspace": workspace_b, "session": "chat-second", "state": "failed",
             "background": false, "cancel_requested": false,
             "created_ms": 200, "updated_ms": 250},
            {"run": "run-old", "owner": "runtime", "harness": enabled,
             "workspace": workspace_a, "session": "chat-runtime", "state": "completed",
             "background": false, "cancel_requested": false,
             "created_ms": 100, "updated_ms": 150}
        ]
    });
    fs::write(
        agent.join("runtime.json"),
        serde_json::to_string_pretty(&runtime).expect("runtime JSON"),
    )
    .expect("runtime fixture");

    let runs = agent.join("runs");
    fs::create_dir_all(&runs).expect("runs dir");
    let write_run = |name: &str,
                     workspace: &str,
                     session: &str,
                     state: &str,
                     created: i64,
                     updated: i64,
                     result: Option<&str>,
                     error: Option<&str>,
                     prompt: &str| {
        let file = json!({
            "schema_version": 1,
            "run": name,
            "owner": "runtime",
            "workspace": workspace,
            "harness": enabled,
            "model": model_enabled,
            "variant": "high",
            "session": session,
            "state": state,
            "background": false,
            "accepted": true,
            "sent": true,
            "created_ms": created,
            "updated_ms": updated,
            "result": result,
            "error": error,
            "prompt": {"text": prompt, "choice": {}, "background": false, "attachments": [], "command": null},
            "new_session": {"title": null, "parent": null, "directory": null, "choice": {}}
        });
        fs::write(
            runs.join(format!("{name}.json")),
            serde_json::to_string_pretty(&file).expect("run JSON"),
        )
        .expect("run file");
    };
    write_run(
        "run-new",
        &workspace_a,
        "chat-runtime",
        "completed",
        300,
        310,
        Some(&result_new),
        None,
        &format!("{prompt_secret}_NEW"),
    );
    write_run(
        "run-mid",
        &workspace_b,
        "chat-second",
        "failed",
        200,
        250,
        None,
        Some("NETWORK_DOWN"),
        &format!("{prompt_secret}_MID"),
    );
    write_run(
        "run-old",
        &workspace_a,
        "chat-runtime",
        "completed",
        100,
        150,
        Some(&result_old),
        None,
        &format!("{prompt_secret}_OLD"),
    );

    let cache = agent.join("cache");
    fs::create_dir_all(&cache).expect("cache dir");
    let models = json!({
        "schema_version": 1,
        "models": [
            {"key": model_enabled, "harness": enabled, "variants": ["low", "high"], "context_limit": 128000},
            {"key": "model-disabled", "harness": disabled.clone().unwrap_or_else(|| "other".into()), "variants": [], "context_limit": 1}
        ]
    });
    fs::write(
        cache.join("models.json"),
        serde_json::to_string_pretty(&models).expect("models JSON"),
    )
    .expect("models cache");

    ReadFixture {
        enabled,
        disabled,
        workspace_a,
        workspace_b,
        model_enabled,
        result_new,
        result_old,
        prompt_secret,
    }
}

fn state_snapshot(env: &CliEnv) -> BTreeMap<PathBuf, Vec<u8>> {
    snapshot(&env.home)
}

#[test]
fn t15_status_workspace_models_runs_and_show_human_and_json() {
    let env = CliEnv::new("t15-read-runs");
    // write_read_fixture prewarms cache/models.json, so the models reads here
    // are pure reads. Cache-miss/--refresh side effects are proven separately
    // by t15_models_cache_miss_and_refresh_start_harness_and_update_cache.
    let fixture = write_read_fixture(&env);
    let started: Value = json_doc(&env.run(&["start", "--json"]));
    let port = started["port"].as_u64().expect("port") as u16;
    let pid = started["pid"].as_u64().expect("pid");
    let before = state_snapshot(&env);

    // status --json: door fields + protocol/endpoint.
    let status_output = env.run(&["status", "--json"]);
    assert!(status_output.status.success(), "{}", stderr(&status_output));
    assert!(stderr(&status_output).is_empty());
    let status: Value = serde_json::from_str(stdout(&status_output).trim()).expect("status json");
    assert_eq!(status["protocol"], 4);
    assert_eq!(status["endpoint"], format!("127.0.0.1:{port}"));
    assert_eq!(status["pid"], pid);
    assert_eq!(status["gui_attached"], false);
    assert_eq!(
        status["workspaces"].as_array().expect("workspaces").len(),
        2
    );
    let workspace_paths: Vec<&str> = status["workspaces"]
        .as_array()
        .expect("workspaces")
        .iter()
        .filter_map(|workspace| workspace["path"].as_str())
        .collect();
    assert!(
        workspace_paths.contains(&fixture.workspace_a.as_str()),
        "{status}"
    );
    assert!(workspace_paths.contains(&fixture.workspace_b.as_str()));
    assert_eq!(status["harnesses"][0]["id"], fixture.enabled);
    assert_eq!(status["runs"]["total"], 3);
    assert_eq!(status["runs"]["completed"], 2);
    assert_eq!(status["runs"]["failed"], 1);
    assert_eq!(status["run_summary"]["total"], 3);
    let status_human = env.run(&["status"]);
    assert!(status_human.status.success(), "{}", stderr(&status_human));
    let human = stdout(&status_human);
    assert!(human.contains("protocol: 4"), "{human}");
    assert!(human.contains("gui_attached: false"), "{human}");
    assert!(human.contains("workspaces: 2"), "{human}");
    assert!(human.contains(&fixture.workspace_a), "{human}");
    assert!(human.contains(&fixture.enabled), "{human}");
    assert!(human.contains("runs: total=3"), "{human}");
    assert!(!human.contains(&fixture.prompt_secret), "{human}");

    // workspace list
    let workspace_output = env.run(&["workspace", "list", "--json"]);
    let workspaces: Value = json_doc(&workspace_output);
    let paths: Vec<&str> = workspaces["workspaces"]
        .as_array()
        .expect("workspaces")
        .iter()
        .filter_map(|workspace| workspace["path"].as_str())
        .collect();
    assert_eq!(paths.len(), 2);
    assert!(paths.contains(&fixture.workspace_a.as_str()));
    assert!(paths.contains(&fixture.workspace_b.as_str()));
    let workspace_human = stdout(&env.run(&["workspace", "list"]));
    assert!(
        workspace_human.contains(&fixture.workspace_a),
        "{workspace_human}"
    );
    assert!(
        workspace_human.contains(&fixture.workspace_b),
        "{workspace_human}"
    );

    // models: enabled catalog only, same door shapes, refresh/harness errors.
    let models_output = env.run(&["models", "--json"]);
    assert!(models_output.status.success(), "{}", stderr(&models_output));
    let models: Value = serde_json::from_str(stdout(&models_output).trim()).expect("models json");
    assert!(
        models["models"]
            .as_array()
            .expect("models")
            .iter()
            .any(|model| model == &json!(fixture.model_enabled)),
        "{models}"
    );
    assert!(
        !models["models"]
            .as_array()
            .expect("models")
            .contains(&json!("model-disabled"))
    );
    assert_eq!(models["catalog"][0]["key"], fixture.model_enabled);
    assert_eq!(models["catalog"][0]["variants"], json!(["low", "high"]));
    assert_eq!(models["catalog"][0]["context_limit"], 128000);
    assert!(
        models["harnesses"]
            .as_array()
            .expect("harnesses")
            .iter()
            .any(|row| row["id"] == fixture.enabled)
    );
    let models_human = stdout(&env.run(&["models"]));
    assert!(
        models_human.contains(&fixture.model_enabled),
        "{models_human}"
    );
    assert!(models_human.contains(&fixture.enabled), "{models_human}");
    let one_model = env.run(&["models", "--harness", &fixture.enabled, "--json"]);
    let one_model: Value = json_doc(&one_model);
    assert_eq!(one_model["models"], json!([fixture.model_enabled]));

    let refresh_without_harness = env.run(&["models", "--refresh", "--json"]);
    assert_eq!(refresh_without_harness.status.code(), Some(1));
    assert!(stdout(&refresh_without_harness).is_empty());
    assert!(
        stderr(&refresh_without_harness).contains("invalid: refresh requires a harness"),
        "{}",
        stderr(&refresh_without_harness)
    );
    let unknown_harness = env.run(&["models", "--harness", "missing-harness", "--json"]);
    assert_eq!(unknown_harness.status.code(), Some(1));
    assert!(stdout(&unknown_harness).is_empty());
    assert!(
        stderr(&unknown_harness).contains("unknown: harness missing-harness"),
        "{}",
        stderr(&unknown_harness)
    );
    if let Some(disabled) = &fixture.disabled {
        let disabled_models = env.run(&["models", "--harness", disabled, "--json"]);
        assert_eq!(disabled_models.status.code(), Some(1));
        assert!(stdout(&disabled_models).is_empty());
        assert!(
            stderr(&disabled_models).contains(&format!("disabled: harness {disabled} is disabled")),
            "{}",
            stderr(&disabled_models)
        );
    }

    // runs: newest first, default limit, --limit N, 0=all, no prompts/results.
    let runs_output = env.run(&["runs", "--json"]);
    assert!(runs_output.status.success(), "{}", stderr(&runs_output));
    let runs_text = stdout(&runs_output);
    let runs: Value = serde_json::from_str(runs_text.trim()).expect("runs json");
    let ids: Vec<&str> = runs["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .filter_map(|run| run["run"].as_str())
        .collect();
    assert_eq!(ids, vec!["run-new", "run-mid", "run-old"]);
    assert!(!runs_text.contains(&fixture.prompt_secret), "{runs_text}");
    assert!(!runs_text.contains(&fixture.result_new), "{runs_text}");
    assert!(!runs_text.contains(&fixture.result_old), "{runs_text}");
    assert_eq!(runs["runs"][1]["error"], "NETWORK_DOWN");
    let runs_human = stdout(&env.run(&["runs"]));
    let pos_new = runs_human.find("run-new").expect("run-new");
    let pos_mid = runs_human.find("run-mid").expect("run-mid");
    let pos_old = runs_human.find("run-old").expect("run-old");
    assert!(pos_new < pos_mid && pos_mid < pos_old, "{runs_human}");
    assert!(runs_human.contains("NETWORK_DOWN"), "{runs_human}");
    assert!(!runs_human.contains(&fixture.prompt_secret), "{runs_human}");
    assert!(!runs_human.contains(&fixture.result_new), "{runs_human}");

    let limited: Value = json_doc(&env.run(&["runs", "--limit", "2", "--json"]));
    let limited_ids: Vec<&str> = limited["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .filter_map(|run| run["run"].as_str())
        .collect();
    assert_eq!(limited_ids, vec!["run-new", "run-mid"]);
    let all: Value = json_doc(&env.run(&["runs", "--limit", "0", "--json"]));
    assert_eq!(all["runs"].as_array().expect("runs").len(), 3);

    // runs show: snapshot includes result but never prompts.
    let show_output = env.run(&["runs", "show", "run-new", "--json"]);
    assert!(show_output.status.success(), "{}", stderr(&show_output));
    let show_text = stdout(&show_output);
    let snapshot: Value = serde_json::from_str(show_text.trim()).expect("snapshot json");
    assert_eq!(snapshot["run"], "run-new");
    assert_eq!(snapshot["state"], "completed");
    assert_eq!(snapshot["result"], fixture.result_new);
    assert_eq!(snapshot["model"], fixture.model_enabled);
    assert_eq!(snapshot["variant"], "high");
    assert!(!show_text.contains(&fixture.prompt_secret), "{show_text}");
    let show_human = stdout(&env.run(&["runs", "show", "run-new"]));
    assert!(show_human.contains("run: run-new"), "{show_human}");
    assert!(show_human.contains(&fixture.result_new), "{show_human}");
    assert!(!show_human.contains(&fixture.prompt_secret), "{show_human}");
    let unknown_run = env.run(&["runs", "show", "missing-run", "--json"]);
    assert_eq!(unknown_run.status.code(), Some(1));
    assert!(stdout(&unknown_run).is_empty());
    assert!(
        stderr(&unknown_run).contains("not-found: run missing-run"),
        "{}",
        stderr(&unknown_run)
    );

    // None of the read commands wrote state files.
    assert_eq!(
        state_snapshot(&env),
        before,
        "read commands changed/created agent state"
    );
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[test]
fn t15_chat_list_and_harness_list_health_human_and_json() {
    let env = CliEnv::new("t15-read-chats");
    let fixture = write_read_fixture(&env);
    let _started: Value = json_doc(&env.run(&["start", "--json"]));
    let before = state_snapshot(&env);

    // chat list: runtime-owned only; external/unmanaged are excluded.
    let chat_output = env.run(&["chat", "list", "--json"]);
    assert!(chat_output.status.success(), "{}", stderr(&chat_output));
    let chats_text = stdout(&chat_output);
    let chats: Value = serde_json::from_str(chats_text.trim()).expect("chats json");
    let ids: Vec<&str> = chats["chats"]
        .as_array()
        .expect("chats")
        .iter()
        .filter_map(|chat| chat["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["chat-runtime", "chat-second"], "{chats}");
    assert_eq!(chats["sessions"], chats["chats"]);
    assert!(!chats_text.contains("chat-external"), "{chats_text}");
    assert!(!chats_text.contains("chat-unmanaged"), "{chats_text}");
    let first = &chats["chats"][0];
    assert_eq!(first["session_id"], "chat-runtime");
    assert_eq!(first["title"], "Runtime chat");
    assert_eq!(first["harness"], fixture.enabled);
    assert_eq!(first["workspace"], fixture.workspace_a);
    // The fixture persists chat-runtime as running=true with only terminal
    // runs. Start recovery must heal that stale row instead of leaving a
    // permanent spinner and SessionBusy refusals.
    assert_eq!(first["running"], false);
    let chat_human = stdout(&env.run(&["chat", "list"]));
    assert!(chat_human.contains("chat-runtime"), "{chat_human}");
    assert!(chat_human.contains("Runtime chat"), "{chat_human}");
    assert!(!chat_human.contains("chat-external"), "{chat_human}");
    assert!(!chat_human.contains("chat-unmanaged"), "{chat_human}");

    let filtered = env.run(&["chat", "list", "--harness", &fixture.enabled, "--json"]);
    let filtered: Value = json_doc(&filtered);
    assert_eq!(filtered["chats"].as_array().expect("chats").len(), 2);
    let unknown_filter = env.run(&["chat", "list", "--harness", "missing-harness", "--json"]);
    assert_eq!(unknown_filter.status.code(), Some(1));
    assert!(stdout(&unknown_filter).is_empty());
    assert!(
        stderr(&unknown_filter).contains("unknown: harness missing-harness"),
        "{}",
        stderr(&unknown_filter)
    );
    if let Some(disabled) = &fixture.disabled {
        let disabled_filter = env.run(&["chat", "list", "--harness", disabled, "--json"]);
        assert_eq!(disabled_filter.status.code(), Some(1));
        assert!(
            stderr(&disabled_filter).contains(&format!("disabled: harness {disabled} is disabled")),
            "{}",
            stderr(&disabled_filter)
        );
    }

    // chat show unknown is a named exit 1; no transcript for read surfaces.
    let unknown_chat = env.run(&["chat", "show", "missing-session", "--json"]);
    assert_eq!(unknown_chat.status.code(), Some(1));
    assert!(stdout(&unknown_chat).is_empty());
    assert!(
        stderr(&unknown_chat).contains("not-found: session missing-session"),
        "{}",
        stderr(&unknown_chat)
    );
    assert!(!chats_text.contains("SECRET_PROMPT"), "{chats_text}");

    // harness list: enabled only, availability/state/connection/capabilities.
    let harness_output = env.run(&["harness", "list", "--json"]);
    assert!(
        harness_output.status.success(),
        "{}",
        stderr(&harness_output)
    );
    let harnesses_text = stdout(&harness_output);
    let harnesses: Value = serde_json::from_str(harnesses_text.trim()).expect("harnesses json");
    let rows = harnesses["harnesses"].as_array().expect("harnesses");
    assert!(
        rows.iter().any(|row| row["id"] == fixture.enabled),
        "{harnesses}"
    );
    assert!(
        rows.iter()
            .all(|row| row["id"] != json!(fixture.disabled.clone().unwrap_or_default()))
    );
    let row = &rows[0];
    assert_eq!(row["enabled"], true);
    assert!(row["available"].is_boolean());
    assert!(row["state"].is_string());
    assert!(row["connection"].is_string());
    assert!(row["capabilities"].is_object());
    let harness_human = stdout(&env.run(&["harness", "list"]));
    assert!(harness_human.contains(&fixture.enabled), "{harness_human}");
    assert!(harness_human.contains("capabilities="), "{harness_human}");

    // harness health: metadata + health for one enabled harness.
    let health_output = env.run(&["harness", "health", &fixture.enabled, "--json"]);
    assert!(health_output.status.success(), "{}", stderr(&health_output));
    let health: Value = serde_json::from_str(stdout(&health_output).trim()).expect("health json");
    assert_eq!(health["id"], fixture.enabled);
    assert_eq!(health["metadata"]["id"], fixture.enabled);
    assert!(health["state"].is_string());
    assert_eq!(health["health"]["state"], health["state"]);
    assert!(health["capabilities"].is_object());
    assert!(health["connection"].is_string());
    let health_human = stdout(&env.run(&["harness", "health", &fixture.enabled]));
    assert!(
        health_human.contains(&format!("harness: {}", fixture.enabled)),
        "{health_human}"
    );
    assert!(health_human.contains("state:"), "{health_human}");

    let unknown_health = env.run(&["harness", "health", "missing-harness", "--json"]);
    assert_eq!(unknown_health.status.code(), Some(1));
    assert!(stdout(&unknown_health).is_empty());
    assert!(
        stderr(&unknown_health).contains("unknown: harness missing-harness"),
        "{}",
        stderr(&unknown_health)
    );
    if let Some(disabled) = &fixture.disabled {
        let disabled_health = env.run(&["harness", "health", disabled, "--json"]);
        assert_eq!(disabled_health.status.code(), Some(1));
        assert!(stdout(&disabled_health).is_empty());
        assert!(
            stderr(&disabled_health).contains(&format!("disabled: harness {disabled} is disabled")),
            "{}",
            stderr(&disabled_health)
        );
    }

    assert_eq!(
        state_snapshot(&env),
        before,
        "read commands changed/created agent state"
    );
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

type FakeReadHandler = Arc<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// A fake protocol-4 door for read-command output tests that need a transcript
/// without starting a real harness backend.
struct FakeReadDoor {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeReadDoor {
    fn start(env: &CliEnv, handler: FakeReadHandler) -> Self {
        let endpoint = env.agent_dir();
        fs::create_dir_all(&endpoint).expect("endpoint dir");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("fake read listener");
        let port = listener.local_addr().expect("fake read addr").port();
        fs::write(endpoint.join("ipc.port"), format!("{port}\n")).expect("port file");
        fs::write(endpoint.join("ipc.token"), "fake-read-token\n").expect("token file");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_fake_read_connection(stream, Arc::clone(&handler));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for FakeReadDoor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_fake_read_connection(
    stream: std::net::TcpStream,
    handler: FakeReadHandler,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    writeln!(writer, "{}", json!({"ok": true}))?;
    writer.flush()?;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(frame) => frame,
            Err(_) => return Ok(()),
        };
        let id = frame.get("id").cloned().unwrap_or(json!(1));
        let answer = match frame.get("cmd").and_then(Value::as_str) {
            Some("ping") => {
                json!({"id": id, "ok": true, "version": 4, "app": "warp-agent"})
            }
            Some("shutdown") => json!({"id": id, "ok": true, "shutting_down": true}),
            _ => match handler(&frame) {
                Ok(payload) => {
                    let mut answer = json!({"id": id, "ok": true});
                    if let Some(object) = payload.as_object() {
                        for (key, value) in object {
                            if key != "id" && key != "ok" {
                                answer[key] = value.clone();
                            }
                        }
                    }
                    answer
                }
                Err(error) => json!({"id": id, "ok": false, "error": error}),
            },
        };
        writeln!(writer, "{}", answer)?;
        writer.flush()?;
    }
}

#[test]
fn t15_chat_show_is_explicit_bounded_and_read_only() {
    // Fake protocol-4 door: proves CLI output/bounding and that a read-only
    // door interaction creates no files. Real-host harness-start side effects
    // for explicit chat show are proven separately by
    // t15_chat_show_real_host_starts_harness_and_returns_transcript.
    let env = CliEnv::new("t15-chat-show");
    let handler: FakeReadHandler = Arc::new(|frame: &Value| -> Result<Value, String> {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "session" => {
                let session = frame["params"]["session"].as_str().unwrap_or("");
                if session != "chat-long" {
                    return Err(format!("not-found: session {session}"));
                }
                Ok(json!({
                    "session": session,
                    "session_id": session,
                    "title": "Long transcript chat",
                    "harness": "opencode",
                    "running": false,
                    "ownership": "runtime",
                    "parent": null,
                    "directory": "/tmp/chat-workspace",
                    "updated_ms": 20,
                    "created_ms": 10,
                    "origin": null
                }))
            }
            "transcript" => {
                let messages: Vec<Value> = (0..300)
                    .map(|index| {
                        json!({
                            "message": {
                                "id": format!("m{index}"),
                                "role": if index % 2 == 0 { "user" } else { "assistant" },
                                "created_ms": index,
                                "completed_ms": null,
                                "error": null
                            },
                            "parts": [{
                                "id": format!("p{index}"),
                                "payload": {"kind": "text", "text": format!("message-text-{index}")}
                            }]
                        })
                    })
                    .collect();
                Ok(json!({"messages": messages}))
            }
            other => Err(format!("unsupported: {other}")),
        }
    });
    let _door = FakeReadDoor::start(&env, handler);
    let before = snapshot(&env.home);

    let json_output = env.run(&["chat", "show", "chat-long", "--json"]);
    assert!(json_output.status.success(), "{}", stderr(&json_output));
    assert!(stderr(&json_output).is_empty());
    let text = stdout(&json_output);
    let report: Value = serde_json::from_str(text.trim()).expect("chat show json");
    assert_eq!(report["id"], "chat-long");
    assert_eq!(report["session"]["id"], "chat-long");
    assert_eq!(report["title"], "Long transcript chat");
    assert_eq!(report["harness"], "opencode");
    assert_eq!(report["workspace"], "/tmp/chat-workspace");
    assert_eq!(report["message_count"], 300);
    assert_eq!(report["shown_messages"], 200);
    assert_eq!(report["truncated"], true);
    let messages = report["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 200);
    assert_eq!(
        messages[0]["message"]["id"], "m100",
        "newest 200 messages retained"
    );
    assert_eq!(messages[199]["message"]["id"], "m299");
    assert_eq!(
        report["transcript"]["messages"].as_array().unwrap().len(),
        200
    );
    assert_eq!(report["transcript"]["message_count"], 300);
    assert_eq!(report["transcript"]["truncated"], true);
    assert!(
        !text.contains("message-text-0"),
        "older transcript is omitted"
    );
    assert!(
        !text.contains("message-text-99"),
        "older transcript is omitted"
    );
    assert!(text.contains("message-text-299"));

    let human_output = env.run(&["chat", "show", "chat-long"]);
    assert!(human_output.status.success(), "{}", stderr(&human_output));
    let human = stdout(&human_output);
    assert!(human.contains("session: chat-long"), "{human}");
    assert!(human.contains("title: Long transcript chat"), "{human}");
    assert!(human.contains("message-text-299"), "{human}");
    assert!(human.contains("truncated"), "{human}");
    assert_eq!(
        human.matches("message-text-").count(),
        200,
        "human transcript is bounded to the newest 200 messages"
    );
    assert!(!human.contains("message-text-0"), "{human}");

    let missing = env.run(&["chat", "show", "missing-session", "--json"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stdout(&missing).is_empty());
    assert!(
        stderr(&missing).contains("not-found: session missing-session"),
        "{}",
        stderr(&missing)
    );

    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.agent_dir().join("start.lock").exists());
    assert!(!env.logs_dir().exists());
    assert_eq!(
        snapshot(&env.home),
        before,
        "chat show read commands wrote nothing"
    );
}

#[test]
fn t15_read_commands_reject_old_owner_passively_and_usage_errors_exit_two() {
    let env = CliEnv::new("t15-read-old");
    let owner = FakeOldOwner::start(&env, 3, "old-read-token");
    let before = snapshot(&env.home);
    for args in [
        vec!["status", "--json"],
        vec!["models", "--json"],
        vec!["runs", "show", "run-1", "--json"],
        vec!["chat", "list", "--json"],
        vec!["chat", "show", "chat-1", "--json"],
        vec!["harness", "list", "--json"],
        vec!["harness", "health", "opencode", "--json"],
    ] {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?}");
        let error = stderr(&output);
        assert!(
            error.contains("old Warp Agent window owns the door") && error.contains("protocol 3"),
            "{args:?}: {error}"
        );
    }
    assert_eq!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::OldProtocol { version: Some(3) },
        "read commands never kill or steal an old owner"
    );
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.agent_dir().join("start.lock").exists());
    assert_eq!(
        snapshot(&env.home),
        before,
        "passive reads altered no files"
    );
    drop(owner);

    let usage_env = CliEnv::new("t15-read-usage");
    for args in [
        vec!["status", "extra"],
        vec!["status", "--bogus"],
        vec!["status", "--json", "--json"],
        vec!["models", "extra"],
        vec!["models", "--harness"],
        vec!["models", "--harness", "--json"],
        vec!["models", "--refresh", "--refresh"],
        vec!["models", "--harness", "a", "--harness", "b"],
        vec!["models", "--harness", ""],
        vec!["models", "--harness", "   "],
        vec!["runs", "--limit"],
        vec!["runs", "--limit", "abc"],
        vec!["runs", "--limit", "-1"],
        vec!["runs", "--limit", "1", "--limit", "2"],
        vec!["runs", "show"],
        vec!["runs", "show", ""],
        vec!["runs", "show", "   "],
        vec!["runs", "show", "a", "b"],
        vec!["runs", "--limit", "2", "show", "run"],
        vec!["runs", "show", "--limit", "2", "run"],
        vec!["runs", "bogus"],
        vec!["workspace"],
        vec!["workspace", "bogus"],
        vec!["workspace", "list", "extra"],
        vec!["chat"],
        vec!["chat", "bogus"],
        vec!["chat", "list", "extra"],
        vec!["chat", "list", "--harness"],
        vec!["chat", "list", "--harness", ""],
        vec!["chat", "show"],
        vec!["chat", "show", ""],
        vec!["chat", "show", "   "],
        vec!["chat", "show", "a", "b"],
        vec!["chat", "show", "--bogus"],
        vec!["harness"],
        vec!["harness", "bogus"],
        vec!["harness", "list", "extra"],
        vec!["harness", "health"],
        vec!["harness", "health", ""],
        vec!["harness", "health", "   "],
        vec!["harness", "health", "a", "b"],
    ] {
        let output = usage_env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: stderr={}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?} leaked stdout");
        assert!(!stderr(&output).is_empty(), "{args:?} missing usage/error");
        assert!(
            usage_env.home.read_dir().expect("home").next().is_none(),
            "usage error {args:?} touched state"
        );
    }
    for args in [
        vec!["status", "--help"],
        vec!["status", "-h"],
        vec!["models", "--help"],
        vec!["runs", "--help"],
        vec!["runs", "show", "--help"],
        vec!["workspace", "--help"],
        vec!["chat", "--help"],
        vec!["chat", "list", "--help"],
        vec!["harness", "--help"],
        vec!["harness", "health", "--help"],
    ] {
        let output = usage_env.run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(stdout(&output).contains("Usage:"), "{args:?}");
        assert!(stderr(&output).is_empty(), "{args:?}");
        assert!(
            usage_env.home.read_dir().expect("home").next().is_none(),
            "help {args:?} touched state"
        );
    }
}

#[test]
fn t15_models_forwards_optional_harness_and_refresh_flags() {
    let env = CliEnv::new("t15-models-flags");
    let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_handler = Arc::clone(&seen);
    let handler: FakeReadHandler = Arc::new(move |frame: &Value| -> Result<Value, String> {
        if frame.get("cmd").and_then(Value::as_str) != Some("models") {
            return Err(format!("unsupported: {frame}"));
        }
        seen_handler.lock().expect("seen").push(frame.clone());
        Ok(json!({
            "models": ["m1"],
            "catalog": [{"key": "m1", "harness": "opencode", "variants": ["low"], "context_limit": 1000}],
            "harnesses": [{"id": "opencode", "label": "OpenCode"}]
        }))
    });
    let _door = FakeReadDoor::start(&env, handler);

    let output = env.run(&["models", "--harness", "opencode", "--refresh", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let document: Value = serde_json::from_str(stdout(&output).trim()).expect("models json");
    assert_eq!(document["models"], json!(["m1"]));
    assert_eq!(document["catalog"][0]["key"], "m1");
    assert_eq!(document["harnesses"][0]["id"], "opencode");

    let plain = env.run(&["models", "--json"]);
    assert!(plain.status.success(), "{}", stderr(&plain));
    let human = env.run(&["models"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(stdout(&human).contains("m1"), "{}", stdout(&human));

    let frames = seen.lock().expect("seen").clone();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["harness"], "opencode");
    assert_eq!(frames[0]["refresh"], true);
    assert!(frames[1].get("harness").is_none());
    assert!(frames[1].get("refresh").is_none());
    assert!(frames[2].get("harness").is_none());
    assert!(frames[2].get("refresh").is_none());
}

#[test]
fn t15_chat_list_excludes_hidden_background_sessions() {
    let env = CliEnv::new("t15-hidden-chat");
    let ids = builtin_harness_ids();
    let enabled = ids[0].clone();
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let agent = env.agent_dir();
    let ws_dir = env.root.join("project-hidden");
    fs::create_dir_all(&ws_dir).expect("workspace");
    let workspace = fs::canonicalize(&ws_dir)
        .expect("canonical")
        .to_string_lossy()
        .into_owned();
    let runtime = json!({
        "schema_version": 1,
        "workspaces": [{"path": workspace, "created_ms": 1, "updated_ms": 1}],
        "sessions": [
            {"id": "chat-visible", "harness": enabled, "workspace": workspace,
             "title": "Visible runtime chat", "running": false, "ownership": "runtime",
             "created_ms": 10, "updated_ms": 20},
            {"id": "chat-hidden", "harness": "ghost-harness", "workspace": workspace,
             "title": "Hidden background chat", "running": true, "ownership": "runtime",
             "created_ms": 10, "updated_ms": 20}
        ],
        "runs": [
            {"run": "run-hidden", "owner": "runtime", "harness": "ghost-harness",
             "workspace": workspace, "session": "chat-hidden", "state": "queued",
             "background": true, "cancel_requested": false,
             "created_ms": 10, "updated_ms": 20}
        ]
    });
    fs::write(
        agent.join("runtime.json"),
        serde_json::to_string_pretty(&runtime).expect("runtime JSON"),
    )
    .expect("runtime");
    let runs = agent.join("runs");
    fs::create_dir_all(&runs).expect("runs");
    let run = json!({
        "schema_version": 1,
        "run": "run-hidden",
        "owner": "runtime",
        "workspace": workspace,
        "harness": "ghost-harness",
        "session": "chat-hidden",
        "session_ownership": "runtime",
        "state": "queued",
        "background": true,
        "session_created_by_run": true,
        "created_ms": 10,
        "updated_ms": 20,
        "prompt": {"text": "hidden prompt", "choice": {}, "background": true, "attachments": [], "command": null},
        "new_session": {"title": null, "parent": null, "directory": null, "choice": {}}
    });
    fs::write(
        runs.join("run-hidden.json"),
        serde_json::to_string_pretty(&run).expect("run JSON"),
    )
    .expect("run file");

    let started = env.run(&["start", "--json"]);
    assert!(started.status.success(), "start: {}", stderr(&started));
    let output = env.run(&["chat", "list", "--json"]);
    assert!(output.status.success(), "chat list: {}", stderr(&output));
    let text = stdout(&output);
    let report: Value = serde_json::from_str(text.trim()).expect("chats json");
    let ids: Vec<&str> = report["chats"]
        .as_array()
        .expect("chats")
        .iter()
        .filter_map(|chat| chat["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["chat-visible"], "{report}");
    assert!(!text.contains("chat-hidden"), "{text}");
    let human = stdout(&env.run(&["chat", "list"]));
    assert!(human.contains("chat-visible"), "{human}");
    assert!(!human.contains("chat-hidden"), "{human}");
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[cfg(unix)]
fn write_fake_opencode(env: &CliEnv, model_file: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let script = env.root.join("bin").join("fake-opencode");
    fs::create_dir_all(script.parent().expect("bin parent")).expect("bin dir");
    let marker = marker
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    let model_file = model_file
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    let body = format!(
        r#"#!/usr/bin/env python3
import http.server, json, pathlib, sys, time
marker = pathlib.Path('{marker}')
model_file = pathlib.Path('{model_file}')
marker.parent.mkdir(parents=True, exist_ok=True)
marker.write_text('started\n')
args = sys.argv[1:]
port = int(args[args.index('--port') + 1])
def current_model():
    try:
        text = model_file.read_text().strip()
    except Exception:
        text = ''
    return text or 'fake/model-initial'
def providers():
    key = current_model()
    if '/' in key:
        provider, name = key.split('/', 1)
    else:
        provider, name = 'fake', key
    return {{'providers': [{{'id': provider, 'name': provider, 'models': {{name: {{'variants': {{'low': {{}}, 'high': {{}}}}, 'limit': {{'context': 64000}}}}}}}}]}}
class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    def log_message(self, *args):
        pass
    def send_json(self, value, code=200):
        data = json.dumps(value).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(data)
        self.wfile.flush()
    def do_GET(self):
        path = self.path.split('?', 1)[0]
        if path == '/global/health':
            self.send_json({{}})
        elif path == '/config/providers':
            self.send_json(providers())
        elif path.startswith('/session/') and path.endswith('/message'):
            session = path.split('/')[2]
            messages = [
                {{'info': {{'id': 'u1', 'sessionID': session, 'role': 'user', 'time': {{'created': 1}}}},
                  'parts': [{{'id': 'p1', 'sessionID': session, 'messageID': 'u1', 'type': 'text', 'text': 'REAL_PROMPT_FROM_FAKE_OPENCODE'}}]}},
                {{'info': {{'id': 'a1', 'sessionID': session, 'role': 'assistant', 'time': {{'created': 2, 'completed': 3}}}},
                  'parts': [{{'id': 'p2', 'sessionID': session, 'messageID': 'a1', 'type': 'text', 'text': 'REAL_TRANSCRIPT_ANSWER'}}]}},
            ]
            self.send_json(messages)
        elif path == '/session':
            self.send_json([])
        elif path == '/event':
            self.send_json({{}}, 404)
        else:
            self.send_json({{}}, 404)
    def do_POST(self):
        self.send_json({{}}, 404)
server = http.server.ThreadingHTTPServer(('127.0.0.1', port), Handler)
server.serve_forever()
"#
    );
    fs::write(&script, body).expect("fake opencode script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("fake opencode mode");
    script
}

#[cfg(unix)]
#[test]
fn t15_models_cache_miss_and_refresh_start_harness_and_update_cache() {
    let env = CliEnv::new("t15-models-sidefx");
    let marker = env.root.join("fake-opencode-started");
    let model_file = env.root.join("fake-model");
    fs::write(&model_file, "fake/model-initial").expect("model control");
    let fake = write_fake_opencode(&env, &model_file, &marker);
    write_clean_settings(&env, &fake);
    // The door's default workspace for a fresh host is General; make it real
    // so the fake harness can spawn there.
    fs::create_dir_all(env.agent_dir().join("general")).expect("general workspace");
    let enabled = builtin_harness_ids()[0].clone();
    let _started: Value = json_doc(&env.run(&["start", "--json"]));
    assert!(
        !marker.exists(),
        "host start alone must not start an enabled harness"
    );
    let cache = env.agent_dir().join("cache").join("models.json");
    assert!(!cache.exists(), "no model cache before models query");

    // Cache miss (empty catalog, no --harness): door refreshes default harness.
    let output = env.run(&["models", "--json"]);
    assert!(
        output.status.success(),
        "models cache miss: stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    let document: Value = serde_json::from_str(stdout(&output).trim()).expect("models json");
    assert!(
        document["models"]
            .as_array()
            .expect("models")
            .contains(&json!("fake/model-initial")),
        "{document}"
    );
    assert!(
        marker.exists(),
        "models cache miss started the fake harness"
    );
    let cache_text = fs::read_to_string(&cache).expect("model cache written");
    assert!(cache_text.contains("fake/model-initial"), "{cache_text}");

    // --refresh re-reads the backend and rewrites the host model cache.
    fs::write(&model_file, "fake/model-refreshed").expect("model control updated");
    let refresh = env.run(&["models", "--harness", &enabled, "--refresh", "--json"]);
    assert!(
        refresh.status.success(),
        "models refresh: stdout={} stderr={}",
        stdout(&refresh),
        stderr(&refresh)
    );
    let refreshed: Value = serde_json::from_str(stdout(&refresh).trim()).expect("refresh json");
    assert!(
        refreshed["models"]
            .as_array()
            .expect("models")
            .contains(&json!("fake/model-refreshed")),
        "{refreshed}"
    );
    let cache_after = fs::read_to_string(&cache).expect("model cache refreshed");
    assert!(
        cache_after.contains("fake/model-refreshed"),
        "{cache_after}"
    );
    assert!(
        !cache_after.contains("fake/model-initial"),
        "refresh replaced the old harness catalog: {cache_after}"
    );

    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[cfg(unix)]
#[test]
fn t15_chat_show_real_host_starts_harness_and_returns_transcript() {
    let env = CliEnv::new("t15-chat-show-real");
    let marker = env.root.join("fake-opencode-started");
    let model_file = env.root.join("fake-model");
    fs::write(&model_file, "fake/model-initial").expect("model control");
    let fake = write_fake_opencode(&env, &model_file, &marker);
    write_clean_settings(&env, &fake);
    let enabled = builtin_harness_ids()[0].clone();
    let agent = env.agent_dir();
    let workspace_dir = env.root.join("real-chat-workspace");
    fs::create_dir_all(&workspace_dir).expect("workspace");
    let workspace = fs::canonicalize(&workspace_dir)
        .expect("canonical workspace")
        .to_string_lossy()
        .into_owned();
    let runtime = json!({
        "schema_version": 1,
        "workspaces": [{"path": workspace, "created_ms": 10, "updated_ms": 10}],
        "sessions": [
            {"id": "chat-real", "harness": enabled, "workspace": workspace,
             "title": "Real transcript chat", "running": false, "ownership": "runtime",
             "created_ms": 10, "updated_ms": 20}
        ],
        "runs": []
    });
    fs::write(
        agent.join("runtime.json"),
        serde_json::to_string_pretty(&runtime).expect("runtime JSON"),
    )
    .expect("runtime state");
    let before_runtime = fs::read_to_string(agent.join("runtime.json")).expect("runtime before");

    let _started: Value = json_doc(&env.run(&["start", "--json"]));
    assert!(
        !marker.exists(),
        "host start/session listing must not start the session's harness"
    );
    let output = env.run(&["chat", "show", "chat-real", "--json"]);
    assert!(
        output.status.success(),
        "chat show real host: stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    let report: Value = serde_json::from_str(text.trim()).expect("chat show json");
    assert_eq!(report["id"], "chat-real");
    assert_eq!(report["title"], "Real transcript chat");
    let messages = report["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "{report}");
    let serialized = messages
        .iter()
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        serialized.contains("REAL_PROMPT_FROM_FAKE_OPENCODE"),
        "{serialized}"
    );
    assert!(
        serialized.contains("REAL_TRANSCRIPT_ANSWER"),
        "{serialized}"
    );
    assert!(
        marker.exists(),
        "explicit chat show started the fake harness"
    );

    let human = env.run(&["chat", "show", "chat-real"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("REAL_TRANSCRIPT_ANSWER"),
        "{}",
        stdout(&human)
    );

    let _ = before_runtime;
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[test]
fn t15_read_commands_report_auth_refusal_and_timeout_without_autostart() {
    use std::io::{BufRead as _, BufReader, Write as _};

    // Auth refusal: the door rejects the published token.
    let env = CliEnv::new("t15-auth-refused");
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("auth listener");
    let port = listener.local_addr().expect("auth addr").port();
    fs::create_dir_all(env.agent_dir()).expect("agent dir");
    fs::write(env.agent_dir().join("ipc.port"), format!("{port}\n")).expect("port");
    fs::write(env.agent_dir().join("ipc.token"), "refused-token\n").expect("token");
    let before = snapshot(&env.home);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("auth accept");
        let mut writer = stream.try_clone().expect("auth clone");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("auth line");
        writeln!(writer, "{}", json!({"ok": false, "error": "auth"})).expect("auth refusal");
        writer.flush().expect("flush");
    });
    let output = env.run(&["status", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("rejected the endpoint token"),
        "named auth refusal: {}",
        stderr(&output)
    );
    server.join().expect("auth server");
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.agent_dir().join("start.lock").exists());
    assert!(!env.logs_dir().exists());
    assert_eq!(snapshot(&env.home), before, "auth refusal wrote nothing");

    // Timeout: welcome arrives, but the protocol-4 ping never answers.
    let env = CliEnv::new("t15-connect-timeout");
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("timeout listener");
    let port = listener.local_addr().expect("timeout addr").port();
    fs::create_dir_all(env.agent_dir()).expect("agent dir");
    fs::write(env.agent_dir().join("ipc.port"), format!("{port}\n")).expect("port");
    fs::write(env.agent_dir().join("ipc.token"), "silent-token\n").expect("token");
    let before = snapshot(&env.home);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("timeout accept");
        let mut writer = stream.try_clone().expect("timeout clone");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("auth line");
        writeln!(writer, "{}", json!({"ok": true})).expect("welcome");
        writer.flush().expect("flush");
        // Hold the connection without answering the ping: the client's
        // authenticated ping wait must time out boundedly.
        std::thread::sleep(Duration::from_millis(2300));
        drop(writer);
    });
    let started = Instant::now();
    let output = env.run(&["status", "--json"]);
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("did not answer within"),
        "named timeout: {}",
        stderr(&output)
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "timeout wait is bounded: {elapsed:?}"
    );
    server.join().expect("timeout server");
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.agent_dir().join("start.lock").exists());
    assert!(!env.logs_dir().exists());
    assert_eq!(snapshot(&env.home), before, "timeout wrote nothing");
}

const FAKE_ACTION_CLOSE: &str = "__fake-action-close__";
type FakeActionHandler = Arc<dyn Fn(usize, &Value) -> Result<Value, String> + Send + Sync>;

/// Protocol-4 fake door for action-command probes. It serves connections
/// sequentially so tests can drop one mid-operation and accept the CLI's
/// reconnect; a handler may return `FAKE_ACTION_CLOSE` to close without an
/// answer.
struct FakeActionDoor {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeActionDoor {
    fn start(env: &CliEnv, handler: FakeActionHandler) -> Self {
        let endpoint = env.agent_dir();
        fs::create_dir_all(&endpoint).expect("endpoint dir");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("fake action listener");
        let port = listener.local_addr().expect("fake action addr").port();
        fs::write(endpoint.join("ipc.port"), format!("{port}\n")).expect("port file");
        fs::write(endpoint.join("ipc.token"), "fake-action-token\n").expect("token file");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut connection = 0usize;
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ =
                            handle_fake_action_connection(stream, connection, Arc::clone(&handler));
                        connection += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for FakeActionDoor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_fake_action_connection(
    stream: std::net::TcpStream,
    connection: usize,
    handler: FakeActionHandler,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    writeln!(writer, "{}", json!({"ok": true}))?;
    writer.flush()?;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(frame) => frame,
            Err(_) => return Ok(()),
        };
        let id = frame.get("id").cloned().unwrap_or(json!(1));
        match frame.get("cmd").and_then(Value::as_str) {
            Some("ping") => {
                writeln!(
                    writer,
                    "{}",
                    json!({"id": id, "ok": true, "version": 4, "app": "warp-agent"})
                )?;
                writer.flush()?;
            }
            Some("shutdown") => {
                writeln!(
                    writer,
                    "{}",
                    json!({"id": id, "ok": true, "shutting_down": true})
                )?;
                writer.flush()?;
            }
            _ => match handler(connection, &frame) {
                Ok(payload) => {
                    let mut answer = json!({"id": id, "ok": true});
                    if let Some(object) = payload.as_object() {
                        for (key, value) in object {
                            if key != "id" && key != "ok" {
                                answer[key] = value.clone();
                            }
                        }
                    }
                    writeln!(writer, "{}", answer)?;
                    writer.flush()?;
                }
                Err(error) if error == FAKE_ACTION_CLOSE => return Ok(()),
                Err(error) => {
                    writeln!(writer, "{}", json!({"id": id, "ok": false, "error": error}))?;
                    writer.flush()?;
                }
            },
        }
    }
}

fn action_snapshot(run: &str, state: &str, result: Option<&str>, error: Option<&str>) -> Value {
    json!({
        "run": run,
        "state": state,
        "owner": "runtime",
        "harness": "opencode",
        "workspace": "/tmp/action-workspace",
        "model": null,
        "variant": null,
        "session": "session-1",
        "background": false,
        "created_at": 10,
        "updated_at": 20,
        "result": result,
        "error": error,
        "recovery_attempts": 0,
        "cancel_requested": false,
        "accepted": true,
        "sent": true,
        "last_progress": null
    })
}

#[test]
fn t16_run_no_wait_background_and_followup_forward_request_fields() {
    let env = CliEnv::new("t16-run-nowait");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = Arc::clone(&seen);
    let handler: FakeActionHandler = Arc::new(move |_connection, frame: &Value| {
        match frame.get("cmd").and_then(Value::as_str) {
            Some("status") => Ok(json!({})),
            Some("run-prompt") => {
                seen_handler.lock().expect("seen").push(frame.clone());
                let prompt = frame["prompt"].as_str().unwrap_or("");
                let run = match prompt {
                    "human" => "run-human",
                    "follow" => "run-follow",
                    _ => "run-first",
                };
                Ok(json!({"run": run, "state": "queued"}))
            }
            other => Err(format!("unsupported: {other:?}")),
        }
    });
    let _door = FakeActionDoor::start(&env, handler);

    let output = env.run(&[
        "run",
        "--prompt",
        "hello world",
        "--workspace",
        "general",
        "--harness",
        "opencode",
        "--model",
        "m",
        "--variant",
        "high",
        "--background",
        "--no-wait",
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    let document: Value = serde_json::from_str(stdout(&output).trim()).expect("run json");
    assert_eq!(document["run"], "run-first");
    assert_eq!(document["state"], "queued");
    assert!(
        !stdout(&output).contains("hello world"),
        "prompt is not echoed"
    );
    let frames = seen.lock().expect("seen").clone();
    let first = frames
        .iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt");
    assert_eq!(first["prompt"], "hello world");
    assert_eq!(first["workspace"], "general");
    assert_eq!(first["harness"], "opencode");
    assert_eq!(first["model"], "m");
    assert_eq!(first["variant"], "high");
    assert_eq!(first["background"], true);
    assert!(first.get("session").is_none());
    let first_key = first["idempotency"]
        .as_str()
        .expect("idempotency key")
        .to_string();
    assert!(!first_key.is_empty());

    let follow = env.run(&[
        "run",
        "--prompt",
        "follow",
        "--session",
        "sess-1",
        "--no-wait",
        "--json",
    ]);
    assert!(follow.status.success(), "{}", stderr(&follow));
    let follow_doc: Value = serde_json::from_str(stdout(&follow).trim()).expect("follow json");
    assert_eq!(follow_doc["run"], "run-follow");
    let frames = seen.lock().expect("seen").clone();
    let follow_frame = frames
        .iter()
        .rev()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("follow run-prompt");
    assert_eq!(follow_frame["prompt"], "follow");
    assert_eq!(follow_frame["session"], "sess-1");
    assert!(follow_frame.get("workspace").is_none());
    assert!(follow_frame.get("harness").is_none());
    assert_ne!(follow_frame["idempotency"], first_key);

    let human = env.run(&["run", "--prompt", "human", "--no-wait"]);
    assert!(human.status.success(), "{}", stderr(&human));
    let human_text = stdout(&human);
    assert!(human_text.contains("run: run-human"), "{human_text}");
    assert!(human_text.contains("state: queued"), "{human_text}");
    assert!(stderr(&human).is_empty());
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.agent_dir().join("start.lock").exists());
}

#[test]
fn t16_run_wait_reports_completed_json_and_human_and_terminal_failures() {
    let env = CliEnv::new("t16-run-wait");
    let handler: FakeActionHandler = Arc::new(move |_connection, frame: &Value| {
        match frame.get("cmd").and_then(Value::as_str) {
            Some("status") => Ok(json!({})),
            Some("run-prompt") => {
                let prompt = frame["prompt"].as_str().unwrap_or("");
                let run = match prompt {
                    "complete secret" => "run-complete",
                    "failed" => "run-failed",
                    "cancelled" => "run-cancelled",
                    "interrupted" => "run-interrupted",
                    other => panic!("unexpected prompt {other}"),
                };
                Ok(json!({"run": run, "state": "running"}))
            }
            Some("run") => {
                let run = frame["run"].as_str().unwrap_or("");
                match run {
                    "run-complete" => Ok(action_snapshot(
                        run,
                        "completed",
                        Some("FINAL_ANSWER"),
                        None,
                    )),
                    "run-failed" => Ok(action_snapshot(run, "failed", None, Some("BOOM"))),
                    "run-cancelled" => Ok(action_snapshot(run, "cancelled", None, Some("STOPPED"))),
                    "run-interrupted" => {
                        Ok(action_snapshot(run, "interrupted", None, Some("CLI_LOST")))
                    }
                    other => Err(format!("not-found: run {other}")),
                }
            }
            other => Err(format!("unsupported: {other:?}")),
        }
    });
    let _door = FakeActionDoor::start(&env, handler);

    let human = env.run(&["run", "--prompt", "complete secret"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert_eq!(stdout(&human).trim(), "FINAL_ANSWER");
    assert!(stderr(&human).is_empty());
    assert!(!stdout(&human).contains("complete secret"));

    let json = env.run(&["run", "--prompt", "complete secret", "--json"]);
    assert!(json.status.success(), "{}", stderr(&json));
    let snapshot: Value = serde_json::from_str(stdout(&json).trim()).expect("snapshot json");
    assert_eq!(snapshot["run"], "run-complete");
    assert_eq!(snapshot["state"], "completed");
    assert_eq!(snapshot["result"], "FINAL_ANSWER");
    assert!(snapshot.get("prompt").is_none());
    assert!(!stdout(&json).contains("complete secret"));
    assert!(stderr(&json).is_empty());

    let failed_human = env.run(&["run", "--prompt", "failed"]);
    assert_eq!(failed_human.status.code(), Some(1));
    assert!(
        stdout(&failed_human).is_empty(),
        "{}",
        stdout(&failed_human)
    );
    assert!(
        stderr(&failed_human).contains("failed"),
        "{}",
        stderr(&failed_human)
    );
    assert!(
        stderr(&failed_human).contains("BOOM"),
        "{}",
        stderr(&failed_human)
    );

    let failed_json = env.run(&["run", "--prompt", "failed", "--json"]);
    assert_eq!(failed_json.status.code(), Some(1));
    let failed_snapshot: Value =
        serde_json::from_str(stdout(&failed_json).trim()).expect("failed snapshot json");
    assert_eq!(failed_snapshot["state"], "failed");
    assert_eq!(failed_snapshot["error"], "BOOM");
    assert!(
        stderr(&failed_json).contains("BOOM"),
        "{}",
        stderr(&failed_json)
    );

    let cancelled = env.run(&["run", "--prompt", "cancelled", "--json"]);
    assert_eq!(cancelled.status.code(), Some(1));
    let cancelled_snapshot: Value =
        serde_json::from_str(stdout(&cancelled).trim()).expect("cancelled snapshot json");
    assert_eq!(cancelled_snapshot["state"], "cancelled");
    assert!(
        stderr(&cancelled).contains("STOPPED"),
        "{}",
        stderr(&cancelled)
    );

    let interrupted = env.run(&["run", "--prompt", "interrupted"]);
    assert_eq!(interrupted.status.code(), Some(1));
    assert!(stdout(&interrupted).is_empty());
    assert!(
        stderr(&interrupted).contains("interrupted"),
        "{}",
        stderr(&interrupted)
    );
    assert!(
        stderr(&interrupted).contains("CLI_LOST"),
        "{}",
        stderr(&interrupted)
    );
}

fn reconnect_handler(
    state: Arc<Mutex<(usize, Vec<String>, bool)>>,
) -> impl Fn(usize, &Value) -> Result<Value, String> + Send + Sync {
    move |_connection, frame: &Value| match frame.get("cmd").and_then(Value::as_str) {
        Some("status") => Ok(json!({})),
        Some("run-prompt") => {
            let mut locked = state.lock().expect("state");
            locked.1.push(
                frame["idempotency"]
                    .as_str()
                    .unwrap_or("missing")
                    .to_string(),
            );
            locked.0 += 1;
            if locked.0 == 1 && frame["prompt"] == "drop-submit" {
                return Err(FAKE_ACTION_CLOSE.to_string());
            }
            Ok(json!({"run": "run-reconnect", "state": "running"}))
        }
        Some("run") => {
            let mut locked = state.lock().expect("state");
            if !locked.2 {
                locked.2 = true;
                return Err(FAKE_ACTION_CLOSE.to_string());
            }
            Ok(action_snapshot(
                "run-reconnect",
                "completed",
                Some("RECONNECTED_RESULT"),
                None,
            ))
        }
        other => Err(format!("unsupported: {other:?}")),
    }
}

#[test]
fn t16_run_reconnect_requery_and_submit_retry_are_idempotent() {
    // Mid-wait drop: reconnect and requery the durable run; no second turn.
    let env = CliEnv::new("t16-run-reconnect-query");
    let state = Arc::new(Mutex::new((0usize, Vec::new(), false)));
    let handler_state = Arc::clone(&state);
    let handler: FakeActionHandler = Arc::new(reconnect_handler(handler_state));
    let _door = FakeActionDoor::start(&env, handler);
    let output = env.run(&["run", "--prompt", "drop-query", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let snapshot: Value = serde_json::from_str(stdout(&output).trim()).expect("reconnect json");
    assert_eq!(snapshot["state"], "completed");
    assert_eq!(snapshot["result"], "RECONNECTED_RESULT");
    let locked = state.lock().expect("state");
    assert_eq!(locked.0, 1, "requery must not submit a second turn");
    assert_eq!(locked.1.len(), 1);

    // Drop the submit before its answer: resubmit with the same idempotency key.
    let env = CliEnv::new("t16-run-reconnect-submit");
    let state = Arc::new(Mutex::new((0usize, Vec::new(), true)));
    let handler_state = Arc::clone(&state);
    let handler: FakeActionHandler = Arc::new(reconnect_handler(handler_state));
    let _door = FakeActionDoor::start(&env, handler);
    let output = env.run(&["run", "--prompt", "drop-submit", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let snapshot: Value = serde_json::from_str(stdout(&output).trim()).expect("retry json");
    assert_eq!(snapshot["state"], "completed");
    assert_eq!(snapshot["result"], "RECONNECTED_RESULT");
    let locked = state.lock().expect("state");
    assert_eq!(locked.0, 2, "the dropped submit is retried once");
    assert_eq!(locked.1.len(), 2);
    assert_eq!(locked.1[0], locked.1[1], "same idempotency key");
    assert!(!locked.1[0].is_empty());
}

#[test]
fn t16_cancel_is_passive_waits_for_terminal_and_reports_states() {
    let env = CliEnv::new("t16-cancel");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = Arc::clone(&seen);
    let handler: FakeActionHandler = Arc::new(move |_connection, frame: &Value| {
        seen_handler.lock().expect("seen").push(frame.clone());
        match frame.get("cmd").and_then(Value::as_str) {
            Some("status") => Ok(json!({})),
            Some("cancel") => {
                let run = frame["run"].as_str().unwrap_or("");
                match run {
                    "run-pending" => Ok(json!({
                        "run": "run-pending", "cancelled": true, "state": "running"
                    })),
                    "run-done" => Ok(json!({
                        "run": "run-done", "cancelled": false, "state": "completed"
                    })),
                    other => Err(format!("not-found: run {other}")),
                }
            }
            Some("run") => {
                let run = frame["run"].as_str().unwrap_or("");
                if run == "run-pending" {
                    Ok(action_snapshot(run, "cancelled", None, Some("STOPPED")))
                } else {
                    Err(format!("not-found: run {run}"))
                }
            }
            other => Err(format!("unsupported: {other:?}")),
        }
    });
    let _door = FakeActionDoor::start(&env, handler);

    let pending = env.run(&["cancel", "run-pending", "--json"]);
    assert!(pending.status.success(), "{}", stderr(&pending));
    assert!(stderr(&pending).is_empty());
    let report: Value = serde_json::from_str(stdout(&pending).trim()).expect("cancel json");
    assert_eq!(report["run"], "run-pending");
    assert_eq!(report["state"], "cancelled");
    assert_eq!(report["cancelled"], true);
    assert_eq!(report["error"], "STOPPED");
    let frames = seen.lock().expect("seen").clone();
    assert!(
        frames.iter().any(|frame| frame["cmd"] == "run"),
        "waited for terminal"
    );
    assert!(
        !frames.iter().any(|frame| frame["cmd"] == "status"),
        "cancel was passive"
    );

    let human = env.run(&["cancel", "run-pending"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("state: cancelled"),
        "{}",
        stdout(&human)
    );
    assert!(
        stdout(&human).contains("cancelled: true"),
        "{}",
        stdout(&human)
    );

    let done = env.run(&["cancel", "run-done", "--json"]);
    assert_eq!(done.status.code(), Some(1));
    let done_report: Value = serde_json::from_str(stdout(&done).trim()).expect("done cancel json");
    assert_eq!(done_report["run"], "run-done");
    assert_eq!(done_report["state"], "completed");
    assert_eq!(done_report["cancelled"], false);
    assert!(stderr(&done).contains("completed"), "{}", stderr(&done));

    let unknown = env.run(&["cancel", "run-unknown", "--json"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(stdout(&unknown).is_empty(), "{}", stdout(&unknown));
    assert!(
        stderr(&unknown).contains("not-found: run run-unknown"),
        "{}",
        stderr(&unknown)
    );

    // Absent host: cancel is passive and never creates files.
    let absent = CliEnv::new("t16-cancel-absent");
    let output = absent.run(&["cancel", "run-x", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert_eq!(
        stderr(&output).trim(),
        "Warp Agent is not running (run `warp-agent-cli start`)"
    );
    assert!(absent.home.read_dir().expect("home").next().is_none());
}

#[test]
fn t16_workspace_open_and_chat_new_autostart_then_require_gui() {
    let env = CliEnv::new("t16-workspace-autostart");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let workspace = env.root.join("open-me");
    fs::create_dir_all(&workspace).expect("workspace");
    let output = env.run(&["workspace", "open", &workspace.to_string_lossy(), "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("gui-required:"),
        "named GUI error: {}",
        stderr(&output)
    );
    assert!(matches!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { .. }
    ));
    assert!(env.agent_dir().join("instance.lock").exists());
    assert!(env.logs_dir().exists());
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));

    let chat_env = CliEnv::new("t16-chat-autostart");
    let fake = chat_env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&chat_env, &fake);
    let output = chat_env.run(&[
        "chat",
        "new",
        "--workspace",
        "general",
        "--prefill",
        "hello",
        "--auto-send",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("gui-required:"),
        "named GUI error: {}",
        stderr(&output)
    );
    assert!(chat_env.agent_dir().join("instance.lock").exists());
    assert!(client::probe_in(&chat_env.agent_dir(), Duration::from_secs(2)).is_ready());
    let stopped = chat_env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[test]
fn t16_workspace_open_and_chat_new_forward_fields_and_print_gui_result() {
    let env = CliEnv::new("t16-gui-proxy-fields");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = Arc::clone(&seen);
    let handler: FakeActionHandler = Arc::new(move |_connection, frame: &Value| {
        seen_handler.lock().expect("seen").push(frame.clone());
        match frame.get("cmd").and_then(Value::as_str) {
            Some("status") => Ok(json!({})),
            Some("open-workspace") => Ok(json!({"workspace": frame["path"]})),
            Some("new-chat") => Ok(json!({
                "tile": "tile-7",
                "session": "chat-7",
                "workspace": frame["workspace"]
            })),
            other => Err(format!("unsupported: {other:?}")),
        }
    });
    let _door = FakeActionDoor::start(&env, handler);

    let open = env.run(&["workspace", "open", "/tmp/opened", "--json"]);
    assert!(open.status.success(), "{}", stderr(&open));
    let open_doc: Value = serde_json::from_str(stdout(&open).trim()).expect("open json");
    assert_eq!(open_doc["workspace"], "/tmp/opened");
    assert!(open_doc.get("id").is_none() && open_doc.get("ok").is_none());

    let chat = env.run(&[
        "chat",
        "new",
        "--workspace",
        "general",
        "--prefill",
        "hello world",
        "--auto-send",
        "--harness",
        "opencode",
        "--model",
        "m",
        "--variant",
        "high",
        "--json",
    ]);
    assert!(chat.status.success(), "{}", stderr(&chat));
    let chat_doc: Value = serde_json::from_str(stdout(&chat).trim()).expect("chat json");
    assert_eq!(chat_doc["tile"], "tile-7");
    assert_eq!(chat_doc["session"], "chat-7");
    let frames = seen.lock().expect("seen").clone();
    let open_frame = frames
        .iter()
        .find(|frame| frame["cmd"] == "open-workspace")
        .expect("open-workspace");
    assert_eq!(open_frame["path"], "/tmp/opened");
    let new_frame = frames
        .iter()
        .find(|frame| frame["cmd"] == "new-chat")
        .expect("new-chat");
    assert_eq!(new_frame["workspace"], "general");
    assert_eq!(new_frame["prefill"], "hello world");
    assert_eq!(new_frame["auto_send"], true);
    assert_eq!(new_frame["harness"], "opencode");
    assert_eq!(new_frame["model"], "m");
    assert_eq!(new_frame["variant"], "high");

    let human = env.run(&["chat", "new", "--workspace", "general"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("tile: tile-7"),
        "{}",
        stdout(&human)
    );
    assert!(stderr(&human).is_empty());
}

#[test]
fn t16_harness_call_forwards_params_validates_and_stays_passive() {
    let env = CliEnv::new("t16-harness-call");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = Arc::clone(&seen);
    let handler: FakeActionHandler = Arc::new(move |_connection, frame: &Value| {
        seen_handler.lock().expect("seen").push(frame.clone());
        match frame.get("cmd").and_then(Value::as_str) {
            Some("status") => Ok(json!({})),
            Some("harness") => {
                let method = frame["method"].as_str().unwrap_or("");
                match method {
                    "metadata" => Ok(json!({"harnesses": []})),
                    "permissions" => {
                        if frame["params"]["harness"] == "opencode"
                            && frame["params"]["session"] == "s1"
                        {
                            Ok(json!({"permissions": [{"id": "p1"}]}))
                        } else {
                            Err("invalid: params not forwarded".into())
                        }
                    }
                    "stop" => Ok(json!({"ok": true})),
                    "bogus" => Err("unsupported: harness method bogus".into()),
                    other => Err(format!("unsupported: harness method {other}")),
                }
            }
            other => Err(format!("unsupported: {other:?}")),
        }
    });
    let _door = FakeActionDoor::start(&env, handler);

    let metadata = env.run(&["harness", "call", "metadata", "--json"]);
    assert!(metadata.status.success(), "{}", stderr(&metadata));
    let metadata_doc: Value = serde_json::from_str(stdout(&metadata).trim()).expect("metadata");
    assert_eq!(metadata_doc["harnesses"], json!([]));
    assert!(metadata_doc.get("id").is_none() && metadata_doc.get("ok").is_none());

    let permissions = env.run(&[
        "harness",
        "call",
        "permissions",
        "--params",
        "{\"harness\":\"opencode\",\"session\":\"s1\"}",
        "--json",
    ]);
    assert!(permissions.status.success(), "{}", stderr(&permissions));
    let permissions_doc: Value =
        serde_json::from_str(stdout(&permissions).trim()).expect("permissions");
    assert_eq!(permissions_doc["permissions"][0]["id"], "p1");

    let human = env.run(&[
        "harness",
        "call",
        "permissions",
        "--params",
        "{\"harness\":\"opencode\",\"session\":\"s1\"}",
    ]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(stdout(&human).contains("p1"), "{}", stdout(&human));

    let bogus = env.run(&["harness", "call", "bogus", "--json"]);
    assert_eq!(bogus.status.code(), Some(1));
    assert!(stdout(&bogus).is_empty());
    assert!(
        stderr(&bogus).contains("unsupported: harness method bogus"),
        "{}",
        stderr(&bogus)
    );

    let stop = env.run(&["harness", "stop", "opencode", "--json"]);
    assert!(stop.status.success(), "{}", stderr(&stop));
    let stop_doc: Value = serde_json::from_str(stdout(&stop).trim()).expect("harness stop json");
    assert_eq!(stop_doc["harness"], "opencode");
    assert_eq!(stop_doc["action"], "stop");
    assert_eq!(stop_doc["ok"], true);
    let frames = seen.lock().expect("seen").clone();
    let call_frames: Vec<&Value> = frames.iter().filter(|f| f["cmd"] == "harness").collect();
    let params_frame = call_frames
        .iter()
        .find(|frame| frame["method"] == "permissions")
        .expect("permissions request");
    assert_eq!(params_frame["params"]["harness"], "opencode");
    assert_eq!(params_frame["params"]["session"], "s1");
    let stop_frame = call_frames
        .iter()
        .find(|frame| frame["method"] == "stop")
        .expect("stop request");
    assert_eq!(stop_frame["params"]["harness"], "opencode");
    assert!(
        !frames.iter().any(|frame| frame["cmd"] == "status"),
        "harness call/stop must not auto-start or ensure the host"
    );
}

#[test]
fn t16_passive_actions_never_autostart_or_create_files() {
    let env = CliEnv::new("t16-passive-actions");
    for args in [
        vec!["cancel", "run-x", "--json"],
        vec!["harness", "stop", "opencode", "--json"],
        vec!["harness", "call", "metadata", "--json"],
        vec![
            "harness",
            "call",
            "health",
            "--params",
            "{\"harness\":\"opencode\"}",
            "--json",
        ],
        vec!["status", "--json"],
    ] {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?}");
        assert_eq!(
            stderr(&output).trim(),
            "Warp Agent is not running (run `warp-agent-cli start`)",
            "{args:?}"
        );
        assert!(
            env.home.read_dir().expect("home").next().is_none(),
            "passive {args:?} touched state"
        );
    }
    assert!(!env.agent_dir().join("start.lock").exists());
    assert!(!env.agent_dir().join("instance.lock").exists());
    assert!(!env.logs_dir().exists());
}

#[test]
fn t16_action_usage_errors_exit_two_and_help_creates_no_state() {
    let env = CliEnv::new("t16-action-usage");
    let cases: Vec<Vec<&str>> = vec![
        vec!["run"],
        vec!["run", "--prompt"],
        vec!["run", "--prompt", ""],
        vec!["run", "--prompt", "   "],
        vec!["run", "--prompt", "a", "--prompt", "b"],
        vec!["run", "--prompt", "a", "--workspace"],
        vec!["run", "--prompt", "a", "--workspace", ""],
        vec!["run", "--prompt", "a", "--session", ""],
        vec!["run", "--prompt", "a", "--harness", ""],
        vec!["run", "--prompt", "a", "--model", ""],
        vec!["run", "--prompt", "a", "--variant", ""],
        vec!["run", "--prompt", "a", "--background", "--background"],
        vec!["run", "--prompt", "a", "--no-wait", "--no-wait"],
        vec!["run", "--prompt", "a", "--json", "--json"],
        vec!["run", "--prompt", "a", "extra"],
        vec!["run", "--prompt", "a", "--bogus"],
        vec!["cancel"],
        vec!["cancel", ""],
        vec!["cancel", "   "],
        vec!["cancel", "run-1", "run-2"],
        vec!["cancel", "run-1", "--json", "--json"],
        vec!["cancel", "run-1", "--bogus"],
        vec!["cancel", "--json"],
        vec!["workspace", "open"],
        vec!["workspace", "open", ""],
        vec!["workspace", "open", "   "],
        vec!["workspace", "open", "/tmp/x", "extra"],
        vec!["workspace", "open", "/tmp/x", "--json", "--json"],
        vec!["workspace", "open", "/tmp/x", "--bogus"],
        vec!["chat", "new"],
        vec!["chat", "new", "--workspace"],
        vec!["chat", "new", "--workspace", ""],
        vec!["chat", "new", "--workspace", "   "],
        vec![
            "chat",
            "new",
            "--workspace",
            "general",
            "--workspace",
            "general",
        ],
        vec!["chat", "new", "--workspace", "general", "--prefill"],
        vec!["chat", "new", "--workspace", "general", "--prefill", ""],
        vec!["chat", "new", "--workspace", "general", "--harness", ""],
        vec!["chat", "new", "--workspace", "general", "--model"],
        vec!["chat", "new", "--workspace", "general", "--variant", ""],
        vec![
            "chat",
            "new",
            "--workspace",
            "general",
            "--auto-send",
            "--auto-send",
        ],
        vec!["chat", "new", "--workspace", "general", "extra"],
        vec!["chat", "new", "--workspace", "general", "--bogus"],
        vec!["harness", "start"],
        vec!["harness", "start", ""],
        vec!["harness", "start", "   "],
        vec!["harness", "start", "opencode", "extra"],
        vec!["harness", "start", "opencode", "--json", "--json"],
        vec!["harness", "start", "opencode", "--bogus"],
        vec!["harness", "stop"],
        vec!["harness", "stop", ""],
        vec!["harness", "stop", "opencode", "extra"],
        vec!["harness", "stop", "opencode", "--bogus"],
        vec!["harness", "call"],
        vec!["harness", "call", ""],
        vec!["harness", "call", "metadata", "--params"],
        vec!["harness", "call", "metadata", "--params", ""],
        vec!["harness", "call", "metadata", "--params", "{"],
        vec!["harness", "call", "metadata", "--params", "[]"],
        vec!["harness", "call", "metadata", "--params", "null"],
        vec!["harness", "call", "metadata", "--params", "1"],
        vec!["harness", "call", "metadata", "--params", "\"x\""],
        vec![
            "harness", "call", "metadata", "--params", "{}", "--params", "{}",
        ],
        vec!["harness", "call", "metadata", "extra"],
        vec!["harness", "call", "metadata", "--json", "--json"],
        vec!["harness", "call", "metadata", "--bogus"],
        vec!["harness", "call", "metadata", "--params", "{}", "extra"],
    ];
    for args in cases {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: stdout={} stderr={}",
            stdout(&output),
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{args:?} leaked stdout");
        assert!(!stderr(&output).is_empty(), "{args:?} missing usage/error");
        assert!(
            env.home.read_dir().expect("home").next().is_none(),
            "usage error {args:?} touched state"
        );
    }
    for args in [
        vec!["run", "--help"],
        vec!["cancel", "--help"],
        vec!["workspace", "--help"],
        vec!["workspace", "open", "--help"],
        vec!["chat", "--help"],
        vec!["chat", "new", "--help"],
        vec!["harness", "--help"],
        vec!["harness", "start", "--help"],
        vec!["harness", "stop", "--help"],
        vec!["harness", "call", "--help"],
    ] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(stdout(&output).contains("Usage:"), "{args:?}");
        assert!(stderr(&output).is_empty(), "{args:?}");
        assert!(
            env.home.read_dir().expect("home").next().is_none(),
            "help {args:?} touched state"
        );
    }
}

#[test]
fn t16_run_autostarts_the_host_before_a_harness_refusal() {
    let env = CliEnv::new("t16-run-autostart");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    assert!(!env.home.read_dir().expect("home").next().is_none());
    let output = env.run(&["run", "--prompt", "hello", "--harness", "ghost", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        !stderr(&output).is_empty(),
        "named harness refusal expected"
    );
    assert!(matches!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { .. }
    ));
    assert!(env.agent_dir().join("instance.lock").exists());
    assert!(env.logs_dir().exists());
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[cfg(unix)]
#[test]
fn t16_harness_start_autostarts_host_and_stop_is_passive() {
    let env = CliEnv::new("t16-harness-start");
    let marker = env.root.join("fake-opencode-started");
    let model_file = env.root.join("fake-model");
    fs::write(&model_file, "fake/model-initial").expect("model control");
    let fake = write_fake_opencode(&env, &model_file, &marker);
    write_clean_settings(&env, &fake);
    fs::create_dir_all(env.agent_dir().join("general")).expect("general workspace");
    let enabled = builtin_harness_ids()[0].clone();

    let started = env.run(&["harness", "start", &enabled, "--json"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let report: Value = serde_json::from_str(stdout(&started).trim()).expect("harness start json");
    assert_eq!(report["harness"], enabled);
    assert_eq!(report["action"], "start");
    assert_eq!(report["ok"], true);
    assert!(marker.exists(), "harness start started the fake backend");
    assert!(matches!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { .. }
    ));
    assert!(env.agent_dir().join("instance.lock").exists());

    let stopped = env.run(&["harness", "stop", &enabled, "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
    let stop_report: Value =
        serde_json::from_str(stdout(&stopped).trim()).expect("harness stop json");
    assert_eq!(stop_report["harness"], enabled);
    assert_eq!(stop_report["action"], "stop");
    assert_eq!(stop_report["ok"], true);
    assert!(
        matches!(
            client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
            EndpointProbe::Ready { .. }
        ),
        "harness stop never stops the host"
    );

    let host_stopped = env.run(&["stop", "--json"]);
    assert!(host_stopped.status.success(), "{}", stderr(&host_stopped));
}

fn spawn_fake_gui(
    env: &CliEnv,
    result: Value,
) -> (std::sync::mpsc::Receiver<()>, JoinHandle<Value>) {
    let port: u16 = fs::read_to_string(env.agent_dir().join("ipc.port"))
        .expect("port file")
        .trim()
        .parse()
        .expect("port");
    let token = fs::read_to_string(env.agent_dir().join("ipc.token"))
        .expect("token file")
        .trim()
        .to_string();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("fake gui connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("gui read timeout");
        let mut writer = stream.try_clone().expect("gui clone");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        writeln!(writer, "{}", json!({"auth": token})).expect("auth write");
        writer.flush().expect("auth flush");
        reader.read_line(&mut line).expect("welcome read");
        let welcome: Value = serde_json::from_str(line.trim()).expect("welcome json");
        assert_eq!(welcome["ok"], true, "welcome: {welcome}");
        writeln!(writer, "{}", json!({"id": 1, "cmd": "gui-attach"})).expect("attach write");
        writer.flush().expect("attach flush");
        loop {
            line.clear();
            reader.read_line(&mut line).expect("attach answer read");
            let frame: Value = serde_json::from_str(line.trim()).expect("frame json");
            if frame.get("id").and_then(Value::as_u64) == Some(1) {
                assert_eq!(frame["ok"], true, "gui-attach failed: {frame}");
                break;
            }
        }
        ready_tx.send(()).expect("ready signal");
        loop {
            line.clear();
            reader.read_line(&mut line).expect("gui frame read");
            let frame: Value = serde_json::from_str(line.trim()).expect("gui frame json");
            if frame.get("event").and_then(Value::as_str) != Some("gui-call") {
                continue;
            }
            let correlation = frame["correlation"].as_str().expect("correlation");
            writeln!(
                writer,
                "{}",
                json!({
                    "id": 2,
                    "cmd": "gui-reply",
                    "correlation": correlation,
                    "result": result
                })
            )
            .expect("gui reply write");
            writer.flush().expect("gui reply flush");
            loop {
                line.clear();
                reader.read_line(&mut line).expect("reply ack read");
                let ack: Value = serde_json::from_str(line.trim()).expect("ack json");
                if ack.get("id").and_then(Value::as_u64) == Some(2) {
                    assert_eq!(ack["ok"], true, "gui-reply failed: {ack}");
                    break;
                }
            }
            return frame;
        }
    });
    (ready_rx, handle)
}

#[test]
fn t16_workspace_open_and_chat_new_proxy_through_real_host_fake_gui() {
    let env = CliEnv::new("t16-real-gui-proxy");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let started = env.run(&["start", "--json"]);
    assert!(started.status.success(), "{}", stderr(&started));

    let (ready, handle) = spawn_fake_gui(&env, json!({"workspace": "/tmp/gui-opened"}));
    ready
        .recv_timeout(Duration::from_secs(5))
        .expect("fake gui attached");
    let opened = env.run(&["workspace", "open", "/tmp/gui-opened", "--json"]);
    assert!(opened.status.success(), "{}", stderr(&opened));
    let opened_doc: Value = serde_json::from_str(stdout(&opened).trim()).expect("opened json");
    assert_eq!(opened_doc["workspace"], "/tmp/gui-opened");
    let open_call = handle.join().expect("fake gui thread");
    assert_eq!(open_call["cmd"], "open-workspace");
    assert_eq!(open_call["path"], "/tmp/gui-opened");
    assert_eq!(open_call["params"]["path"], "/tmp/gui-opened");

    // Wait for the door to notice the closed fake GUI before attaching again.
    let detach_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = env.run(&["status", "--json"]);
        let doc: Value = serde_json::from_str(stdout(&status).trim()).expect("status json");
        if doc["gui_attached"] == false {
            break;
        }
        assert!(
            Instant::now() < detach_deadline,
            "fake GUI disconnect did not detach: {doc}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (ready, handle) =
        spawn_fake_gui(&env, json!({"tile": "tile-real", "session": "chat-real"}));
    ready
        .recv_timeout(Duration::from_secs(5))
        .expect("fake gui attached again");
    let created = env.run(&[
        "chat",
        "new",
        "--workspace",
        "general",
        "--prefill",
        "hello",
        "--auto-send",
        "--harness",
        "opencode",
        "--model",
        "m",
        "--variant",
        "high",
        "--json",
    ]);
    assert!(created.status.success(), "{}", stderr(&created));
    let created_doc: Value = serde_json::from_str(stdout(&created).trim()).expect("created json");
    assert_eq!(created_doc["tile"], "tile-real");
    let new_call = handle.join().expect("fake gui thread");
    assert_eq!(new_call["cmd"], "new-chat");
    assert_eq!(new_call["params"]["workspace"], "general");
    assert_eq!(new_call["params"]["prefill"], "hello");
    assert_eq!(new_call["params"]["auto_send"], true);
    assert_eq!(new_call["params"]["harness"], "opencode");
    assert_eq!(new_call["params"]["model"], "m");
    assert_eq!(new_call["params"]["variant"], "high");

    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}

#[test]
fn t16_actions_source_guard_keeps_autostart_and_gui_out_of_read_module() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let actions = fs::read_to_string(manifest_dir.join("src/bin/warp-agent-cli/actions.rs"))
        .expect("actions source");
    let actions_lower = actions.to_ascii_lowercase();
    assert!(
        !actions_lower.contains("gpui"),
        "actions must not mention the UI framework"
    );
    assert!(
        !actions.contains("warp_agent::"),
        "actions must not import the app library"
    );
    assert!(actions.contains("warp_agent_core"));
    assert!(
        actions.contains("ensure_host_started"),
        "actions own the auto-start policy"
    );
    let read_source = fs::read_to_string(manifest_dir.join("src/bin/warp-agent-cli/read.rs"))
        .expect("read source");
    assert!(
        !read_source.contains("ensure_host_started"),
        "read implementations must not auto-start the host"
    );
    let main_source =
        fs::read_to_string(manifest_dir.join("src/bin/warp-agent-cli.rs")).expect("cli source");
    assert_eq!(
        main_source.matches("fn ensure_host_started").count(),
        1,
        "one shared ensure helper"
    );
    assert!(
        !main_source.contains("warp_agent::") && !main_source.to_ascii_lowercase().contains("gpui")
    );
}

#[test]
fn t16_run_followup_refuses_an_external_session_as_invalid() {
    let env = CliEnv::new("t16-run-external");
    let fake = env.root.join("bin").join("fake-harness");
    write_fake_executable(&fake);
    write_clean_settings(&env, &fake);
    let enabled = builtin_harness_ids()[0].clone();
    let agent = env.agent_dir();
    let workspace_dir = env.root.join("external-workspace");
    fs::create_dir_all(&workspace_dir).expect("workspace");
    let workspace = fs::canonicalize(&workspace_dir)
        .expect("canonical")
        .to_string_lossy()
        .into_owned();
    let runtime = json!({
        "schema_version": 1,
        "workspaces": [{"path": workspace, "created_ms": 1, "updated_ms": 1}],
        "sessions": [
            {"id": "sess-external", "harness": enabled, "workspace": workspace,
             "title": "External Flow chat", "running": false, "ownership": "external",
             "created_ms": 10, "updated_ms": 20}
        ],
        "runs": []
    });
    fs::write(
        agent.join("runtime.json"),
        serde_json::to_string_pretty(&runtime).expect("runtime json"),
    )
    .expect("runtime");

    let output = env.run(&[
        "run",
        "--prompt",
        "continue flow chat",
        "--session",
        "sess-external",
        "--no-wait",
        "--json",
    ]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("invalid:"),
        "external follow-up must be invalid: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).to_ascii_lowercase().contains("external"),
        "external session refusal is named: {}",
        stderr(&output)
    );
    assert!(matches!(
        client::probe_in(&env.agent_dir(), Duration::from_secs(2)),
        EndpointProbe::Ready { .. }
    ));
    let stopped = env.run(&["stop", "--json"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
}
