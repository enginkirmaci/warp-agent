//! opencode server + REST/SSE protocol client.
//!
//! The chat is driven purely by the /event stream: the message POST is
//! fire-and-forget, assistant output arrives as message.part.updated events
//! whose "part" carries the full text-so-far each time.
//!
//! The protocol pieces here are the opencode v1 adapter's transport; the
//! runtime service routes every managed harness through the adapter registry
//! (`crate::harness`) and forwards the adapters' typed event streams.

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::harness::{HarnessId, HarnessReattach, LaunchSpec, ManagedChildIdentity, Readiness};

pub const ASK_CONFIG: &str = r#"{"$schema":"https://opencode.ai/config.json","permission":{"edit":"ask","bash":"ask","webfetch":"ask"}}"#;

// ---- reconnect policy ------------------------------------------------------

/// Backoff ladder start for the event pump's reconnect loop.
pub(crate) const RECONNECT_INITIAL: Duration = Duration::from_secs(1);
/// Backoff ladder cap.
pub(crate) const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// A connection that survived this long counts as stable: the next drop
/// restarts the ladder at [`RECONNECT_INITIAL`] instead of continuing it, and
/// the store closes the combined "connection lost" note.
pub const RECONNECT_RESET_AFTER: Duration = Duration::from_secs(60);

/// Give up reconnecting after this many consecutive failed tries; a
/// connection that stayed up for [`RECONNECT_RESET_AFTER`] restarts the count.
pub const RECONNECT_MAX_ATTEMPTS: u32 = 10;

// ---- data types ----------------------------------------------------------

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub updated_ms: i64,
    pub created_ms: i64,
    pub parent_id: Option<String>,
    /// The Agent holds a live turn. A list row seed this, so a child that was
    /// created and finished inside one parent turn still shows its state.
    pub running: bool,
    /// Set when the harness marks the row as a subagent's own session, even
    /// if a list forgot the parent reference.
    pub origin: Option<SessionOrigin>,
}

/// Why a session exists at all. The plan's wire model keeps the harness's own
/// word for it rather than inferring everything from the parent link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOrigin {
    Subagent,
}

#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub id: String,
    pub role: String,
    pub created_ms: i64,
    pub info: Value,
    pub parts: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub key: String,
    /// Which backend serves the model; the catalogs overlap on some names, so
    /// a key alone is not enough to resolve it.
    pub harness: HarnessId,
    #[serde(default)]
    pub variants: Vec<String>,
    #[serde(default)]
    pub context_limit: i64,
}

#[derive(Clone, Debug)]
pub struct AgentInfo {
    pub name: String,
    pub mode: String,
    pub hidden: bool,
}

/// A server-side slash command or skill: GET /command. The template never
/// reaches the client — `/name args` runs via POST /session/{id}/command and
/// the server does the expansion (skills included).
#[derive(Clone, Debug)]
pub struct CommandInfo {
    pub name: String,
    /// `name.to_lowercase()`, computed once here: the menu filter runs it
    /// against every command on every keystroke and stream repaint
    pub name_lower: String,
    pub description: String,
    /// "command" (built-in / user markdown) or "skill"
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct QuestionOptionInfo {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct QuestionPromptInfo {
    /// The caller-provided question id, echoed back with the answer.
    pub id: String,
    pub question: String,
    pub header: String,
    pub multiple: bool,
    pub options: Vec<QuestionOptionInfo>,
}

/// A pending `question` tool ask: id (que_…), owning session and the questions in order.
#[derive(Clone, Debug)]
pub struct QuestionRequestInfo {
    pub id: String,
    pub session_id: String,
    pub questions: Vec<QuestionPromptInfo>,
}

// ---- server spawn --------------------------------------------------------

pub struct ServerProcess {
    pub base_url: String,
    /// The launch credential a managed child prints on stdout, when the
    /// descriptor's readiness waits for one (None for a server with none).
    pub token: Option<String>,
    /// behind Arc+Mutex so the health poll can watch for an early exit while
    /// the runtime's workspace map keeps the owning handle; None for
    /// an attached (not spawned) server — there is nothing to watch
    child: Arc<Mutex<Option<tokio::process::Child>>>,
    exit_probe: ExitProbe,
    /// Actual executing identity captured after readiness (or supplied for an
    /// adopted child).
    identity: Option<ManagedChildIdentity>,
    /// The identity of an adopted child, if this handle represents one. Its
    /// stop path re-verifies this before signalling.
    adopted: Option<ManagedChildIdentity>,
}

/// A cheap, cloneable exit probe shared with an adapter's health task. For a
/// spawned child it watches the `tokio::process::Child`; for an adopted child
/// it re-checks the persisted identity so a dead or reused pid is reported.
#[derive(Clone)]
pub(crate) struct ExitProbe {
    inner: Arc<ExitProbeInner>,
}

struct ExitProbeInner {
    child: Arc<Mutex<Option<tokio::process::Child>>>,
    adopted: Option<ManagedChildIdentity>,
}

impl ExitProbe {
    fn new(
        child: Arc<Mutex<Option<tokio::process::Child>>>,
        adopted: Option<ManagedChildIdentity>,
    ) -> Self {
        Self {
            inner: Arc::new(ExitProbeInner { child, adopted }),
        }
    }
}

/// True when the spawned process exited on its own, or when an adopted
/// child's persisted identity no longer names a live process. A taken
/// (stopped) spawned child reads false.
pub(crate) fn child_exited(probe: &ExitProbe) -> bool {
    let mut guard = probe.inner.child.lock().expect("child lock");
    if let Some(child) = guard.as_mut() {
        return matches!(child.try_wait(), Ok(Some(_)));
    }
    probe
        .inner
        .adopted
        .as_ref()
        .is_some_and(|identity| !managed_child_identity_is_current(identity))
}

impl ServerProcess {
    /// The exit probe the health poll watches for an early exit.
    pub(crate) fn exit_probe(&self) -> ExitProbe {
        self.exit_probe.clone()
    }

    /// Reattach material for a managed child this handle spawned or adopted.
    /// An attached pre-existing healthy server (no managed child identity)
    /// returns None.
    pub(crate) fn reattach(&self) -> Option<HarnessReattach> {
        let identity = self.identity.clone()?;
        Some(HarnessReattach {
            base_url: self.base_url.clone(),
            token: self.token.clone(),
            identity,
        })
    }

    /// Wrap an already-running, verified managed child without spawning or
    /// taking ownership of a child handle. `stop` re-verifies its identity
    /// before signalling.
    pub(crate) fn adopt(
        base_url: &str,
        token: Option<String>,
        identity: ManagedChildIdentity,
    ) -> Self {
        let child: Arc<Mutex<Option<tokio::process::Child>>> = Arc::new(Mutex::new(None));
        let exit_probe = ExitProbe::new(Arc::clone(&child), Some(identity.clone()));
        Self {
            base_url: base_url.to_string(),
            token,
            child,
            exit_probe,
            identity: Some(identity.clone()),
            adopted: Some(identity),
        }
    }

    /// Launch the managed child (or attach to an already healthy one) and
    /// wait for it to become reachable. The descriptor's [`LaunchSpec`] owns
    /// everything harness-specific: arguments, environment, what "up" means
    /// and how long to wait.
    pub async fn start(
        spec: LaunchSpec,
        executable: &str,
        folder: &str,
        port: u16,
        on_log: impl Fn(String) + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        let base_url = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        // a launch credential is per-process: an existing server cannot be
        // attached to (its credential is unknowable), always spawn our own
        if spec.attach_healthy && is_healthy(&client, &base_url).await {
            tracing::info!("attached to a healthy server at {base_url}");
            on_log(format!("attaching to a healthy server at {base_url}"));
            let child: Arc<Mutex<Option<tokio::process::Child>>> = Arc::new(Mutex::new(None));
            let exit_probe = ExitProbe::new(Arc::clone(&child), None);
            return Ok(ServerProcess {
                base_url,
                token: None,
                child,
                exit_probe,
                identity: None,
                adopted: None,
            });
        }

        let mut command = tokio::process::Command::new(executable);
        command.args((spec.args)(port)).envs((spec.env)());
        command
            .current_dir(std::path::Path::new(
                if std::path::Path::new(folder).exists() {
                    folder
                } else {
                    "."
                },
            ))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command.env_remove("ELECTRON_RUN_AS_NODE");
        // GUI app: without this flag Windows opens a visible console window
        // for the console-subsystem child process
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        // No PR_SET_PDEATHSIG here. Linux delivers that signal when the
        // *parent thread* exits, and this start runs on a transient
        // spawn_blocking worker: the worker retiring killed every managed
        // child ~20 s after launch (opencode restarts and dsh connection
        // resets). The app owns the child through `kill_on_drop` and the
        // runtime's StopServer; that is the lifetime that matches the app.

        let mut child = command
            .spawn()
            .with_context(|| format!("'{executable}' failed to start"))?;
        let pid = child.id();
        tracing::info!("spawned {executable} (pid {pid:?}) in {folder}");

        // some children print a launch credential on stdout; the wait loop
        // below polls it
        let token_slot = Arc::new(Mutex::new(None::<String>));
        // stream stdout/stderr into the log
        let log = std::sync::Arc::new(on_log);
        if let Some(stdout) = child.stdout.take() {
            let log = log.clone();
            let token_slot = Arc::clone(&token_slot);
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let reader = BufReader::new(stdout);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let token = spec.capture_line.and_then(|capture| capture(&line));
                    if let Some(token) = &token
                        && token_slot.lock().expect("launch credential").is_none()
                    {
                        *token_slot.lock().expect("launch credential") = Some(token.clone());
                    }
                    // the URL line carries the /connect credential: keep the
                    // URL and port in the log, never the credential value
                    let logged = match &token {
                        Some(token) => line.replace(token, "…"),
                        None => line,
                    };
                    log(logged);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let log = log.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log(line);
                }
            });
        }

