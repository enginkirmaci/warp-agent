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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
        self.command(args).output().expect("run warp-agent-cli")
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
            let _ = self.command(&["stop"]).output();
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

fn wait_with_timeout(mut command: Command, timeout: Duration) -> Result<Output, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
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
        std::thread::sleep(Duration::from_millis(20));
    }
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
    let output = wait_with_timeout(env.command(&["serve"]), Duration::from_secs(8))
        .expect("serve exits on old owner");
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