        let child = Arc::new(Mutex::new(Some(child)));
        let deadline = std::time::Instant::now() + spec.timeout;
        let token = loop {
            if std::time::Instant::now() >= deadline {
                tracing::warn!("{}", spec.timeout_message);
                return Err(anyhow!("{}", spec.timeout_message));
            }
            {
                let mut guard = child.lock().expect("child lock");
                if let Some(child) = guard.as_mut()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    tracing::warn!("server exited early with code {status}");
                    return Err(anyhow!("the server exited with code {status}."));
                }
            }
            match spec.readiness {
                Readiness::HttpHealth => {
                    if is_healthy(&client, &base_url).await {
                        break None;
                    }
                }
                Readiness::LaunchCredential => {
                    let found = token_slot.lock().expect("launch credential").clone();
                    if let Some(found) = found {
                        break Some(found);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        // Capture after readiness: an npm shim has exec'd its runtime by now,
        // so argv/exe describe the actual executing process.
        let identity = pid.and_then(capture_managed_child_identity);
        let exit_probe = ExitProbe::new(Arc::clone(&child), None);
        Ok(ServerProcess {
            base_url,
            token,
            child,
            exit_probe,
            identity,
            adopted: None,
        })
    }

    pub fn stop(&mut self) {
        // An adopted child has no child handle: re-verify its exact persisted
        // identity before signalling so a reused pid is never killed.
        if let Some(identity) = self.adopted.take() {
            if let Err(error) = terminate_verified_managed_child(&identity) {
                tracing::warn!("adopted managed child was not stopped: {error}");
            }
        }
        self.identity = None;
        // take (not just kill): the health poll must not report a crash for a
        // process the user stopped, and kill_on_drop finishes the job
        if let Some(mut child) = self.child.lock().expect("child lock").take() {
            let _ = child.start_kill();
        }
    }
}

// ---- managed-child identity and verified adoption ------------------------

/// The current process start time from `/proc/<pid>/stat`: field 22, read
/// after the final `)` of the comm field.
#[cfg(target_os = "linux")]
fn start_time_from_stat(stat: &str) -> Option<u64> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// The real user id that owns the current process, or None if unavailable.
#[cfg(target_os = "linux")]
fn current_uid() -> Option<u32> {
    // SAFETY: getuid reads the calling process's own real user id and cannot
    // fail.
    Some(unsafe { libc::getuid() })
}

#[cfg(target_os = "linux")]
fn process_uid(pid: u32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|metadata| metadata.uid())
}

/// Capture the actual executing identity of a managed child. Captured after
/// readiness so an npm/shell shim has already exec'd its runtime. Returns
/// None when the platform cannot prove identity or the process does not have
/// one of this app's exact managed launch shapes (no new orphan shape).
#[cfg(target_os = "linux")]
pub(crate) fn capture_managed_child_identity(pid: u32) -> Option<ManagedChildIdentity> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let start_time = start_time_from_stat(&stat)?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = argv_from_cmdline(&String::from_utf8_lossy(&cmdline))
        .into_iter()
        .map(str::to_string)
        .collect();
    if argv.is_empty() || managed_child_from_cmdline(&argv.join("\0")).is_none() {
        return None;
    }
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    Some(ManagedChildIdentity {
        pid,
        start_time,
        argv,
        executable,
        cwd,
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn capture_managed_child_identity(_pid: u32) -> Option<ManagedChildIdentity> {
    None
}

/// The harness id and managed port named by an identity's exact argv.
fn managed_child_command(identity: &ManagedChildIdentity) -> Option<(HarnessId, u16)> {
    #[cfg(unix)]
    {
        let cmdline = identity.argv.join("\0");
        match managed_child_from_cmdline(&cmdline)? {
            ManagedChild::DshWeb { port } => Some((HarnessId::new("dsh"), port)),
            ManagedChild::OpencodeServe { port } => Some((HarnessId::new("opencode"), port)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = identity;
        None
    }
}

/// Whether `cwd` names the expected workspace directory. Canonicalization is
/// best-effort; the resolved `/proc/<pid>/cwd` and the persisted folder can
/// differ only through symlinks.
#[cfg(target_os = "linux")]
fn same_directory(cwd: &str, expected: &Path) -> bool {
    let cwd = Path::new(cwd);
    if cwd == expected {
        return true;
    }
    match (std::fs::canonicalize(cwd), std::fs::canonicalize(expected)) {
        (Ok(cwd), Ok(expected)) => cwd == expected,
        _ => false,
    }
}

/// Verify the live process still matches the persisted identity, belongs to
/// this user, is one of this app's managed argv shapes for the expected
/// harness, and (for a workspace child) serves the expected directory.
#[cfg(target_os = "linux")]
pub(crate) fn verify_managed_child_identity(
    identity: &ManagedChildIdentity,
    expected_harness: &HarnessId,
    expected_directory: Option<&Path>,
) -> Result<(), String> {
    let Some(uid) = current_uid() else {
        return Err("could not determine the current user".into());
    };
    verify_managed_child_identity_for_uid(identity, expected_harness, expected_directory, uid)
}

#[cfg(target_os = "linux")]
fn verify_managed_child_identity_for_uid(
    identity: &ManagedChildIdentity,
    expected_harness: &HarnessId,
    expected_directory: Option<&Path>,
    expected_uid: u32,
) -> Result<(), String> {
    let current = capture_managed_child_identity(identity.pid)
        .ok_or_else(|| "the stored pid is not a live managed harness child".to_string())?;
    if current != *identity {
        let mut fields = Vec::new();
        if current.pid != identity.pid {
            fields.push("pid");
        }
        if current.start_time != identity.start_time {
            fields.push("start-time");
        }
        if current.argv != identity.argv {
            fields.push("argv");
        }
        if current.executable != identity.executable {
            fields.push("executable");
        }
        if current.cwd != identity.cwd {
            fields.push("cwd");
        }
        return Err(format!(
            "the live pid no longer matches the stored start-time/argv/executable ({})",
            fields.join(", ")
        ));
    }
    if process_uid(identity.pid) != Some(expected_uid) {
        return Err("the stored pid is not owned by this user".into());
    }
    let Some((harness, _)) = managed_child_command(identity) else {
        return Err("the stored argv is not an exact managed launch shape".into());
    };
    if &harness != expected_harness {
        return Err(format!(
            "the stored child argv names harness {harness}, not {expected_harness}"
        ));
    }
    if let Some(expected_directory) = expected_directory {
        let Some(cwd) = &identity.cwd else {
            return Err("the stored child identity has no working directory".into());
        };
        if !same_directory(cwd, expected_directory) {
            return Err("the stored child working directory does not match the workspace".into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_managed_child_identity(
    _identity: &ManagedChildIdentity,
    _expected_harness: &HarnessId,
    _expected_directory: Option<&Path>,
) -> Result<(), String> {
    Err("managed-child adoption is unavailable on this platform".into())
}

/// Verify a stored loopback endpoint matches the managed child's argv port.
pub(crate) fn verify_managed_child_endpoint(
    identity: &ManagedChildIdentity,
    base_url: &str,
) -> Result<(), String> {
    let Some((_, port)) = managed_child_command(identity) else {
        return Err("the stored argv is not an exact managed launch shape".into());
    };
    let expected = format!("http://127.0.0.1:{port}");
    if base_url.trim_end_matches('/') != expected {
        return Err("the stored endpoint does not match the child's loopback port".into());
    }
    Ok(())
}

/// Whether the live process still exactly matches an adopted identity and
/// belongs to this user. Used by exit probes and before any adopted signal.
#[cfg(target_os = "linux")]
fn managed_child_identity_is_current(identity: &ManagedChildIdentity) -> bool {
    let Some(current) = capture_managed_child_identity(identity.pid) else {
        return false;
    };
    current == *identity && current_uid().is_some_and(|uid| process_uid(identity.pid) == Some(uid))
}

#[cfg(not(target_os = "linux"))]
fn managed_child_identity_is_current(_identity: &ManagedChildIdentity) -> bool {
    false
}

/// Re-verify an adopted child and SIGTERM exactly that process. A changed
/// start-time/argv/executable or a reused pid is refused, never killed.
#[cfg(target_os = "linux")]
pub(crate) fn terminate_verified_managed_child(
    identity: &ManagedChildIdentity,
) -> Result<(), String> {
    if !managed_child_identity_is_current(identity) {
        return Err("the adopted child's identity no longer matches; refusing to signal".into());
    }
    let handle = pidfd_open(identity.pid)
        .map_err(|error| format!("could not open the adopted child pid: {error}"))?;
    if !managed_child_identity_is_current(identity) {
        return Err("the adopted child changed before signalling; refusing to signal".into());
    }
    pidfd_signal(&handle, libc::SIGTERM)
        .map_err(|error| format!("could not signal the adopted child: {error}"))?;
    // Prefer the graceful stop, but do not return while the adopted child is
    // still alive. A pidfd names the exact process even across the wait.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        if !managed_child_identity_is_current(identity) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !managed_child_identity_is_current(identity) {
        return Ok(());
    }
    pidfd_signal(&handle, libc::SIGKILL)
        .map_err(|error| format!("could not kill the adopted child: {error}"))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        if !managed_child_identity_is_current(identity) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("the adopted child did not exit after SIGKILL".into())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn terminate_verified_managed_child(
    _identity: &ManagedChildIdentity,
) -> Result<(), String> {
    Err("managed-child adoption is unavailable on this platform".into())
}

// ---- stale managed children ----------------------------------------------

/// A managed harness child recognized from its command line.
///
/// The two shapes are the launch argv the harness descriptors build:
/// `dsh web --no-open --host 127.0.0.1 --port <n>` and
/// `opencode serve --hostname 127.0.0.1 --port <n>`.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManagedChild {
    DshWeb { port: u16 },
    OpencodeServe { port: u16 },
}

#[cfg(unix)]
impl ManagedChild {
    /// The harness id, for a log line.
    fn harness(self) -> &'static str {
        match self {
            Self::DshWeb { .. } => "dsh",
            Self::OpencodeServe { .. } => "opencode",
        }
    }

    /// The loopback port the child serves.
    fn port(self) -> u16 {
        match self {
            Self::DshWeb { port } | Self::OpencodeServe { port } => port,
        }
    }
}

/// The launch arguments of the two managed children, in the order the
/// descriptors write them. The token after `--port` is parsed separately.
#[cfg(unix)]
const DSH_WEB_ARGS: &[&str] = &["web", "--no-open", "--host", "127.0.0.1", "--port"];
#[cfg(unix)]
const OPENCODE_SERVE_ARGS: &[&str] = &["serve", "--hostname", "127.0.0.1", "--port"];

/// JavaScript runtimes an npm/bun bin shim uses to exec the harness script.
#[cfg(unix)]
const JS_RUNTIMES: &[&str] = &["node", "nodejs", "bun", "deno"];

/// The managed child one `/proc/<pid>/cmdline` body names, when it is exactly
/// a shape this app spawns.
///
/// The executable part is not fixed to the binary's own name: the app spawns
/// `dsh`, and an npm-installed `dsh` is a shell shim that execs
/// `node …/@deepseek-ai/dsh/lib/bin.js`, so the kernel records the runtime and
/// its script instead. [`managed_program`] accepts both forms. Anything else
/// — another executable, extra or reordered flags, a different host, the
/// user's own `dsh web --patch …` — is `None`.
#[cfg(unix)]
fn managed_child_from_cmdline(cmdline: &str) -> Option<ManagedChild> {
    let argv = argv_from_cmdline(cmdline);
    if let Some(port) = managed_port(&argv, DSH_WEB_ARGS, "dsh") {
        return Some(ManagedChild::DshWeb { port });
    }
    managed_port(&argv, OPENCODE_SERVE_ARGS, "opencode")
        .map(|port| ManagedChild::OpencodeServe { port })
}

/// Split a `/proc/<pid>/cmdline` body into its arguments. Every argument is
/// NUL-terminated, so the one empty piece at the end is the terminator, not an
/// argument; an empty argument before it stays in place and fails the exact
/// shape match.
#[cfg(unix)]
fn argv_from_cmdline(cmdline: &str) -> Vec<&str> {
    let mut argv: Vec<&str> = cmdline.split('\0').collect();
    if argv.last().is_some_and(|argument| argument.is_empty()) {
        argv.pop();
    }
    argv
}

/// The port of a managed child, when `argv` ends with one of the launch
/// argument lists and the tokens before it name `harness`.
#[cfg(unix)]
fn managed_port(argv: &[&str], launch_args: &[&str], harness: &str) -> Option<u16> {
    let (port, head) = argv.split_last()?;
    let port = port_number(port)?;
    let split = head.len().checked_sub(launch_args.len())?;
    let (program, tail) = head.split_at(split);
    (tail == launch_args && managed_program(program, harness)).then_some(port)
}

/// True when `program` is one of the ways `harness`'s executable appears in a
/// command line: the binary itself (`dsh`, `opencode`, with or without
/// `.exe`), or the JavaScript script an npm/bun bin shim execs in its place.
/// The script path must carry the harness name, so an unrelated script run
/// with the same arguments is not mistaken for a managed child.
#[cfg(unix)]
fn managed_program(program: &[&str], harness: &str) -> bool {
    match program {
        [binary] => program_stem(binary).eq_ignore_ascii_case(harness),
        [runtime, script] => {
            let runtime = program_stem(runtime);
            JS_RUNTIMES
                .iter()
                .any(|known| runtime.eq_ignore_ascii_case(known))
                && script.to_ascii_lowercase().contains(harness)
        }
        _ => false,
    }
}

/// The last component of an argv token, without a `.exe` suffix:
/// `…/bin/opencode.exe` is `opencode`.
#[cfg(unix)]
fn program_stem(program: &str) -> &str {
    let name = program.rsplit('/').next().unwrap_or(program);
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
}

/// A port argument exactly as the launch args write it: canonical decimal and
/// nonzero (the app always picks a real free port).
#[cfg(unix)]
fn port_number(token: &str) -> Option<u16> {
    let port: u16 = token.parse().ok()?;
    (port != 0 && port.to_string() == token).then_some(port)
}

/// The managed child one `/proc` snapshot describes when it is stale: an exact
/// managed shape, parented to init (the run that spawned it is gone) and owned
/// by this user. `current_uid` is passed in so the guard is pure and testable
/// without touching a live process. A process reparented to a subreaper
/// instead of init is deliberately skipped: something owns it, and killing
/// under a live parent is the one thing this sweep must never do.
#[cfg(unix)]
fn stale_managed_child(
    cmdline: &str,
    parent: u32,
    owner: u32,
    current_uid: u32,
) -> Option<ManagedChild> {
    if parent != 1 || owner != current_uid {
        return None;
    }
    managed_child_from_cmdline(cmdline)
}

/// The parent pid from `/proc/<pid>/stat`: field 4, read after the final `)`
/// of the comm field (which may itself contain spaces and parentheses).
#[cfg(unix)]
fn parent_pid_from_stat(stat: &str) -> Option<u32> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    // the fields after the comm are `state`, `ppid`, …
    after_comm.split_whitespace().nth(1)?.parse().ok()
}

/// Stop the managed harness children a previous app run left behind as
/// orphans.
///
/// This runs once in `run()`, before the window opens and before this run
/// starts a server of its own. A managed server is a child of this process:
/// a clean quit stops it, but SIGTERM/SIGKILL leaves it parented to init
/// (PPID 1) while it still holds its port and memory. The sweep only considers
/// processes that are exactly one of this app's launch argv shapes, are
/// orphans and belong to this user; the user's own `dsh web --patch …` and any
/// server of a live instance (its parent is still alive) are never candidates.
/// A failure is logged and startup continues.
#[cfg(unix)]
pub fn reap_stale_children() {
    reap_stale_children_except(&[]);
}

/// Read-only report of exact-shape managed children orphaned to init under
/// this user. The doctor uses this to name potential leftovers; it never
/// signals or reaps anything. Empty when `/proc` is unavailable.
#[cfg(unix)]
pub fn report_stale_children() -> Vec<(u32, HarnessId)> {
    // SAFETY: getuid reads this process's real user id.
    let current_uid = unsafe { libc::getuid() };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if let Some(child) = stale_child_at_under_parent(pid, current_uid, 1) {
            stale.push((pid, HarnessId::new(child.harness())));
        }
    }
    stale.sort_by_key(|(pid, _)| *pid);
    stale
}

/// Read-only orphan report is empty where `/proc` is unavailable.
#[cfg(not(unix))]
pub fn report_stale_children() -> Vec<(u32, HarnessId)> {
    Vec::new()
}

/// Reap orphaned managed children except the identities already adopted by
/// the caller. A protected identity is skipped only when the live process
/// still exactly matches it; a dead/reused pid is not protected. This is the
/// handoff T14 uses after adoption so the remainder is swept normally.
#[cfg(unix)]
pub fn reap_stale_children_except(protected: &[ManagedChildIdentity]) {
    reap_stale_children_under_parent(protected, 1);
}

/// The scan behind the public sweep, parameterized by the parent pid that
/// means "orphaned to init". Production always passes 1; the process tests use
/// the test user's orphan subreaper so they can exercise a real orphan sweep
/// without teaching production to trust a live parent such as a systemd unit.
#[cfg(unix)]
fn reap_stale_children_under_parent(protected: &[ManagedChildIdentity], orphan_parent: u32) {
    // SAFETY: getuid reads the calling process's own real user id; it has no
    // preconditions and cannot fail.
    let current_uid = unsafe { libc::getuid() };
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(err) => {
            // no /proc on this Unix: nothing to sweep
            tracing::debug!("stale child sweep skipped: {err}");
            return;
        }
    };
    let mut stopped = 0;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if protected
            .iter()
            .any(|identity| identity.pid == pid && managed_child_identity_is_current(identity))
        {
            tracing::debug!("kept adopted managed child pid {pid} out of the stale sweep");
            continue;
        }
        let Some(child) = stale_child_at_under_parent(pid, current_uid, orphan_parent) else {
            continue;
        };
        if stop_stale_child(pid, child, current_uid, orphan_parent) {
            stopped += 1;
        }
    }
    if stopped > 0 {
        tracing::info!("stopped {stopped} stale managed harness child(ren) from a previous run");
    }
}

/// Windows has no `/proc/<pid>/cmdline`, so the sweep is a no-op there.
#[cfg(not(unix))]
pub fn reap_stale_children() {}

#[cfg(not(unix))]
pub fn reap_stale_children_except(_protected: &[ManagedChildIdentity]) {}

/// Read one process's parent, owner and command line and reduce them to the
/// stale managed child they describe.
/// Read one process's parent, owner and command line and reduce them to the
/// stale managed child they describe. `orphan_parent` is the only parent
/// accepted as an orphan holder; production passes 1.
#[cfg(unix)]
fn stale_child_at_under_parent(
    pid: u32,
    current_uid: u32,
    orphan_parent: u32,
) -> Option<ManagedChild> {
    use std::os::unix::fs::MetadataExt as _;

    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let parent = parent_pid_from_stat(&stat)?;
    let owner = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    // Only the configured orphan holder is a stale candidate. A live parent
    // (including a systemd user service supervised by systemd --user) is never
    // treated as an orphan.
    let parent = if parent == orphan_parent { 1 } else { parent };
    stale_managed_child(
        &String::from_utf8_lossy(&cmdline),
        parent,
        owner,
        current_uid,
    )
}

/// Signal one stale child through a pidfd, after re-reading it through the
/// same pid. Returns true when the signal was sent.
#[cfg(target_os = "linux")]
fn stop_stale_child(pid: u32, child: ManagedChild, current_uid: u32, orphan_parent: u32) -> bool {
    let handle = match pidfd_open(pid) {
        Ok(handle) => handle,
        Err(err) => {
            // it exited between the two reads, or the kernel has no
            // pidfd_open. Never fall back to a bare kill: a recycled pid
            // could then belong to an unrelated process.
            tracing::debug!("kept stale {} child pid {pid}: {err}", child.harness());
            return false;
        }
    };
    // The scan and this check are two reads, so the pid may have exited and
    // been reused in between. The handle is the proof: it names one process,
    // and a signal through it can never reach a later process that reused the
    // pid (that would be an unrelated kill).
    if stale_child_at_under_parent(pid, current_uid, orphan_parent) != Some(child) {
        return false;
    }
    match pidfd_terminate(&handle) {
        Ok(()) => {
            tracing::info!(
                "stopped stale {} child (pid {pid}, port {})",
                child.harness(),
                child.port()
            );
            true
        }
        Err(err) => {
            tracing::warn!(
                "could not stop stale {} child (pid {pid}): {err}",
                child.harness()
            );
            false
        }
    }
}

/// Non-Linux Unix has no pidfd, so re-read the process immediately before the
/// signal; the window between the check and the kill is as small as it can be.
#[cfg(all(unix, not(target_os = "linux")))]
fn stop_stale_child(pid: u32, child: ManagedChild, current_uid: u32, orphan_parent: u32) -> bool {
    if stale_child_at_under_parent(pid, current_uid, orphan_parent) != Some(child) {
        return false;
    }
    // SAFETY: kill sends a signal to the pid this function just checked is an
    // orphan owned by this user and one of its managed shapes; a failure is an
    // errno, not undefined behavior.
    let sent = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if sent != 0 {
        tracing::warn!(
            "could not stop stale {} child (pid {pid}): {}",
            child.harness(),
            std::io::Error::last_os_error()
        );
        return false;
    }
    tracing::info!(
        "stopped stale {} child (pid {pid}, port {})",
        child.harness(),
        child.port()
    );
    true
}

/// A pidfd for `pid` (Linux 5.3+), so signalling cannot be redirected by pid
/// reuse.
#[cfg(target_os = "linux")]
fn pidfd_open(pid: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd as _, OwnedFd};

    // SAFETY: pidfd_open takes a pid and a flags word and returns a new fd or
    // -1 with errno set; both arguments are plain integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a successful pidfd_open returned a fresh fd owned by this
    // process; OwnedFd closes it exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// SIGTERM the process a pidfd names (Linux 5.3+).
#[cfg(target_os = "linux")]
fn pidfd_terminate(handle: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    pidfd_signal(handle, libc::SIGTERM)
}

/// Send one signal to the exact process a pidfd names.
#[cfg(target_os = "linux")]
fn pidfd_signal(handle: &std::os::fd::OwnedFd, signal: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;

    // SAFETY: the pidfd is live for this call. A null siginfo asks the kernel
    // for the signal's standard payload, and flags is 0.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            handle.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) async fn is_healthy(client: &reqwest::Client, base_url: &str) -> bool {
    matches!(
        client
            .get(format!("{base_url}/global/health"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await,
        Ok(resp) if resp.status().is_success()
    )
}

/// The registry's per-workspace harness, which this client module serves.
fn workspace_harness_id() -> HarnessId {
    crate::harness::workspace_harness().unwrap_or_else(|| HarnessId::new("opencode"))
}

pub fn find_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

// ---- REST + SSE client ---------------------------------------------------

// Clone shares the connection pool (reqwest::Client is an Arc inside) — the
// command loop clones the workspace's client per request instead of building
// a fresh pool + TLS config per request.
#[derive(Clone)]
pub struct ApiClient {
    /// The `/event` SSE connection: no total timeout (it lives as long as the
    /// session), only a bounded connect phase.
    stream_http: reqwest::Client,
    /// Short REST calls: bounded end to end so a wedged server cannot leave a
    /// tile loading forever (audit B11). The two long POSTs override this with
    /// their own 600 s timeout.
    rest: reqwest::Client,
    pub base_url: String,
}

impl ApiClient {
    pub fn new(base_url: &str) -> Self {
        let stream_http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let rest = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        Self {
            stream_http,
            rest,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// One low-cost `/global/health` probe, used by the harness adapter's
    /// health poll and its reconnect gate.
    pub async fn healthy(&self) -> bool {
        is_healthy(&self.rest, &self.base_url).await
    }

    pub async fn create_session(&self, title: &str) -> Result<SessionInfo> {
        let resp = self
            .rest
            .post(format!("{}/session", self.base_url))
            .json(&json!({ "title": title }))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(read_session(&value))
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let resp = self
            .rest
            .get(format!("{}/session", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value
            .as_array()
            .map(|arr| arr.iter().map(read_session).collect())
            .unwrap_or_default())
    }

    pub async fn get_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>> {
        let resp = self
            .rest
            .get(format!("{}/session/{}/message", self.base_url, session_id))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        let mut messages = Vec::new();
        if let Some(arr) = value.as_array() {
            for m in arr {
                let info = m.get("info").cloned().unwrap_or(Value::Null);
                let (Some(id), Some(role)) = (
                    info.get("id").and_then(Value::as_str),
                    info.get("role").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let created_ms = info
                    .pointer("/time/created")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let parts = m
                    .get("parts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                messages.push(StoredMessage {
                    id: id.to_string(),
                    role: role.to_string(),
                    created_ms,
                    info,
                    parts,
                });
            }
        }
        Ok(messages)
    }

    pub async fn rename_session(&self, session_id: &str, title: &str) -> Result<SessionInfo> {
        let resp = self
            .rest
            .patch(format!("{}/session/{}", self.base_url, session_id))
            .json(&json!({ "title": title }))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(read_session(&value))
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<()> {
        let resp = self
            .rest
            .delete(format!("{}/session/{}", self.base_url, session_id))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn abort(&self, session_id: &str) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/session/{}/abort", self.base_url, session_id))
            .json(&json!({}))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    /// Fire-and-forget chat send; the answer arrives on the event stream.
    pub async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        model: Option<&str>,
        variant: Option<&str>,
        agent: Option<&str>,
        attachments: &[(String, String, std::sync::Arc<Vec<u8>>)], // (filename, mime, bytes)
    ) -> Result<()> {
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(json!({ "type": "text", "text": text }));
        }
        for (file_name, mime, data) in attachments {
            parts.push(json!({
                "type": "file",
                "mime": mime,
                "filename": file_name,
                "url": format!("data:{mime};base64,{}", base64_encode(data)),
            }));
        }
        let mut body = json!({ "parts": parts });
        if let Some(model) = model {
            let (provider_id, model_id) = match model.split_once('/') {
                Some((p, m)) => (p, m),
                None => (model, ""),
            };
            body["model"] = json!({ "providerID": provider_id, "modelID": model_id });
        }
        if let Some(variant) = variant {
            body["variant"] = json!(variant);
        }
        if let Some(agent) = agent {
            body["agent"] = json!(agent);
        }
        let resp = self
            .rest
            .post(format!("{}/session/{}/message", self.base_url, session_id))
            .json(&body)
            .timeout(Duration::from_secs(600))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    /// Server-side slash command / skill execution (POST /session/{id}/command):
    /// the server expands the template, honors the command's own agent/model
    /// config and starts the turn — the client never sees the expanded text.
    /// `model` is a "provider/model" string on this route, unlike the object
    /// shape the plain message route takes.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parameter list mirrors the server's POST body one-to-one"
    )]
    pub async fn send_command(
        &self,
        session_id: &str,
        name: &str,
        args: &str,
        model: Option<&str>,
        variant: Option<&str>,
        agent: Option<&str>,
        attachments: &[(String, String, std::sync::Arc<Vec<u8>>)], // (filename, mime, bytes)
    ) -> Result<()> {
        let mut body = json!({ "command": name, "arguments": args });
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        if let Some(variant) = variant {
            body["variant"] = json!(variant);
        }
        if let Some(agent) = agent {
            body["agent"] = json!(agent);
        }
        if !attachments.is_empty() {
            let parts: Vec<_> = attachments
                .iter()
                .map(|(file_name, mime, data)| {
                    json!({
                        "type": "file",
                        "mime": mime,
                        "filename": file_name,
                        "url": format!("data:{mime};base64,{}", base64_encode(data)),
                    })
                })
                .collect();
            body["parts"] = json!(parts);
        }
        let resp = self
            .rest
            .post(format!("{}/session/{}/command", self.base_url, session_id))
            .json(&body)
            .timeout(Duration::from_secs(600))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    /// On-demand context compaction (POST /session/{id}/summarize): the
    /// server replaces older history with its summary. The route needs an
    /// explicit provider/model, unlike the plain message route's object shape.
    pub async fn compact_session(&self, session_id: &str, model: &str) -> Result<()> {
        let (provider_id, model_id) = match model.split_once('/') {
            Some((provider, model)) => (provider, model),
            None => (model, ""),
        };
        let resp = self
            .rest
            .post(format!(
                "{}/session/{}/summarize",
                self.base_url, session_id
            ))
            .json(&json!({
                "providerID": provider_id,
                "modelID": model_id,
                "auto": false,
            }))
            .timeout(Duration::from_secs(600))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn respond_permission(
        &self,
        session_id: &str,
        permission_id: &str,
        response: &str,
    ) -> Result<()> {
        let resp = self
            .rest
            .post(format!(
                "{}/session/{}/permissions/{}",
                self.base_url, session_id, permission_id
            ))
            .json(&json!({ "response": response }))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    /// The server's pending question asks. The adapter's tracked set can miss
    /// asks that arrived while its event stream was down, so a pull is
    /// authoritative when it answers.
    pub async fn get_questions(&self) -> Result<Vec<QuestionRequestInfo>> {
        let resp = self
            .rest
            .get(format!("{}/question", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value
            .as_array()
            .map(|arr| arr.iter().filter_map(read_question_request).collect())
            .unwrap_or_default())
    }

    pub async fn reply_question(&self, request_id: &str, answers: &[Vec<String>]) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/question/{}/reply", self.base_url, request_id))
            .json(&json!({ "answers": answers }))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn reject_question(&self, request_id: &str) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/question/{}/reject", self.base_url, request_id))
            .json(&json!({}))
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn get_agents(&self) -> Result<Vec<AgentInfo>> {
        let resp = self
            .rest
            .get(format!("{}/agent", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        let mut agents = Vec::new();
        if let Some(arr) = value.as_array() {
            for a in arr {
                let Some(name) = a.get("name").and_then(Value::as_str) else {
                    continue;
                };
                agents.push(AgentInfo {
                    name: name.to_string(),
                    mode: a.get("mode").and_then(Value::as_str).unwrap_or("").into(),
                    hidden: a.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                });
            }
        }
        Ok(agents)
    }

    /// The server's slash commands and skills, in server order.
    pub async fn get_commands(&self) -> Result<Vec<CommandInfo>> {
        let resp = self
            .rest
            .get(format!("{}/command", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        let mut commands = Vec::new();
        if let Some(arr) = value.as_array() {
            for c in arr {
                let Some(name) = c.get("name").and_then(Value::as_str) else {
                    continue;
                };
                commands.push(CommandInfo {
                    name_lower: name.to_lowercase(),
                    name: name.to_string(),
                    description: c
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    source: c
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("command")
                        .into(),
                });
            }
        }
        Ok(commands)
    }

    /// Filename search over the server's working directory (the `@` mention
    /// source); paths come back as the server reports them, usually relative.
    pub async fn find_files(&self, query: &str) -> Result<Vec<String>> {
        let resp = self
            .rest
            .get(format!("{}/find/file", self.base_url))
            .query(&[("query", query)])
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The server's merged config (global + project + env content). The `mcp`
    /// section lists the workspace's configured MCP servers.
    pub async fn get_config(&self) -> Result<Value> {
        let resp = self
            .rest
            .get(format!("{}/config", self.base_url))
            .send()
            .await?;
        error_for_status(resp)
            .await?
            .json()
            .await
            .map_err(anyhow::Error::from)
    }

    /// Runtime MCP toggles: they change which tools the running server exposes
    /// immediately, touch no config file, and a 404 just means the entry
    /// vanished from config between listing and acting — still a success.
    pub async fn mcp_connect(&self, name: &str) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/mcp/{}/connect", self.base_url, name))
            .json(&json!({}))
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn mcp_disconnect(&self, name: &str) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/mcp/{}/disconnect", self.base_url, name))
            .json(&json!({}))
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn get_models(&self) -> Result<Vec<ModelInfo>> {
        let resp = self
            .rest
            .get(format!("{}/config/providers", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        let mut models = Vec::new();
        if let Some(providers) = value.get("providers").and_then(Value::as_array) {
            for provider in providers {
                let Some(pid) = provider.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(models_map) = provider.get("models").and_then(Value::as_object) else {
                    continue;
                };
                for (name, m) in models_map {
                    let mut variants: Vec<String> = m
                        .get("variants")
                        .and_then(Value::as_object)
                        .map(|v| v.keys().cloned().collect())
                        .unwrap_or_default();
                    // picker order = effort tiers low→max, not alphabetical
                    variants.sort_by_key(|v| (crate::variant_rank(v), v.to_lowercase()));
                    let context_limit = m
                        .pointer("/limit/context")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    models.push(ModelInfo {
                        key: format!("{pid}/{name}"),
                        harness: workspace_harness_id(),
                        variants,
                        context_limit,
                    });
                }
            }
        }
        Ok(models)
    }

    /// Provider ids and display names from the same catalog `/config/providers`
    /// exposes; the model list only carries the `provider/model` key.
    pub async fn get_providers(&self) -> Result<Vec<(String, String)>> {
        let resp = self
            .rest
            .get(format!("{}/config/providers", self.base_url))
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        let mut providers = Vec::new();
        if let Some(entries) = value.get("providers").and_then(Value::as_array) {
            for provider in entries {
                let Some(id) = provider.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let name = provider.get("name").and_then(Value::as_str).unwrap_or(id);
                providers.push((id.to_string(), name.to_string()));
            }
        }
        Ok(providers)
    }

    /// Yields events from the /event SSE stream until it ends. `on_attached`
    /// fires once the server accepted the stream (response status is in) —
    /// the reconnect pump reports Connected from there, not from a mere
    /// attempt.
    pub async fn stream_events(
        &self,
        on_event: impl Fn(Value),
        on_attached: impl Fn(),
        stop: async_channel::Receiver<()>,
    ) -> Result<()> {
        use futures_util::StreamExt as _;
        let resp = self
            .stream_http
            .get(format!("{}/event", self.base_url))
            .send()
            .await?;
        let resp = error_for_status(resp).await?;
        on_attached();
        let mut stream = resp.bytes_stream();
        let mut buffer = Vec::new();
        loop {
            tokio::select! {
                _ = stop.recv() => return Ok(()),
                chunk = stream.next() => {
                    match chunk {
                        Some(Ok(bytes)) => buffer.extend_from_slice(&bytes),
                        Some(Err(err)) => return Err(err.into()),
                        None => return Ok(()),
                    }
                }
            }
            // extract complete lines
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line[..line.len() - 1]);
                let line = line.trim_end_matches('\r');
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload.is_empty() {
                    continue;
                }
                if let Ok(evt) = serde_json::from_str::<Value>(payload) {
                    on_event(evt);
                }
            }
        }
    }
}

async fn error_for_status(resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        let detail = truncate(&detail, 1000);
        tracing::warn!("request failed: {status} — {detail}");
        return Err(anyhow!(
            "{status}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(" — {detail}")
            }
        ));
    }
    Ok(resp)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        // byte budgets must land on a char boundary or multibyte text panics
        let mut cut = max;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &s[..cut])
    }
}

fn read_session(s: &Value) -> SessionInfo {
    SessionInfo {
        id: s.get("id").and_then(Value::as_str).unwrap_or("").into(),
        title: s.get("title").and_then(Value::as_str).unwrap_or("").into(),
        updated_ms: s
            .pointer("/time/updated")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        created_ms: s
            .pointer("/time/created")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        parent_id: s.get("parentID").and_then(Value::as_str).map(String::from),
        running: false,
        origin: s
            .get("origin")
            .and_then(Value::as_str)
            .filter(|origin| *origin == "subagent")
            .map(|_| SessionOrigin::Subagent),
    }
}

/// Shared by the /question listing and the question.asked event — same Request shape.
pub fn read_question_request(r: &Value) -> Option<QuestionRequestInfo> {
    let id = r.get("id").and_then(Value::as_str)?;
    let session_id = r.get("sessionID").and_then(Value::as_str)?;
    let questions_value = r.get("questions")?.as_array()?;
    let mut questions = Vec::new();
    for q in questions_value {
        let options = q
            .get("options")
            .and_then(Value::as_array)
            .map(|os| {
                os.iter()
                    .filter_map(|o| {
                        let label = o.get("label").and_then(Value::as_str)?;
                        Some(QuestionOptionInfo {
                            label: label.into(),
                            description: o
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        questions.push(QuestionPromptInfo {
            id: q.get("id").and_then(Value::as_str).unwrap_or("").into(),
            question: q
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            header: q.get("header").and_then(Value::as_str).unwrap_or("").into(),
            multiple: q
                .get("multiple")
                .and_then(Value::as_bool)
                .or_else(|| q.get("multiSelect").and_then(Value::as_bool))
                .unwrap_or(false),
            options,
        });
    }
    Some(QuestionRequestInfo {
        id: id.into(),
        session_id: session_id.into(),
        questions,
    })
}

pub(crate) fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// ---- runtime feed --------------------------------------------------------

/// Live state of a workspace's event pump. Connected is reported on every
/// successful SSE attach, Reconnecting once per drop of a connected stream
/// (carrying the failing attempt number of [`RECONNECT_MAX_ATTEMPTS`]),
/// Failed when those tries ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamStatus {
    Connected,
    Reconnecting { attempt: u32 },
    Failed,
}

/// Everything the GUI learns from its runtime arrives as one of these.
pub enum UiEvent {
    /// A folder was probed for its repository: `repository` is the main
    /// checkout when there is one, and `worktrees` its linked worktrees as
    /// (folder, branch-or-label), main excluded.
    RepositoryProbed {
        folder: String,
        repository: Option<String>,
        worktrees: Vec<(String, String)>,
    },
    /// A draft's worktree now exists; `folder` is its working directory.
    WorktreeCreated {
        tile_key: String,
        folder: String,
        branch: String,
    },
    /// A draft's worktree could not be created; the composer keeps the field.
    WorktreeFailed {
        tile_key: String,
        error: String,
    },
    /// A chat's worktree was restored, or the reason it could not be.
    WorktreeAttached {
        tile_key: String,
        folder: String,
        branch: String,
        error: Option<String>,
    },
    /// the spawned serve process exited on its own (not a user stop)
    ServerCrashed {
        ws_key: String,
    },
    Event {
        ws_key: String,
        event: Value,
    },
    StreamStatus {
        ws_key: String,
        status: StreamStatus,
    },
    /// Latest /global/health answer; None until the first poll lands.
    HealthChanged {
        ws_key: String,
        healthy: Option<bool>,
    },
    AgentsLoaded {
        result: Result<Vec<AgentInfo>>,
    },
    MessagesLoaded {
        ws_key: String,
        session_id: String,
        result: Result<Vec<StoredMessage>>,
    },
    SessionDeleted {
        session_id: String,
        result: Result<()>,
    },
}

// The headless runtime owns every harness process; the GUI owns worktrees on
// its own worker. The raw harness-event JSON above is still emitted by the
// adapters' pumps and translated into typed HarnessEvents.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode_base64;

    #[test]
    fn base64_roundtrips_rfc4648_vectors() {
        for (raw, want) in [
            (&b""[..], ""),
            (b"f".as_slice(), "Zg=="),
            (b"fo".as_slice(), "Zm8="),
            (b"foo".as_slice(), "Zm9v"),
            (b"foob".as_slice(), "Zm9vYg=="),
            (b"fooba".as_slice(), "Zm9vYmE="),
            (b"foobar".as_slice(), "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw), want, "encoding {raw:?}");
            assert_eq!(decode_base64(want).as_deref(), Some(raw), "decoding {want}");
        }
        // the attachment decoder tolerates transport newlines
        assert_eq!(
            decode_base64("Zm9v\nYmFy").as_deref(),
            Some(b"foobar".as_slice())
        );
        assert_eq!(decode_base64("not*base64"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_child_outlives_the_spawn_blocking_worker() {
        fn args(_port: u16) -> Vec<String> {
            vec![
                "-c".into(),
                "echo 'http://127.0.0.1:1/?token=abc'; sleep 5".into(),
            ]
        }
        fn env() -> Vec<(&'static str, &'static str)> {
            Vec::new()
        }
        fn capture(line: &str) -> Option<String> {
            crate::dsh::token_from_line(line).map(str::to_string)
        }
        let spec = crate::harness::LaunchSpec {
            args,
            env,
            readiness: crate::harness::Readiness::LaunchCredential,
            timeout: Duration::from_secs(5),
            attach_healthy: false,
            capture_line: Some(capture),
            timeout_message: "fake child did not print its token",
        };
        // the real start path runs on a spawn_blocking worker, and Linux's
        // parent-death signal is tied to that thread: the child must survive
        // the worker retiring, or every managed server dies ~20 s in
        let process = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(ServerProcess::start(spec, "sh", ".", 0, |_| {}))
        })
        .join()
        .expect("start thread")
        .expect("fake child starts");

        std::thread::sleep(Duration::from_millis(500));
        let alive = process
            .child
            .lock()
            .expect("child lock")
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .is_some_and(|status| status.is_none());
        let mut process = process;
        process.stop();
        assert!(alive, "the managed child was killed with its spawn thread");
    }

    /// One `/proc/<pid>/cmdline` body: every argument NUL-terminated.
    #[cfg(unix)]
    fn argv_line(argv: &[&str]) -> String {
        let mut line = argv.join("\0");
        line.push('\0');
        line
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_dsh_child_is_recognized_in_every_launch_form() {
        // the configured executable itself, bare or as a path
        for argv in [
            ["dsh", "web", "--no-open", "--host", "127.0.0.1", "--port", "4096"].as_slice(),
            ["/usr/local/bin/dsh", "web", "--no-open", "--host", "127.0.0.1", "--port", "4096"]
                .as_slice(),
            // an npm-installed dsh is a shell shim that execs Node; the kernel
            // records the runtime and the package script, not `dsh`
            [
                "node",
                "/home/u/.local/share/mise/installs/npm-deepseek-ai-dsh/0.2.2/node_modules/@deepseek-ai/dsh/lib/bin.js",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "4096",
            ]
            .as_slice(),
        ] {
            assert_eq!(
                managed_child_from_cmdline(&argv_line(argv)),
                Some(ManagedChild::DshWeb { port: 4096 }),
                "argv {argv:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_opencode_child_is_recognized_in_every_launch_form() {
        for argv in [
            ["opencode", "serve", "--hostname", "127.0.0.1", "--port", "5123"].as_slice(),
            // the npm package ships its Linux binary with the Windows suffix
            [
                "/home/u/.local/share/mise/installs/opencode/2.3.2/node_modules/@opencode/cli/bin/opencode.exe",
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                "5123",
            ]
            .as_slice(),
        ] {
            assert_eq!(
                managed_child_from_cmdline(&argv_line(argv)),
                Some(ManagedChild::OpencodeServe { port: 5123 }),
                "argv {argv:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unmanaged_command_lines_are_left_alone() {
        let dsh_script = "/home/u/.local/share/mise/installs/npm-deepseek-ai-dsh/0.2.2/node_modules/@deepseek-ai/dsh/lib/bin.js";
        for argv in [
            // the user's own instance, the one shape called out by name
            [
                "dsh",
                "web",
                "--patch",
                "/home/u/.dsh/remote-host.overlay.yml",
                "--no-open",
            ]
            .as_slice(),
            [
                "node",
                dsh_script,
                "web",
                "--patch",
                "/tmp/overlay.yml",
                "--no-open",
            ]
            .as_slice(),
            // a different host, a reordered flag, an extra flag
            [
                "dsh",
                "web",
                "--no-open",
                "--host",
                "0.0.0.0",
                "--port",
                "4096",
            ]
            .as_slice(),
            [
                "dsh",
                "web",
                "--no-open",
                "--port",
                "4096",
                "--host",
                "127.0.0.1",
            ]
            .as_slice(),
            [
                "dsh",
                "web",
                "--no-open",
                "--verbose",
                "--host",
                "127.0.0.1",
                "--port",
                "4096",
            ]
            .as_slice(),
            // opencode's shape with dsh's host flag
            ["opencode", "serve", "--host", "127.0.0.1", "--port", "4096"].as_slice(),
            // the same flags under a program that is not one of the harnesses
            [
                "node",
                "/tmp/other-app/lib/bin.js",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "4096",
            ]
            .as_slice(),
            [
                "python3",
                "server.py",
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                "4096",
            ]
            .as_slice(),
            // something that merely mentions the shape in a shell command
            [
                "bash",
                "-c",
                "dsh web --no-open --host 127.0.0.1 --port 4096",
            ]
            .as_slice(),
            // not a port the launch args could have written
            [
                "dsh",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
            ]
            .as_slice(),
            [
                "dsh",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "+4096",
            ]
            .as_slice(),
            [
                "dsh",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "04096",
            ]
            .as_slice(),
            [
                "dsh",
                "web",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "65536",
            ]
            .as_slice(),
            ["dsh", "web", "--no-open", "--host", "127.0.0.1", "--port"].as_slice(),
            // an empty argument is not normalized away
            [
                "dsh",
                "web",
                "",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                "4096",
            ]
            .as_slice(),
            // limits
            ["dsh"].as_slice(),
            [""].as_slice(),
        ] {
            assert_eq!(
                managed_child_from_cmdline(&argv_line(argv)),
                None,
                "argv {argv:?}"
            );
        }
        assert_eq!(managed_child_from_cmdline(""), None);
        assert_eq!(managed_child_from_cmdline("\0"), None);
    }

    #[cfg(unix)]
    #[test]
    fn only_an_orphan_of_this_user_is_stale() {
        let opencode = argv_line(&[
            "opencode",
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            "5123",
        ]);
        let expected = Some(ManagedChild::OpencodeServe { port: 5123 });
        // PPID 1 and the same user: the run that spawned it is gone
        assert_eq!(stale_managed_child(&opencode, 1, 1000, 1000), expected);
        // a live parent still owns the child
        assert_eq!(stale_managed_child(&opencode, 4321, 1000, 1000), None);
        // another user's process is not ours to touch
        assert_eq!(stale_managed_child(&opencode, 1, 1001, 1000), None);
        // the user's own patch instance is never a managed shape
        let patch = argv_line(&["dsh", "web", "--patch", "/tmp/overlay.yml", "--no-open"]);
        assert_eq!(stale_managed_child(&patch, 1, 1000, 1000), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_pid_is_the_fourth_stat_field() {
        assert_eq!(
            parent_pid_from_stat("4242 (dsh web) S 1 4242 4242 0 -1"),
            Some(1)
        );
        // comm may contain spaces and parentheses of its own
        assert_eq!(
            parent_pid_from_stat("7 (evil ) name) R 900 7 7 0 -1"),
            Some(900)
        );
        assert_eq!(parent_pid_from_stat("not a stat line"), None);
        assert_eq!(parent_pid_from_stat("7 (dsh) R"), None);
        assert_eq!(parent_pid_from_stat(""), None);
    }

    #[cfg(target_os = "linux")]
    fn wait_identity_gone(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if capture_managed_child_identity(pid).is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fake child {pid} did not exit");
    }

    #[cfg(target_os = "linux")]
    fn reaper_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(target_os = "linux")]
    fn require_node_runtime() {
        let available = std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        assert!(
            available,
            "node is required to build the managed-child process fixture"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn adopted_stop_requires_the_exact_identity_before_signalling() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-adopt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-fake.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("script");
        let port = find_free_port().expect("port");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "node '{}' serve --hostname 127.0.0.1 --port {} >/dev/null 2>&1 & echo $!",
                script.display(),
                port
            ))
            .current_dir(&root)
            .output()
            .expect("spawn orphan");
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("pid");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Some(identity) = capture_managed_child_identity(pid)
                && identity.cwd.as_deref() == Some(root.to_string_lossy().as_ref())
            {
                break identity;
            }
            assert!(std::time::Instant::now() < deadline, "identity captured");
            std::thread::sleep(Duration::from_millis(10));
        };
        let harness = HarnessId::new("opencode");
        assert!(verify_managed_child_identity(&identity, &harness, Some(&root)).is_ok());
        assert!(
            verify_managed_child_endpoint(&identity, &format!("http://127.0.0.1:{port}")).is_ok()
        );

        let mut wrong = identity.clone();
        wrong.start_time = wrong.start_time.saturating_add(1);
        let mut refused = ServerProcess::adopt(&format!("http://127.0.0.1:{port}"), None, wrong);
        refused.stop();
        assert!(
            capture_managed_child_identity(pid).is_some(),
            "a mismatched identity is never signalled"
        );
        let mut wrong_pid = identity.clone();
        wrong_pid.pid = std::process::id();
        let mut refused_pid =
            ServerProcess::adopt(&format!("http://127.0.0.1:{port}"), None, wrong_pid);
        refused_pid.stop();
        assert!(
            std::fs::metadata(format!("/proc/{}", std::process::id())).is_ok(),
            "a changed live pid is never signalled"
        );

        let mut adopted =
            ServerProcess::adopt(&format!("http://127.0.0.1:{port}"), None, identity.clone());
        adopted.stop();
        wait_identity_gone(pid);
        assert!(
            terminate_verified_managed_child(&identity).is_err(),
            "a dead child's stale identity is never signalled"
        );
        // SAFETY: cleanup only; ignore ESRCH.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    static NODE_HEALTH_SCRIPT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

    #[cfg(target_os = "linux")]
    fn node_health_args(port: u16) -> Vec<String> {
        let script = NODE_HEALTH_SCRIPT.get().expect("script path");
        vec![
            script.to_string_lossy().into_owned(),
            "serve".into(),
            "--hostname".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port.to_string(),
        ]
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn started_process_captures_its_actual_identity_and_endpoint() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-start-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-health-fake.js");
        std::fs::write(
            &script,
            "const http=require('http'); const p=Number(process.argv[process.argv.indexOf('--port')+1]); http.createServer((req,res)=>{ if(req.url==='/global/health'){res.writeHead(200,{'content-type':'application/json'});res.end('{}');} else {res.writeHead(404);res.end();}}).listen(p,'127.0.0.1'); setInterval(()=>{},1000);\n",
        )
        .expect("script");
        let _ = NODE_HEALTH_SCRIPT.set(script);
        let port = find_free_port().expect("port");
        let spec = LaunchSpec {
            args: node_health_args,
            env: || Vec::new(),
            readiness: Readiness::HttpHealth,
            timeout: Duration::from_secs(5),
            attach_healthy: false,
            capture_line: None,
            timeout_message: "node fake health server did not start",
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut process = runtime
            .block_on(ServerProcess::start(
                spec,
                "node",
                &root.to_string_lossy(),
                port,
                |_| {},
            ))
            .expect("fake managed child starts");
        let attachment = process.reattach().expect("captured managed child identity");
        assert_eq!(attachment.base_url, format!("http://127.0.0.1:{port}"));
        let harness = HarnessId::new("opencode");
        assert!(verify_managed_child_identity(&attachment.identity, &harness, Some(&root)).is_ok());
        assert!(
            verify_managed_child_endpoint(
                &attachment.identity,
                &format!("http://127.0.0.1:{port}")
            )
            .is_ok()
        );
        let pid = attachment.identity.pid;
        process.stop();
        wait_identity_gone(pid);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_child_with_a_live_parent_is_never_reaped() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-live-parent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-live-parent-fake.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("script");
        let port = find_free_port().expect("port");
        let mut child = std::process::Command::new("node")
            .args([
                script.to_string_lossy().as_ref(),
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("live-parent fake child starts");
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if capture_managed_child_identity(pid).is_some() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "identity captured");
            std::thread::sleep(Duration::from_millis(10));
        }
        reap_stale_children_except(&[]);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            capture_managed_child_identity(pid).is_some(),
            "a managed child with a live parent is not a stale orphan"
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    struct SystemdServiceGuard {
        unit: String,
        pid: u32,
        root: std::path::PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Drop for SystemdServiceGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.unit])
                .output();
            // SAFETY: cleanup only; ignore ESRCH.
            unsafe {
                libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_user_service_with_managed_argv_is_not_reaped_as_an_orphan() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let probe = std::process::Command::new("systemd-run")
            .args(["--user", "--quiet", "--wait", "--collect", "true"])
            .output();
        if !probe.is_ok_and(|output| output.status.success()) {
            eprintln!("systemd user session unavailable; skipping systemd-owned process check");
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-systemd-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-systemd-fake.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("script");
        let port = find_free_port().expect("port");
        let unit = format!("warp-agent-t11-systemd-{}-{}", std::process::id(), port);
        let started = std::process::Command::new("systemd-run")
            .args([
                "--user",
                "--quiet",
                "--unit",
                &unit,
                "--property=Type=exec",
                "--collect",
                "node",
                script.to_string_lossy().as_ref(),
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .output();
        if !started.is_ok_and(|output| output.status.success()) {
            eprintln!("systemd-run unavailable; skipping systemd-owned process check");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pid = loop {
            let output = std::process::Command::new("systemctl")
                .args(["--user", "show", "-p", "MainPID", "--value", &unit])
                .output();
            if let Ok(output) = output
                && output.status.success()
                && let Ok(pid) = String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse::<u32>()
                && pid > 0
                && capture_managed_child_identity(pid).is_some()
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "systemd service MainPID captured"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let _service = SystemdServiceGuard { unit, pid, root };
        reap_stale_children_except(&[]);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            capture_managed_child_identity(pid).is_some(),
            "a systemd-owned managed service is not a stale orphan"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn orphan_sweep_reaps_unprotected_children_and_keeps_a_protected_identity() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-orphan-sweep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-orphan-fake.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("script");
        let port = find_free_port().expect("port");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "node '{}' serve --hostname 127.0.0.1 --port {} >/dev/null 2>&1 & echo $!",
                script.display(),
                port
            ))
            .current_dir(&root)
            .output()
            .expect("spawn orphan");
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("pid");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Some(identity) = capture_managed_child_identity(pid) {
                break identity;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "orphan identity captured"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| parent_pid_from_stat(&stat))
            .expect("parent pid");
        reap_stale_children_under_parent(std::slice::from_ref(&identity), parent);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            capture_managed_child_identity(pid).is_some(),
            "a protected exact identity is excluded from the stale sweep"
        );
        reap_stale_children_under_parent(&[], parent);
        wait_identity_gone(pid);
        // SAFETY: cleanup only; ignore ESRCH.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn identity_verification_rejects_wrong_owner_harness_endpoint_or_fields() {
        let _guard = reaper_test_lock();
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-verify-fake.js");
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("script");
        let port = find_free_port().expect("port");
        let port_text = port.to_string();
        let mut child = std::process::Command::new("node")
            .args([
                script.to_string_lossy().as_ref(),
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port_text,
            ])
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("fake child starts");
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Some(identity) = capture_managed_child_identity(pid) {
                break identity;
            }
            assert!(std::time::Instant::now() < deadline, "identity captured");
            std::thread::sleep(Duration::from_millis(10));
        };
        let opencode = HarnessId::new("opencode");
        assert!(verify_managed_child_identity(&identity, &opencode, Some(&root)).is_ok());
        let wrong_harness = HarnessId::new("dsh");
        assert!(
            verify_managed_child_identity(&identity, &wrong_harness, None).is_err(),
            "a mismatched harness association is rejected"
        );
        assert!(
            verify_managed_child_identity(&identity, &opencode, Some(&root.join("other"))).is_err(),
            "a mismatched workspace association is rejected"
        );
        let wrong_port = if port == u16::MAX { 1 } else { port + 1 };
        assert!(
            verify_managed_child_endpoint(&identity, &format!("http://127.0.0.1:{wrong_port}"))
                .is_err(),
            "a mismatched endpoint port is rejected"
        );
        let uid = current_uid().expect("uid");
        assert!(
            verify_managed_child_identity_for_uid(&identity, &opencode, Some(&root), uid + 1)
                .is_err(),
            "an owner mismatch is rejected"
        );
        let mut wrong_argv = identity.clone();
        wrong_argv.argv[1] = "/tmp/other-opencode.js".into();
        assert!(verify_managed_child_identity(&wrong_argv, &opencode, Some(&root)).is_err());
        let mut wrong_exe = identity.clone();
        wrong_exe.executable = Some("/nonexistent/opencode".into());
        assert!(verify_managed_child_identity(&wrong_exe, &opencode, Some(&root)).is_err());
        let mut wrong_pid = identity.clone();
        wrong_pid.pid = u32::MAX - 1;
        assert!(verify_managed_child_identity(&wrong_pid, &opencode, None).is_err());
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}
