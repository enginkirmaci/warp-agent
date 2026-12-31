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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::base64_encode;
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
    /// For a skill entry (`source == "skill"`), the skill **id** used to invoke
    /// it on harnesses where `id != name` (OpenCode v2's `/api/skill`). Falls
    /// back to `name` when the server reports no separate id.
    pub skill_id: Option<String>,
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

    /// Launch the managed child and wait for it to become reachable. The
    /// descriptor's [`LaunchSpec`] owns everything harness-specific: arguments,
    /// environment, what "up" means and how long to wait. Each launch gets a
    /// fresh loopback port of its own, so there is never an existing server to
    /// attach to; a child whose endpoint reports an interactive login instead
    /// keeps waiting inside `auth_timeout` rather than being killed.
    pub async fn start(
        spec: LaunchSpec,
        executable: &str,
        folder: &str,
        port: u16,
        on_log: impl Fn(String) + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        let base_url = format!("http://127.0.0.1:{port}");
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
        // Windows: bind the child (and any descendants it spawns) to a
        // kill-on-close Job Object. A forced host termination then closes the
        // job's last handle and the OS terminates the whole tree instead of
        // leaving orphaned `opencode serve` processes behind. A clean stop
        // still terminates the child explicitly; adoption/reaping remain the
        // fallback when the job could not be created or assigned (older
        // Windows, nested-job restrictions, or a child from another run).
        #[cfg(windows)]
        match child.raw_handle() {
            Some(raw) => windows_process::attach_to_managed_job(raw),
            None => tracing::warn!("spawned managed child exited before job assignment"),
        }

        // some children print a launch credential on stdout; the wait loop
        // below polls it
        let token_slot = Arc::new(Mutex::new(None::<String>));
        // stream stdout/stderr into the log; a line announcing a login page
        // also latches the interactive-login hint the readiness loop uses to
        // keep the still-alive child waiting for the human
        let login_hint = Arc::new(AtomicBool::new(false));
        let hint_sink = Arc::clone(&login_hint);
        let log = std::sync::Arc::new(move |line: String| {
            if looks_like_login(&line) {
                hint_sink.store(true, Ordering::SeqCst);
            }
            on_log(line);
        });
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
        let auth_grace = spec.auth_timeout;
        let mut auth_deadline: Option<std::time::Instant> = None;
        let mut login_detail: Option<String> = None;
        let token = loop {
            let now = std::time::Instant::now();
            if let Some(until) = auth_deadline {
                if now >= until {
                    let detail = login_detail.clone().unwrap_or_else(|| {
                        "opencode requires an interactive login before it becomes healthy".into()
                    });
                    tracing::warn!(
                        detail = %detail,
                        "opencode login was not completed in time"
                    );
                    return Err(anyhow!(
                        "auth-required: {detail} (waited {} s for the login page)",
                        auth_grace.as_secs()
                    ));
                }
            } else if now >= deadline {
                if auth_grace > Duration::ZERO && login_hint.load(Ordering::SeqCst) {
                    tracing::info!(
                        "opencode is waiting for an interactive login; keeping the live child for up to {} s",
                        auth_grace.as_secs()
                    );
                    auth_deadline = Some(now + auth_grace);
                } else {
                    tracing::warn!("{}", spec.timeout_message);
                    return Err(anyhow!("{}", spec.timeout_message));
                }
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
                Readiness::HttpHealth => match probe_health(&base_url).await {
                    HealthProbe::Ready => break None,
                    HealthProbe::AuthRequired(detail) => {
                        if auth_grace == Duration::ZERO {
                            tracing::warn!(%detail, "opencode requires an interactive login");
                            return Err(anyhow!("auth-required: {detail}"));
                        }
                        if auth_deadline.is_none() {
                            tracing::info!(
                                %detail,
                                "opencode is waiting for an interactive login; keeping the live child for up to {} s",
                                auth_grace.as_secs()
                            );
                            auth_deadline = Some(std::time::Instant::now() + auth_grace);
                        }
                        login_detail = Some(detail);
                    }
                    HealthProbe::Unavailable => {
                        if auth_grace > Duration::ZERO
                            && auth_deadline.is_none()
                            && login_hint.load(Ordering::SeqCst)
                        {
                            tracing::info!(
                                "opencode is waiting for an interactive login; keeping the live child for up to {} s",
                                auth_grace.as_secs()
                            );
                            auth_deadline = Some(std::time::Instant::now() + auth_grace);
                        }
                    }
                },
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
        // so argv/exe describe the actual executing process. On Windows the
        // child's own process handle is preferred: it pins the exact process
        // object across the pid-reuse window.
        #[cfg(windows)]
        let identity = {
            let guard = child.lock().expect("child lock");
            guard.as_ref().and_then(|spawned| {
                let raw = spawned.raw_handle()?;
                let pid = pid?;
                windows_process::capture_from_handle(pid, raw)
            })
        };
        #[cfg(not(windows))]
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

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn capture_managed_child_identity(_pid: u32) -> Option<ManagedChildIdentity> {
    None
}

#[cfg(windows)]
#[allow(dead_code)] // spawned children are captured through their own handle; kept for pid-based probes
pub(crate) fn capture_managed_child_identity(pid: u32) -> Option<ManagedChildIdentity> {
    windows_process::capture_pid(pid)
}

/// The harness id and managed port named by an identity's exact argv.
fn managed_child_command(identity: &ManagedChildIdentity) -> Option<(HarnessId, u16)> {
    let argv: Vec<&str> = identity.argv.iter().map(String::as_str).collect();
    match managed_child_from_argv(&argv)? {
        ManagedChild::DshWeb { port } => Some((HarnessId::new("dsh"), port)),
        ManagedChild::OpencodeServe { port } => Some((HarnessId::new("opencode"), port)),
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

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn verify_managed_child_identity(
    _identity: &ManagedChildIdentity,
    _expected_harness: &HarnessId,
    _expected_directory: Option<&Path>,
) -> Result<(), String> {
    Err("managed-child adoption is unavailable on this platform".into())
}

#[cfg(windows)]
pub(crate) fn verify_managed_child_identity(
    identity: &ManagedChildIdentity,
    expected_harness: &HarnessId,
    expected_directory: Option<&Path>,
) -> Result<(), String> {
    windows_process::verify(identity, expected_harness, expected_directory)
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
pub(crate) fn managed_child_identity_is_current(identity: &ManagedChildIdentity) -> bool {
    let Some(current) = capture_managed_child_identity(identity.pid) else {
        return false;
    };
    current == *identity && current_uid().is_some_and(|uid| process_uid(identity.pid) == Some(uid))
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn managed_child_identity_is_current(_identity: &ManagedChildIdentity) -> bool {
    false
}

/// Whether the live process still exactly matches an adopted identity and
/// belongs to this user. Used by exit probes, the runtime's liveness checks
/// and before any adopted signal.
#[cfg(windows)]
pub(crate) fn managed_child_identity_is_current(identity: &ManagedChildIdentity) -> bool {
    windows_process::identity_is_current(identity)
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

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn terminate_verified_managed_child(
    _identity: &ManagedChildIdentity,
) -> Result<(), String> {
    Err("managed-child adoption is unavailable on this platform".into())
}

#[cfg(windows)]
pub(crate) fn terminate_verified_managed_child(
    identity: &ManagedChildIdentity,
) -> Result<(), String> {
    windows_process::terminate(identity)
}

// ---- Windows managed children --------------------------------------------

#[cfg(windows)]
mod windows_process {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::OnceLock;
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree, STILL_ACTIVE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
        TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    /// `SYNCHRONIZE` is not re-exported by the `Win32_System_Threading` feature
    /// slice; it is the standard value from winnt.h.
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    /// Query-only opens must also request SYNCHRONIZE: `WaitForSingleObject`
    /// rejects a handle without it (WAIT_FAILED / access denied), which would
    /// make every live process look exited. Spawned-child handles already
    /// carry all access; every pid-based open uses this mask.
    const PROCESS_QUERY: u32 = PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS;
    const PROCESS_QUERY_AND_TERMINATE: u32 =
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE_ACCESS;

    /// A Win32 handle owned by Rust. Closes exactly once on drop.
    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn open_process(pid: u32, access: u32) -> Option<Self> {
            // SAFETY: OpenProcess is a plain syscall wrapper; a null return is
            // the documented failure value and is checked here.
            let handle = unsafe { OpenProcess(access, 0, pid) };
            (!handle.is_null()).then_some(Self(handle))
        }

        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by a Win32 open/create call and
            // is owned by this wrapper; it is not closed anywhere else.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn process_is_running(handle: HANDLE) -> bool {
        // A process handle can stay open after exit (the parent still holds
        // the CreateProcess handle), so querying the pid is not enough: the
        // kernel object must still be non-signaled. Every handle we open asks
        // for SYNCHRONIZE; if a caller ever passes one without it, fall back
        // to the exit code instead of reporting a live process as exited.
        // SAFETY: WaitForSingleObject with a zero timeout only observes state.
        let waited = unsafe { WaitForSingleObject(handle, 0) };
        if waited == WAIT_TIMEOUT {
            return true;
        }
        if waited == WAIT_OBJECT_0 {
            return false;
        }
        // WAIT_FAILED (or any unexpected wait result): GetExitCodeProcess only
        // needs PROCESS_QUERY_LIMITED_INFORMATION.
        let mut code: u32 = 0;
        // SAFETY: code is a valid out-pointer.
        if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
            return false;
        }
        code == STILL_ACTIVE as u32
    }

    fn filetime_value(time: &FILETIME) -> u64 {
        ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
    }

    fn creation_time(handle: HANDLE) -> Option<u64> {
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: all four out-pointers are valid stack FILETIME values.
        let ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        (ok != 0).then(|| filetime_value(&creation))
    }

    fn image_name(handle: HANDLE) -> Option<String> {
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        // SAFETY: buffer is valid for `length` UTF-16 units.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) };
        (ok != 0 && length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
    }

    /// Read another process's raw command line through
    /// `NtQueryInformationProcess(ProcessCommandLineInformation)`. The kernel
    /// returns a `UNICODE_STRING` header inside the caller buffer followed by
    /// the UTF-16 text, with `Buffer` pointing back into that same buffer.
    fn command_line(handle: HANDLE) -> Option<String> {
        let mut needed: u32 = 0;
        // SAFETY: a null probe buffer with length 0 only asks for the size.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                ProcessCommandLineInformation,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if status >= 0 || needed == 0 {
            return None;
        }
        // `Vec<usize>` gives pointer alignment suitable for UNICODE_STRING.
        let words = (needed as usize).div_ceil(size_of::<usize>());
        let mut buffer: Vec<usize> = vec![0; words.max(1)];
        let byte_len = (buffer.len() * size_of::<usize>()) as u32;
        let mut returned: u32 = 0;
        // SAFETY: buffer is writable for byte_len bytes and aligned.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                ProcessCommandLineInformation,
                buffer.as_mut_ptr() as *mut c_void,
                byte_len,
                &mut returned,
            )
        };
        if status < 0 {
            return None;
        }
        #[repr(C)]
        struct UnicodeString {
            length: u16,
            maximum_length: u16,
            buffer: *mut u16,
        }
        // SAFETY: the kernel wrote a UNICODE_STRING at the start of the
        // aligned buffer and reported success.
        let unicode = unsafe { &*(buffer.as_ptr() as *const UnicodeString) };
        let _ = unicode.maximum_length;
        let length = unicode.length as usize;
        if length == 0 || !length.is_multiple_of(2) || unicode.buffer.is_null() {
            return None;
        }
        // Never follow a pointer outside our own buffer.
        let base = buffer.as_ptr() as usize;
        let end = base + buffer.len() * size_of::<usize>();
        let start = unicode.buffer as usize;
        if start < base || start.checked_add(length)? > end {
            return None;
        }
        // SAFETY: the range was just proven inside the live allocation and
        // UTF-16 units are properly aligned.
        let units = unsafe { std::slice::from_raw_parts(unicode.buffer, length / 2) };
        Some(String::from_utf16_lossy(units))
    }

    /// Split a Windows command line into argv using the OS parser, so quoted
    /// paths with spaces and backslash escaping follow the same rules the
    /// child's CRT sees.
    fn split_command_line(command_line: &str) -> Option<Vec<String>> {
        let wide: Vec<u16> = command_line
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut argc: i32 = 0;
        // SAFETY: wide is NUL-terminated and live for the call.
        let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut argc) };
        if argv.is_null() || argc < 0 {
            return None;
        }
        let parsed = if argc == 0 {
            Some(Vec::new())
        } else {
            // SAFETY: CommandLineToArgvW returned `argc` valid string pointers.
            let pointers = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
            let mut parsed = Vec::with_capacity(pointers.len());
            for &pointer in pointers {
                if pointer.is_null() {
                    parsed.clear();
                    break;
                }
                let mut len = 0usize;
                // SAFETY: each returned string is NUL-terminated.
                while unsafe { *pointer.add(len) } != 0 {
                    len += 1;
                }
                // SAFETY: the scanned prefix is readable.
                let units = unsafe { std::slice::from_raw_parts(pointer, len) };
                parsed.push(String::from_utf16_lossy(units));
            }
            (!parsed.is_empty()).then_some(parsed)
        };
        // SAFETY: CommandLineToArgvW allocates with LocalAlloc; LocalFree is
        // the documented matching release.
        unsafe {
            LocalFree(argv as *mut c_void);
        }
        parsed
    }

    fn token_user_sid(process: HANDLE) -> Option<Vec<u8>> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: token out-pointer is valid; a zero return is checked.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return None;
        }
        let token = OwnedHandle(token);
        let mut needed: u32 = 0;
        // SAFETY: sizing probe with no output buffer.
        unsafe {
            GetTokenInformation(token.raw(), TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return None;
        }
        let words = (needed as usize).div_ceil(size_of::<usize>());
        let mut buffer: Vec<usize> = vec![0; words.max(1)];
        let byte_len = (buffer.len() * size_of::<usize>()) as u32;
        // SAFETY: buffer is aligned and writable for byte_len bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                buffer.as_mut_ptr() as *mut c_void,
                byte_len,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: the buffer holds a TOKEN_USER on success.
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let sid = user.User.Sid;
        if sid.is_null() {
            return None;
        }
        // SAFETY: sid points inside the valid TOKEN_USER buffer.
        let len = unsafe { GetLengthSid(sid) } as usize;
        if len == 0 {
            return None;
        }
        let base = buffer.as_ptr() as usize;
        let end = base + buffer.len() * size_of::<usize>();
        let start = sid as usize;
        if start < base || start.checked_add(len)? > end {
            return None;
        }
        // SAFETY: the byte range was just proven inside the allocation.
        Some(unsafe { std::slice::from_raw_parts(sid as *const u8, len) }.to_vec())
    }

    fn current_user_sid() -> Option<Vec<u8>> {
        token_user_sid(unsafe { GetCurrentProcess() })
    }

    fn owned_by_current_user(process: HANDLE) -> bool {
        let Some(current) = current_user_sid() else {
            return false;
        };
        token_user_sid(process).is_some_and(|target| target == current)
    }

    /// Capture the executing identity of a live process through an already
    /// open handle. The handle pins one process object, so pid reuse cannot
    /// redirect any of the reads. Returns None unless the process is alive and
    /// its command line is exactly one of this app's managed launch shapes.
    pub(super) fn capture_from_handle(pid: u32, handle: HANDLE) -> Option<ManagedChildIdentity> {
        if !process_is_running(handle) {
            return None;
        }
        let start_time = creation_time(handle)?;
        let command_line = command_line(handle)?;
        let argv = split_command_line(&command_line)?;
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        managed_child_from_argv(&argv_refs)?;
        // The executable path is part of the identity when the OS exposes it;
        // a failure to read it is tolerated rather than dropping a process we
        // could still shape-match.
        let executable = image_name(handle);
        Some(ManagedChildIdentity {
            pid,
            start_time,
            argv,
            executable,
            // Windows exposes no supported cross-process cwd query; the
            // creation time, executable and exact argv (including loopback
            // port) bind the instance instead.
            cwd: None,
        })
    }

    pub(super) fn capture_pid(pid: u32) -> Option<ManagedChildIdentity> {
        if pid == 0 {
            return None;
        }
        let process = OwnedHandle::open_process(pid, PROCESS_QUERY)?;
        capture_from_handle(pid, process.raw())
    }

    fn identity_matches_on_handle(identity: &ManagedChildIdentity, handle: HANDLE) -> bool {
        capture_from_handle(identity.pid, handle).is_some_and(|current| current == *identity)
    }

    pub(super) fn identity_is_current(identity: &ManagedChildIdentity) -> bool {
        let Some(process) = OwnedHandle::open_process(identity.pid, PROCESS_QUERY) else {
            return false;
        };
        owned_by_current_user(process.raw()) && identity_matches_on_handle(identity, process.raw())
    }

    pub(super) fn verify(
        identity: &ManagedChildIdentity,
        expected_harness: &HarnessId,
        expected_directory: Option<&Path>,
    ) -> Result<(), String> {
        let process = OwnedHandle::open_process(identity.pid, PROCESS_QUERY)
            .ok_or_else(|| "the stored pid is not a live managed harness child".to_string())?;
        let current = capture_from_handle(identity.pid, process.raw())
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
        if !owned_by_current_user(process.raw()) {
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
        if let (Some(expected_directory), Some(cwd)) = (expected_directory, identity.cwd.as_deref())
        {
            if Path::new(cwd) != expected_directory {
                return Err(
                    "the stored child working directory does not match the workspace".into(),
                );
            }
        }
        Ok(())
    }

    pub(super) fn terminate(identity: &ManagedChildIdentity) -> Result<(), String> {
        let process = OwnedHandle::open_process(identity.pid, PROCESS_QUERY_AND_TERMINATE)
            .ok_or_else(|| {
                "the adopted child's identity no longer matches; refusing to signal".to_string()
            })?;
        if !owned_by_current_user(process.raw())
            || !identity_matches_on_handle(identity, process.raw())
        {
            return Err(
                "the adopted child's identity no longer matches; refusing to signal".into(),
            );
        }
        // Re-check liveness through the same pinned handle immediately before
        // terminating. A process that exited in between is already stopped.
        if !process_is_running(process.raw()) {
            return Ok(());
        }
        // Windows has no cross-process SIGTERM for a detached console server;
        // TerminateProcess on the verified, pinned handle is the bounded stop.
        // SAFETY: the handle was verified to name the adopted child and has
        // PROCESS_TERMINATE access.
        let ok = unsafe { TerminateProcess(process.raw(), 1) };
        if ok == 0 {
            if !process_is_running(process.raw()) {
                return Ok(());
            }
            return Err(format!(
                "could not terminate the adopted child: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: waiting on a handle we own with a bounded timeout.
        let wait = unsafe { WaitForSingleObject(process.raw(), 2_000) };
        if wait == WAIT_OBJECT_0 || !process_is_running(process.raw()) {
            Ok(())
        } else {
            Err("the adopted child did not exit after termination".into())
        }
    }

    // ---- kill-on-close job object ----------------------------------------

    static MANAGED_JOB: OnceLock<usize> = OnceLock::new();

    fn managed_job() -> Option<HANDLE> {
        let stored = *MANAGED_JOB.get_or_init(|| {
            // SAFETY: null security attributes and an anonymous job name are
            // both valid; a null return is checked.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                tracing::warn!(
                    "could not create managed-child job: {}",
                    std::io::Error::last_os_error()
                );
                return 0;
            }
            // SAFETY: zeroed JOBOBJECT_EXTENDED_LIMIT_INFORMATION is the
            // documented initial state before selecting flags.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: limits is valid for its own struct size.
            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                tracing::warn!(
                    "could not configure managed-child job: {}",
                    std::io::Error::last_os_error()
                );
                // SAFETY: job is a fresh owned handle.
                unsafe {
                    CloseHandle(job);
                }
                return 0;
            }
            job as usize
        });
        (stored != 0).then_some(stored as HANDLE)
    }

    /// Assign a just-spawned child to the per-process kill-on-close job. The
    /// job handle itself lives for the whole process lifetime so closing this
    /// process (including TerminateProcess on the host) kills every member.
    pub(super) fn attach_to_managed_job(process: HANDLE) {
        let Some(job) = managed_job() else {
            return;
        };
        // SAFETY: both handles are valid; AssignProcessToJobObject only binds
        // the process and returns a BOOL.
        let ok = unsafe { AssignProcessToJobObject(job, process) };
        if ok == 0 {
            tracing::warn!(
                "could not place managed child in kill-on-close job: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    // ---- Windows orphan scan ---------------------------------------------

    struct ProcessEntry {
        pid: u32,
        parent_pid: u32,
        exe_name: String,
    }

    fn snapshot_processes() -> Vec<ProcessEntry> {
        // SAFETY: TH32CS_SNAPPROCESS with pid 0 requests a process snapshot;
        // INVALID_HANDLE_VALUE is the documented failure value.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            tracing::debug!("windows process snapshot failed");
            return Vec::new();
        }
        let snapshot = OwnedHandle(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut processes = Vec::new();
        // SAFETY: entry is initialized with its own byte size.
        let mut ok = unsafe { Process32FirstW(snapshot.raw(), &mut entry) };
        while ok != 0 {
            let length = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            processes.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                exe_name: String::from_utf16_lossy(&entry.szExeFile[..length]),
            });
            // SAFETY: entry remains valid for the next iteration.
            ok = unsafe { Process32NextW(snapshot.raw(), &mut entry) };
        }
        processes
    }

    /// Cheap pre-filter before opening a process for its command line: only
    /// an executable that can be one of the app's managed children (the
    /// harness binary itself, or a JavaScript runtime that may be running an
    /// npm shim's script) is ever queried further.
    fn executable_may_be_managed(exe_name: &str) -> bool {
        let stem = program_stem(exe_name);
        stem.eq_ignore_ascii_case("opencode")
            || stem.eq_ignore_ascii_case("dsh")
            || JS_RUNTIMES
                .iter()
                .any(|runtime| stem.eq_ignore_ascii_case(runtime))
    }

    /// Whether a candidate's parent is still a live process that existed
    /// before the child was created. Windows never reparents an orphan, so the
    /// recorded parent pid is either dead, reused by an unrelated newer
    /// process (creation time after the child), or a real live owner. Only
    /// the first two are orphans the sweep may stop.
    fn parent_is_live(processes: &[ProcessEntry], parent_pid: u32, child_start: u64) -> bool {
        if parent_pid == 0 {
            return false;
        }
        if parent_pid == std::process::id() {
            return true;
        }
        if !processes.iter().any(|entry| entry.pid == parent_pid) {
            return false;
        }
        let Some(parent) = OwnedHandle::open_process(parent_pid, PROCESS_QUERY) else {
            return false;
        };
        let Some(parent_start) = creation_time(parent.raw()) else {
            return false;
        };
        parent_start <= child_start && process_is_running(parent.raw())
    }

    /// `only` narrows the scan to an explicit pid allowlist. Production passes
    /// None (the full same-user exact-shape scan); the Windows process tests
    /// pass only their own fixture pids so `cargo test` can never inspect or
    /// terminate an unrelated orphaned `opencode`/`dsh` on a developer machine.
    fn report_orphans_scoped(only: Option<&[u32]>) -> Vec<(u32, HarnessId)> {
        let processes = snapshot_processes();
        let current = std::process::id();
        let mut found = Vec::new();
        for entry in &processes {
            if entry.pid == 0 || entry.pid == current || !executable_may_be_managed(&entry.exe_name)
            {
                continue;
            }
            if only.is_some_and(|only| !only.contains(&entry.pid)) {
                continue;
            }
            let Some(process) = OwnedHandle::open_process(entry.pid, PROCESS_QUERY) else {
                continue;
            };
            let Some(identity) = capture_from_handle(entry.pid, process.raw()) else {
                continue;
            };
            if !owned_by_current_user(process.raw()) {
                continue;
            }
            let Some((harness, _)) = managed_child_command(&identity) else {
                continue;
            };
            if parent_is_live(&processes, entry.parent_pid, identity.start_time) {
                continue;
            }
            found.push((entry.pid, harness));
        }
        found.sort_by_key(|(pid, _)| *pid);
        found
    }

    pub(super) fn report_orphans() -> Vec<(u32, HarnessId)> {
        report_orphans_scoped(None)
    }

    #[cfg(test)]
    pub(super) fn report_orphans_for_tests(only: &[u32]) -> Vec<(u32, HarnessId)> {
        report_orphans_scoped(Some(only))
    }

    fn reap_orphans_scoped(protected: &[ManagedChildIdentity], only: Option<&[u32]>) {
        let processes = snapshot_processes();
        let current = std::process::id();
        let mut stopped = 0usize;
        for entry in &processes {
            let pid = entry.pid;
            if pid == 0 || pid == current || !executable_may_be_managed(&entry.exe_name) {
                continue;
            }
            if only.is_some_and(|only| !only.contains(&pid)) {
                continue;
            }
            if protected
                .iter()
                .any(|identity| identity.pid == pid && identity_is_current(identity))
            {
                tracing::debug!("kept adopted managed child pid {pid} out of the stale sweep");
                continue;
            }
            // Open with the rights needed to terminate first: the handle pins
            // the process object for the whole verification + signal, so a
            // reused pid after the check can never be the one terminated.
            let Some(process) = OwnedHandle::open_process(pid, PROCESS_QUERY_AND_TERMINATE) else {
                continue;
            };
            let Some(identity) = capture_from_handle(pid, process.raw()) else {
                continue;
            };
            if !owned_by_current_user(process.raw()) {
                continue;
            }
            let Some((harness, port)) = managed_child_command(&identity) else {
                continue;
            };
            if parent_is_live(&processes, entry.parent_pid, identity.start_time) {
                continue;
            }
            if !process_is_running(process.raw()) {
                continue;
            }
            // SAFETY: the pinned handle was verified to be a same-user orphan
            // with an exact managed shape and has PROCESS_TERMINATE access.
            let ok = unsafe { TerminateProcess(process.raw(), 1) };
            if ok == 0 {
                tracing::warn!(
                    "could not stop stale {harness} child (pid {pid}): {}",
                    std::io::Error::last_os_error()
                );
                continue;
            }
            // SAFETY: bounded wait on an owned handle.
            let wait = unsafe { WaitForSingleObject(process.raw(), 2_000) };
            if wait == WAIT_OBJECT_0 || !process_is_running(process.raw()) {
                stopped += 1;
                tracing::info!("stopped stale {harness} child (pid {pid}, port {port})");
            } else {
                tracing::warn!("stale {harness} child (pid {pid}) did not exit after termination");
            }
        }
        if stopped > 0 {
            tracing::info!(
                "stopped {stopped} stale managed harness child(ren) from a previous run"
            );
        }
    }

    pub(super) fn reap_orphans_except(protected: &[ManagedChildIdentity]) {
        reap_orphans_scoped(protected, None);
    }

    #[cfg(test)]
    pub(super) fn reap_orphans_for_tests(protected: &[ManagedChildIdentity], only: &[u32]) {
        reap_orphans_scoped(protected, Some(only));
    }

    #[cfg(test)]
    mod unit_tests {
        use super::*;

        #[test]
        fn current_process_is_live_and_owned_by_this_user() {
            // The pseudo-handle has full access; a real pid-based query handle
            // must request SYNCHRONIZE so WaitForSingleObject can observe it.
            // A query-only handle still works through the GetExitCodeProcess
            // fallback instead of reading a live process as exited.
            // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
            let current = unsafe { GetCurrentProcess() };
            assert!(
                process_is_running(current),
                "this process must read as running"
            );
            assert!(owned_by_current_user(current));
            let self_pid = std::process::id();
            let opened = OwnedHandle::open_process(self_pid, PROCESS_QUERY)
                .expect("opening this process with query|synchronize");
            assert!(
                process_is_running(opened.raw()),
                "a live process opened with SYNCHRONIZE must read as running"
            );
            assert!(owned_by_current_user(opened.raw()));
            let query_only = OwnedHandle::open_process(self_pid, PROCESS_QUERY_LIMITED_INFORMATION)
                .expect("opening this process query-only");
            assert!(
                process_is_running(query_only.raw()),
                "the exit-code fallback must still report a live process"
            );
            let current_sid = token_user_sid(current).expect("current token SID");
            let opened_sid = token_user_sid(opened.raw()).expect("opened token SID");
            assert_eq!(current_sid, opened_sid, "same process, same user SID");
            assert!(current_sid.len() >= 8, "a SID has a header and authorities");

            // The command-line reader returns this process's own real command
            // line and the OS argv splitter yields at least the executable.
            let line = command_line(opened.raw()).expect("own command line is readable");
            assert!(!line.is_empty());
            let argv = split_command_line(&line).expect("own command line splits");
            assert!(!argv.is_empty());
            assert!(
                argv[0].to_ascii_lowercase().contains("warp_agent_core"),
                "argv[0] should be this test executable, got {:?}",
                argv[0]
            );
            // A process whose command line is not an exact managed launch
            // shape is not captured as a managed child, even though it is live.
            assert_eq!(
                capture_from_handle(self_pid, opened.raw()),
                None,
                "the test harness itself is not a managed harness shape"
            );
        }
    }
}

// ---- stale managed children ----------------------------------------------

/// A managed harness child recognized from its command line.
///
/// The two shapes are the launch argv the harness descriptors build:
/// `dsh web --no-open --host 127.0.0.1 --port <n>` and
/// `opencode serve --hostname 127.0.0.1 --port <n>`.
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
const DSH_WEB_ARGS: &[&str] = &["web", "--no-open", "--host", "127.0.0.1", "--port"];
const OPENCODE_SERVE_ARGS: &[&str] = &["serve", "--hostname", "127.0.0.1", "--port"];

/// JavaScript runtimes an npm/bun bin shim uses to exec the harness script.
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
    managed_child_from_argv(&argv)
}

/// The same exact-shape decision over an already-split argv. Windows reads the
/// command line through `NtQueryInformationProcess` and splits it into argv,
/// so both platforms share this one matcher.
fn managed_child_from_argv(argv: &[&str]) -> Option<ManagedChild> {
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
fn program_stem(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
}

/// A port argument exactly as the launch args write it: canonical decimal and
/// nonzero (the app always picks a real free port).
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
#[cfg(all(not(unix), not(windows)))]
pub fn report_stale_children() -> Vec<(u32, HarnessId)> {
    Vec::new()
}

/// Read-only report of same-user managed children whose parent is gone (or
/// whose parent pid was reused by a newer unrelated process). Never signals or
/// reaps anything.
#[cfg(windows)]
pub fn report_stale_children() -> Vec<(u32, HarnessId)> {
    windows_process::report_orphans()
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

/// Platforms with neither `/proc` nor the Win32 process APIs have no sweep.
#[cfg(all(not(unix), not(windows)))]
pub fn reap_stale_children() {}

#[cfg(all(not(unix), not(windows)))]
pub fn reap_stale_children_except(_protected: &[ManagedChildIdentity]) {}

/// Windows orphan sweep: same user, exact managed argv shape, and a parent
/// that is no longer a live older process. Adopted identities that still
/// verify are skipped; every other candidate is terminated through a pinned,
/// re-verified handle.
#[cfg(windows)]
pub fn reap_stale_children() {
    reap_stale_children_except(&[]);
}

#[cfg(windows)]
pub fn reap_stale_children_except(protected: &[ManagedChildIdentity]) {
    windows_process::reap_orphans_except(protected);
}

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

/// What one `/global/health` probe says about a managed server.
///
/// The company opencode build can send the browser through an interactive
/// authentication page before it serves requests; while that is pending the
/// health route is not a JSON health document (401/403, a redirect to the
/// login page, or an HTML login page). Keeping this a named outcome lets the
/// readiness loop wait for the human instead of treating the server as dead,
/// and lets the adapter report `auth-required` instead of a generic failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HealthProbe {
    Ready,
    AuthRequired(String),
    Unavailable,
}

/// A no-redirect probe client: the login redirect itself is the evidence, so
/// following it would hide the difference between the health document and an
/// HTML login page.
fn health_http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    })
}

/// Best-effort signal that a line announces an interactive login: the
/// company opencode build may print or open an authentication URL before it
/// serves health. Only used to extend the wait for a still-alive child, never
/// to change a healthy result.
pub(crate) fn looks_like_login(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "login",
        "log in",
        "sign in",
        "signin",
        "authenticate",
        "authentication",
        "oauth",
        "authorize",
        "authorization",
        "not authenticated",
        "unauthorized",
        "auth-required",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// One low-cost `/global/health` probe, distinguishing a healthy JSON health
/// document from an interactive login gate. Never panics or creates a child.
pub(crate) async fn probe_health(base_url: &str) -> HealthProbe {
    let response = match health_http_client()
        .get(format!("{base_url}/global/health"))
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return HealthProbe::Unavailable,
    };
    let status = response.status();
    if status.is_success() {
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("json") || content_type.is_empty() {
            return HealthProbe::Ready;
        }
        let body = response.text().await.unwrap_or_default();
        if content_type.contains("html")
            || body.to_ascii_lowercase().contains("<html")
            || looks_like_login(&body)
        {
            return HealthProbe::AuthRequired(
                "opencode redirected the health probe to an authentication page; finish the login page in the browser".into(),
            );
        }
        return HealthProbe::Ready;
    }
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return HealthProbe::AuthRequired(format!(
            "opencode asked for authentication (HTTP {}) before serving requests; finish the login page in the browser",
            status.as_u16()
        ));
    }
    if status.is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if looks_like_login(location) || location.to_ascii_lowercase().contains("/auth") {
            return HealthProbe::AuthRequired(
                "opencode redirected the health probe to its authentication page; finish the login page in the browser".into(),
            );
        }
    }
    HealthProbe::Unavailable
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
    /// The `/event` SSE connection: long-lived, with bounded TCP connect and
    /// bounded header/idle-read liveness windows instead of a total timeout.
    stream_http: reqwest::Client,
    /// Short REST calls: bounded end to end so a wedged server cannot leave a
    /// tile loading forever (audit B11). Long POSTs override this with
    /// their own explicit timeout.
    rest: reqwest::Client,
    pub base_url: String,
    sse_idle_timeout: Duration,
    sse_header_timeout: Duration,
}

/// Header deadline for the `/event` SSE attach itself. opencode v1 resolves
/// `InstanceStore.load` (plugin/LSP/snapshot bootstrap) before writing SSE
/// headers, so slow Windows instance bootstraps can legitimately take well
/// over 15 s. The window is generous and Stop/shutdown cancels the wait at once.
const SSE_HEADER_TIMEOUT: Duration = Duration::from_secs(120);

/// Byte-level idle timeout on an attached `/event` stream. opencode emits
/// periodic `server.heartbeat` frames (10 s tick), so 90 s of complete silence
/// means a half-open connection that must drop back into the pump's reconnect ladder.
const SSE_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// How one `/event` call ended without an unrecoverable transport error.
/// Separating pre-attach header timeouts and clean server EOF from mid-stream
/// drops lets the pump avoid treating an instance bootstrap as a dead stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventStreamExit {
    /// Caller sent the stop signal; do not reconnect.
    Stopped,
    /// Server closed the stream cleanly (for example on instance reload).
    EndedCleanly,
    /// Response headers did not arrive within `header_timeout` before attach.
    HeaderTimeout,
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
            sse_idle_timeout: SSE_READ_IDLE_TIMEOUT,
            sse_header_timeout: SSE_HEADER_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_sse_timeouts(mut self, idle: Duration, header: Duration) -> Self {
        self.sse_idle_timeout = idle;
        self.sse_header_timeout = header;
        self
    }

    /// One low-cost `/global/health` probe, used by the harness adapter's
    /// health poll and its reconnect gate.
    pub async fn healthy(&self) -> bool {
        matches!(self.health_probe().await, HealthProbe::Ready)
    }

    /// The named form of [`Self::healthy`]: healthy, waiting for an
    /// interactive login, or unreachable.
    pub(crate) async fn health_probe(&self) -> HealthProbe {
        probe_health(&self.base_url).await
    }

    /// Create a server session. `title` rides only when the caller has a real
    /// title: the draft placeholder is left out so opencode can auto-title the
    /// chat after its first prompt.
    pub async fn create_session(&self, title: Option<&str>) -> Result<SessionInfo> {
        self.create_session_within(title, Duration::from_secs(60))
            .await
    }

    pub async fn create_session_within(
        &self,
        title: Option<&str>,
        timeout: Duration,
    ) -> Result<SessionInfo> {
        let mut body = json!({});
        if let Some(title) = title {
            body["title"] = json!(title);
        }
        let resp = self
            .rest
            .post(format!("{}/session", self.base_url))
            .json(&body)
            .timeout(timeout)
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(read_session(&value))
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.list_sessions_within(Duration::from_secs(60)).await
    }

    /// Session list with an explicit end-to-end deadline, for recovery and
    /// active-run probes that must never hold an adapter lock for a minute on
    /// a wedged server.
    pub async fn list_sessions_within(&self, timeout: Duration) -> Result<Vec<SessionInfo>> {
        let resp = self
            .rest
            .get(format!("{}/session", self.base_url))
            .timeout(timeout)
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value
            .as_array()
            .map(|arr| arr.iter().map(read_session).collect())
            .unwrap_or_default())
    }

    pub async fn get_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>> {
        self.get_messages_within(session_id, Duration::from_secs(60))
            .await
    }

    pub async fn get_messages_within(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Vec<StoredMessage>> {
        let resp = self
            .rest
            .get(format!("{}/session/{}/message", self.base_url, session_id))
            .timeout(timeout)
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
        self.rename_session_within(session_id, title, Duration::from_secs(60))
            .await
    }

    pub async fn rename_session_within(
        &self,
        session_id: &str,
        title: &str,
        timeout: Duration,
    ) -> Result<SessionInfo> {
        let resp = self
            .rest
            .patch(format!("{}/session/{}", self.base_url, session_id))
            .json(&json!({ "title": title }))
            .timeout(timeout)
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(read_session(&value))
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<()> {
        self.delete_session_within(session_id, Duration::from_secs(60))
            .await
    }

    pub async fn delete_session_within(&self, session_id: &str, timeout: Duration) -> Result<()> {
        let resp = self
            .rest
            .delete(format!("{}/session/{}", self.base_url, session_id))
            .timeout(timeout)
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn abort(&self, session_id: &str) -> Result<()> {
        self.abort_within(session_id, Duration::from_secs(60)).await
    }

    /// Abort a session's running turn with an explicit end-to-end deadline.
    /// The runtime bounds its interrupt too, so a wedged server must not make
    /// the adapter hold its mutex for the rest client's whole 60 s timeout.
    pub async fn abort_within(&self, session_id: &str, timeout: Duration) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/session/{}/abort", self.base_url, session_id))
            .json(&json!({}))
            .timeout(timeout)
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
        self.compact_session_within(session_id, model, Duration::from_secs(600))
            .await
    }

    pub async fn compact_session_within(
        &self,
        session_id: &str,
        model: &str,
        timeout: Duration,
    ) -> Result<()> {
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
            .timeout(timeout)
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
        self.respond_permission_within(session_id, permission_id, response, Duration::from_secs(60))
            .await
    }

    pub async fn respond_permission_within(
        &self,
        session_id: &str,
        permission_id: &str,
        response: &str,
        timeout: Duration,
    ) -> Result<()> {
        let resp = self
            .rest
            .post(format!(
                "{}/session/{}/permissions/{}",
                self.base_url, session_id, permission_id
            ))
            .json(&json!({ "response": response }))
            .timeout(timeout)
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    /// Server's pending permission asks (`GET /permission`). Non-2xx statuses
    /// (such as a 404 on older opencode builds) return `Err` so callers can
    /// fall back to their locally tracked asks instead of wiping them.
    pub async fn get_permissions_within(&self, timeout: Duration) -> Result<Vec<Value>> {
        let resp = self
            .rest
            .get(format!("{}/permission", self.base_url))
            .timeout(timeout)
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    /// The server's pending question asks. The adapter's tracked set can miss
    /// asks that arrived while its event stream was down, so a pull is
    /// authoritative when it answers.
    pub async fn get_questions(&self) -> Result<Vec<QuestionRequestInfo>> {
        self.get_questions_within(Duration::from_secs(60)).await
    }

    pub async fn get_questions_within(
        &self,
        timeout: Duration,
    ) -> Result<Vec<QuestionRequestInfo>> {
        let resp = self
            .rest
            .get(format!("{}/question", self.base_url))
            .timeout(timeout)
            .send()
            .await?;
        let value: Value = error_for_status(resp).await?.json().await?;
        Ok(value
            .as_array()
            .map(|arr| arr.iter().filter_map(read_question_request).collect())
            .unwrap_or_default())
    }

    pub async fn reply_question(&self, request_id: &str, answers: &[Vec<String>]) -> Result<()> {
        self.reply_question_within(request_id, answers, Duration::from_secs(60))
            .await
    }

    pub async fn reply_question_within(
        &self,
        request_id: &str,
        answers: &[Vec<String>],
        timeout: Duration,
    ) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/question/{}/reply", self.base_url, request_id))
            .json(&json!({ "answers": answers }))
            .timeout(timeout)
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn reject_question(&self, request_id: &str) -> Result<()> {
        self.reject_question_within(request_id, Duration::from_secs(60))
            .await
    }

    pub async fn reject_question_within(&self, request_id: &str, timeout: Duration) -> Result<()> {
        let resp = self
            .rest
            .post(format!("{}/question/{}/reject", self.base_url, request_id))
            .json(&json!({}))
            .timeout(timeout)
            .send()
            .await?;
        error_for_status(resp).await.map(|_| ())
    }

    pub async fn get_agents(&self) -> Result<Vec<AgentInfo>> {
        self.get_agents_within(Duration::from_secs(60)).await
    }

    pub async fn get_agents_within(&self, timeout: Duration) -> Result<Vec<AgentInfo>> {
        let resp = self
            .rest
            .get(format!("{}/agent", self.base_url))
            .timeout(timeout)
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
                    skill_id: None,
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
    ) -> Result<EventStreamExit> {
        self.stream_events_with_idle(
            self.sse_idle_timeout,
            self.sse_header_timeout,
            on_event,
            on_attached,
            stop,
        )
        .await
    }

    pub(crate) async fn stream_events_with_idle(
        &self,
        idle_timeout: Duration,
        header_timeout: Duration,
        on_event: impl Fn(Value),
        on_attached: impl Fn(),
        stop: async_channel::Receiver<()>,
    ) -> Result<EventStreamExit> {
        use futures_util::StreamExt as _;
        let send = self
            .stream_http
            .get(format!("{}/event", self.base_url))
            .send();
        let resp = tokio::select! {
            _ = stop.recv() => return Ok(EventStreamExit::Stopped),
            result = tokio::time::timeout(header_timeout, send) => match result {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => return Ok(EventStreamExit::HeaderTimeout),
            },
        };
        let resp = error_for_status(resp).await?;
        on_attached();
        let mut stream = resp.bytes_stream();
        let mut buffer = Vec::new();
        loop {
            tokio::select! {
                _ = stop.recv() => return Ok(EventStreamExit::Stopped),
                chunk = tokio::time::timeout(idle_timeout, stream.next()) => {
                    match chunk {
                        Ok(Some(Ok(bytes))) => buffer.extend_from_slice(&bytes),
                        Ok(Some(Err(err))) => return Err(err.into()),
                        Ok(None) => return Ok(EventStreamExit::EndedCleanly),
                        Err(_) => {
                            return Err(anyhow!(
                                "opencode event stream idle for {idle_timeout:?}"
                            ));
                        }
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
    /// (folder, branch-or-label), main excluded. `branch` is the branch
    /// checked out at `folder` when that folder sits in the main checkout;
    /// it is None for a linked worktree, a detached HEAD, or no repository.
    RepositoryProbed {
        folder: String,
        repository: Option<String>,
        branch: Option<String>,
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

    fn health_server(status: &'static str, headers: &'static str, body: &'static str) -> String {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn the_health_probe_names_a_login_page_instead_of_calling_it_healthy() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let ready = health_server(
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"healthy":true}"#,
            );
            assert_eq!(probe_health(&ready).await, HealthProbe::Ready);

            let unauthorized = health_server(
                "401 Unauthorized",
                "Content-Type: application/json\r\n",
                r#"{"error":"login required"}"#,
            );
            assert!(
                matches!(
                    probe_health(&unauthorized).await,
                    HealthProbe::AuthRequired(_)
                ),
                "401 means a human login is pending"
            );

            let redirect = health_server(
                "302 Found",
                "Location: https://login.example.test/signin\r\n",
                "",
            );
            assert!(
                matches!(probe_health(&redirect).await, HealthProbe::AuthRequired(_)),
                "a redirect to a login page is not a health document"
            );

            let login_page = health_server(
                "200 OK",
                "Content-Type: text/html\r\n",
                "<html><body>Sign in to continue</body></html>",
            );
            assert!(
                matches!(
                    probe_health(&login_page).await,
                    HealthProbe::AuthRequired(_)
                ),
                "an HTML login page on the health route is not healthy"
            );

            let missing = format!("http://127.0.0.1:{}", find_free_port().expect("port"));
            assert_eq!(probe_health(&missing).await, HealthProbe::Unavailable);
        });
    }

    #[test]
    fn login_hints_recognise_authentication_lines() {
        for line in [
            "Open http://127.0.0.1:4096/login to authenticate",
            "Please sign in through the company SSO",
            "login required: run `opencode auth login`",
            "OAuth callback listening on http://127.0.0.1:4097",
        ] {
            assert!(looks_like_login(line), "expected a login hint: {line}");
        }
        for line in [
            "listening on http://127.0.0.1:4096",
            "GET /session 200",
            "model catalog loaded",
        ] {
            assert!(!looks_like_login(line), "not a login hint: {line}");
        }
    }

    #[cfg(target_os = "linux")]
    static AUTH_NODE_SCRIPT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    #[cfg(target_os = "linux")]
    static AUTH_NODE_NEVER_SCRIPT: std::sync::OnceLock<std::path::PathBuf> =
        std::sync::OnceLock::new();

    #[cfg(target_os = "linux")]
    static AUTH_NODE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "linux")]
    fn auth_node_args(port: u16) -> Vec<String> {
        let script = AUTH_NODE_SCRIPT.get().expect("script path");
        vec![
            script.to_string_lossy().into_owned(),
            "--port".into(),
            port.to_string(),
        ]
    }

    #[cfg(target_os = "linux")]
    fn auth_node_never_args(port: u16) -> Vec<String> {
        let script = AUTH_NODE_NEVER_SCRIPT.get().expect("script path");
        vec![
            script.to_string_lossy().into_owned(),
            "--port".into(),
            port.to_string(),
        ]
    }

    /// A child whose health route answers 401 for a while and then becomes a
    /// JSON health document survives the plain readiness deadline and starts
    /// once the human "finishes the login". Without the auth grace the 100 ms
    /// normal timeout would have killed it before it could ever become ready.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_interactive_login_keeps_the_live_child_past_the_normal_deadline() {
        let _guard = AUTH_NODE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-auth-grace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-auth-fake.js");
        std::fs::write(
            &script,
            "const http=require('http'); const p=Number(process.argv[process.argv.indexOf('--port')+1]); const t0=Date.now(); http.createServer((req,res)=>{ if(req.url==='/global/health'){ if(Date.now()-t0 < 1200){ res.writeHead(401,{'content-type':'application/json'}); res.end('{\"error\":\"login required\"}'); } else { res.writeHead(200,{'content-type':'application/json'}); res.end('{}'); } } else { res.writeHead(404); res.end(); } }).listen(p,'127.0.0.1'); setInterval(()=>{},1000);\n",
        )
        .expect("script");
        let _ = AUTH_NODE_SCRIPT.set(script);
        let port = find_free_port().expect("port");
        let spec = LaunchSpec {
            args: auth_node_args,
            env: || Vec::new(),
            readiness: Readiness::HttpHealth,
            timeout: Duration::from_millis(800),
            auth_timeout: Duration::from_secs(3),
            capture_line: None,
            timeout_message: "auth fake did not start",
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let started = std::time::Instant::now();
        let mut process = runtime
            .block_on(ServerProcess::start(
                spec,
                "node",
                &root.to_string_lossy(),
                port,
                |_| {},
            ))
            .expect("the login page does not kill the child at the normal deadline");
        assert!(
            started.elapsed() >= Duration::from_millis(1000),
            "the child was waited for through the login page"
        );
        assert!(matches!(
            runtime.block_on(probe_health(&process.base_url)),
            HealthProbe::Ready
        ));
        process.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A child that never finishes its login is reported as `auth-required`
    /// (not the generic readiness timeout), so status, the GUI and the doctor
    /// can name the actionable state.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unfinished_login_surfaces_as_auth_required() {
        let _guard = AUTH_NODE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        require_node_runtime();
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-auth-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        let script = root.join("opencode-auth-never.js");
        std::fs::write(
            &script,
            "const http=require('http'); const p=Number(process.argv[process.argv.indexOf('--port')+1]); http.createServer((req,res)=>{ if(req.url==='/global/health'){ res.writeHead(401,{'content-type':'application/json'}); res.end('{\"error\":\"login required\"}'); } else { res.writeHead(404); res.end(); } }).listen(p,'127.0.0.1'); setInterval(()=>{},1000);\n",
        )
        .expect("script");
        let _ = AUTH_NODE_NEVER_SCRIPT.set(script);
        let port = find_free_port().expect("port");
        let spec = LaunchSpec {
            args: auth_node_never_args,
            env: || Vec::new(),
            readiness: Readiness::HttpHealth,
            timeout: Duration::from_millis(800),
            auth_timeout: Duration::from_millis(400),
            capture_line: None,
            timeout_message: "auth fake did not start",
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let started = std::time::Instant::now();
        let error = match runtime.block_on(ServerProcess::start(
            spec,
            "node",
            &root.to_string_lossy(),
            port,
            |_| {},
        )) {
            Ok(_) => panic!("an unfinished login never becomes ready"),
            Err(error) => error,
        };
        let text = format!("{error:#}");
        assert!(
            text.starts_with("auth-required:"),
            "named auth failure, got: {text}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(700),
            "waited for the login grace before failing"
        );
        let _ = std::fs::remove_dir_all(&root);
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
            auth_timeout: Duration::ZERO,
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
            auth_timeout: Duration::ZERO,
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

    // ---- Windows live-process probes -------------------------------------

    #[cfg(windows)]
    fn windows_probe_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-oc-win-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("windows probe dir");
        root
    }

    #[cfg(windows)]
    fn require_node_runtime_windows() -> Option<std::path::PathBuf> {
        // Resolve node.exe from PATH explicitly: the test harness inherits a
        // PATH that may carry quoted entries, and a Rust `Command::new("node")`
        // lookup is not reliable there. The returned absolute path is also
        // what the child records as its executable.
        let mut candidates: Vec<std::path::PathBuf> = std::env::var_os("PATH")
            .map(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("node.exe"))
                    .collect()
            })
            .unwrap_or_default();
        candidates.push(std::path::PathBuf::from(
            r"C:\Program Files\nodejs\node.exe",
        ));
        candidates.into_iter().find(|candidate| candidate.is_file())
    }

    /// RAII cleanup for a test scratch directory.
    #[cfg(windows)]
    struct WindowsDirGuard(std::path::PathBuf);

    #[cfg(windows)]
    impl Drop for WindowsDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// RAII cleanup for a directly spawned fixture child.
    #[cfg(windows)]
    struct WindowsChildGuard(Option<std::process::Child>);

    #[cfg(windows)]
    impl WindowsChildGuard {
        fn new(child: std::process::Child) -> Self {
            Self(Some(child))
        }

        fn id(&self) -> u32 {
            self.0.as_ref().expect("live guard child").id()
        }

        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            self.0.as_mut().expect("live guard child").try_wait()
        }

        fn wait_and_take(&mut self) -> std::process::ExitStatus {
            let mut child = self.0.take().expect("live guard child");
            child.wait().expect("child reaped")
        }

        fn kill_now(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(windows)]
    impl Drop for WindowsChildGuard {
        fn drop(&mut self) {
            self.kill_now();
        }
    }

    /// RAII cleanup for an orphan fixture we only know by its verified
    /// identity. Uses the same verified termination as adoption, so it can
    /// never touch a reused pid.
    #[cfg(windows)]
    struct WindowsIdentityGuard(Option<ManagedChildIdentity>);

    #[cfg(windows)]
    impl WindowsIdentityGuard {
        fn new(identity: ManagedChildIdentity) -> Self {
            Self(Some(identity))
        }

        fn disarm(&mut self) {
            self.0 = None;
        }
    }

    #[cfg(windows)]
    impl Drop for WindowsIdentityGuard {
        fn drop(&mut self) {
            if let Some(identity) = self.0.take()
                && managed_child_identity_is_current(&identity)
            {
                let _ = terminate_verified_managed_child(&identity);
            }
        }
    }

    #[cfg(windows)]
    fn spawn_fake_managed_node(
        node: &Path,
        root: &Path,
        script_name: &str,
        port: u16,
    ) -> std::process::Child {
        let script = root.join(script_name);
        // A sleeping fake child with the exact argv shape of a managed
        // `opencode serve` launched through the npm-style node shim.
        std::fs::write(&script, "setInterval(() => {}, 1000);\n").expect("fake script");
        let port = port.to_string();
        std::process::Command::new(node)
            .arg(&script)
            .args(["serve", "--hostname", "127.0.0.1", "--port", port.as_str()])
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("fake managed node child starts")
    }

    #[cfg(windows)]
    fn wait_windows_capture(pid: u32) -> ManagedChildIdentity {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(identity) = capture_managed_child_identity(pid) {
                return identity;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "live fake child {pid} identity was captured"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    fn wait_windows_identity_gone(identity: &ManagedChildIdentity) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if !managed_child_identity_is_current(identity) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("fake managed child {} did not exit", identity.pid);
    }

    #[cfg(windows)]
    #[test]
    fn windows_live_process_identity_is_verified_and_terminated_through_pinned_handles() {
        let Some(node) = require_node_runtime_windows() else {
            eprintln!("node runtime unavailable; skipping Windows live identity probe");
            return;
        };
        let root_path = windows_probe_root("identity");
        let _root_guard = WindowsDirGuard(root_path.clone());
        let root = root_path.as_path();
        let port = find_free_port().expect("port");
        let mut child = WindowsChildGuard::new(spawn_fake_managed_node(
            &node,
            root,
            "opencode-win-fake.js",
            port,
        ));
        let pid = child.id();
        let identity = wait_windows_capture(pid);
        let mut identity_guard = WindowsIdentityGuard::new(identity.clone());
        assert_eq!(identity.pid, pid);
        assert!(identity.start_time > 0, "creation time is captured");
        assert_eq!(
            identity.argv.len(),
            7,
            "exact argv: runtime + shim script + launch args: {:?}",
            identity.argv
        );
        assert!(
            identity.argv[0].to_ascii_lowercase().contains("node"),
            "argv[0] names the actual runtime: {:?}",
            identity.argv
        );
        assert!(
            identity
                .executable
                .as_deref()
                .is_some_and(|path| path.to_ascii_lowercase().ends_with("node.exe")),
            "executable path is captured: {:?}",
            identity.executable
        );
        assert_eq!(identity.cwd, None);
        let opencode = HarnessId::new("opencode");
        assert_eq!(
            managed_child_command(&identity),
            Some((opencode.clone(), port))
        );
        assert!(verify_managed_child_identity(&identity, &opencode, Some(&root)).is_ok());
        assert!(
            verify_managed_child_endpoint(&identity, &format!("http://127.0.0.1:{port}")).is_ok()
        );
        // Live-process checks go through query handles opened with SYNCHRONIZE;
        // a regression there would make every live identity read as exited.
        assert!(
            managed_child_identity_is_current(&identity),
            "a live child must read as current"
        );
        assert_eq!(
            capture_managed_child_identity(pid),
            Some(identity.clone()),
            "pid-based capture through a query handle matches the handle-based capture"
        );
        assert!(
            verify_managed_child_identity(&identity, &HarnessId::new("dsh"), None).is_err(),
            "wrong harness is rejected"
        );

        // A reused-pid-like impostor (wrong creation time) must never be
        // signalled, and a mismatched verification must not touch the live
        // child.
        let mut wrong_time = identity.clone();
        wrong_time.start_time = wrong_time.start_time.wrapping_add(1);
        assert!(verify_managed_child_identity(&wrong_time, &opencode, None).is_err());
        assert!(!managed_child_identity_is_current(&wrong_time));
        assert!(terminate_verified_managed_child(&wrong_time).is_err());
        assert!(
            managed_child_identity_is_current(&identity),
            "a mismatched identity never signals the live child"
        );
        let mut wrong_argv = identity.clone();
        wrong_argv.argv[1] = "C:\\other\\not-opencode.js".into();
        assert!(verify_managed_child_identity(&wrong_argv, &opencode, None).is_err());
        let mut wrong_exe = identity.clone();
        wrong_exe.executable = Some("C:\\nonexistent\\opencode.exe".into());
        assert!(verify_managed_child_identity(&wrong_exe, &opencode, None).is_err());
        let mut wrong_pid = identity.clone();
        wrong_pid.pid = u32::MAX - 1;
        assert!(verify_managed_child_identity(&wrong_pid, &opencode, None).is_err());
        assert!(terminate_verified_managed_child(&wrong_pid).is_err());

        terminate_verified_managed_child(&identity).expect("verified termination succeeds");
        wait_windows_identity_gone(&identity);
        identity_guard.disarm();
        let status = child.wait_and_take();
        assert!(!status.success(), "the verified child was terminated");
        assert!(
            terminate_verified_managed_child(&identity).is_err(),
            "a dead child's stale identity is never signalled again"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_adopted_child_stops_only_after_exact_identity_and_unrelated_is_left_alone() {
        let Some(node) = require_node_runtime_windows() else {
            eprintln!("node runtime unavailable; skipping Windows adoption probe");
            return;
        };
        let root_path = windows_probe_root("adopt");
        let _root_guard = WindowsDirGuard(root_path.clone());
        let root = root_path.as_path();
        let port = find_free_port().expect("port");
        let mut child = WindowsChildGuard::new(spawn_fake_managed_node(
            &node,
            root,
            "opencode-win-adopt.js",
            port,
        ));
        let pid = child.id();
        let identity = wait_windows_capture(pid);
        let adopted =
            ServerProcess::adopt(&format!("http://127.0.0.1:{port}"), None, identity.clone());
        let attachment = adopted.reattach().expect("adopted child keeps identity");
        assert_eq!(attachment.identity, identity);
        let mut adopted = adopted;
        adopted.stop();
        wait_windows_identity_gone(&identity);
        let _ = child.wait_and_take();

        // Same argv shape under a script path that does not carry the
        // harness name is not one of this app's managed launch shapes.
        let unrelated_port = find_free_port().expect("unrelated port");
        let mut unrelated = WindowsChildGuard::new(spawn_fake_managed_node(
            &node,
            root,
            "unrelated-helper.js",
            unrelated_port,
        ));
        let unrelated_pid = unrelated.id();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            capture_managed_child_identity(unrelated_pid),
            None,
            "a non-harness script is not a managed child"
        );
        // Scoped to this fixture pid: the test seam can never touch an
        // unrelated opencode/dsh process on the developer machine.
        windows_process::reap_orphans_for_tests(&[], &[unrelated_pid]);
        assert!(
            unrelated.try_wait().expect("probe wait").is_none(),
            "the unrelated node helper is never reaped"
        );
        unrelated.kill_now();
    }

    #[cfg(windows)]
    #[test]
    fn windows_orphan_sweep_reaps_only_verified_orphans_and_honors_protection() {
        let Some(node) = require_node_runtime_windows() else {
            eprintln!("node runtime unavailable; skipping Windows orphan-sweep probe");
            return;
        };
        let root_path = windows_probe_root("orphan");
        let _root_guard = WindowsDirGuard(root_path.clone());
        let root = root_path.as_path();
        let spawner = root.join("spawn-orphan.js");
        let child_script = root.join("opencode-win-orphan.js");
        std::fs::write(&child_script, "setInterval(() => {}, 1000);\n").expect("orphan script");
        std::fs::write(
            &spawner,
            [
                "const {spawn}=require('child_process');",
                "const fs=require('fs');",
                "const [childScript,port,out]=process.argv.slice(2);",
                "const child=spawn(process.execPath,[childScript,'serve','--hostname','127.0.0.1','--port',String(port)],{detached:true,stdio:'ignore',windowsHide:true});",
                "fs.writeFileSync(out,String(child.pid));",
                "child.unref();",
            ]
            .join("\n"),
        )
        .expect("spawner script");

        let spawn_orphan = |tag: &str| -> (u32, ManagedChildIdentity, std::path::PathBuf) {
            let port = find_free_port().expect("orphan port");
            let out = root.join(format!("orphan-{tag}.pid"));
            let status = std::process::Command::new(&node)
                .arg(&spawner)
                .args([child_script.to_string_lossy().as_ref()])
                .args([port.to_string().as_str()])
                .args([out.to_string_lossy().as_ref()])
                .status()
                .expect("spawner runs");
            assert!(status.success(), "spawner exits cleanly");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let pid = loop {
                if let Ok(text) = std::fs::read_to_string(&out)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid;
                }
                assert!(std::time::Instant::now() < deadline, "orphan pid written");
                std::thread::sleep(Duration::from_millis(20));
            };
            let identity = wait_windows_capture(pid);
            (pid, identity, out)
        };

        // A managed child whose parent is a live older process (this test
        // process) is never an orphan.
        let live_port = find_free_port().expect("live port");
        let mut live_child = WindowsChildGuard::new(spawn_fake_managed_node(
            &node,
            root,
            "opencode-win-live.js",
            live_port,
        ));
        let live_identity = wait_windows_capture(live_child.id());
        windows_process::reap_orphans_for_tests(&[], &[live_child.id()]);
        assert!(
            managed_child_identity_is_current(&live_identity),
            "a managed child with a live parent is never reaped"
        );
        terminate_verified_managed_child(&live_identity).expect("live fixture cleanup");
        let _ = live_child.wait_and_take();

        let (protected_pid, protected_identity, _) = spawn_orphan("protected");
        let mut protected_guard = WindowsIdentityGuard::new(protected_identity.clone());
        let reported = windows_process::report_orphans_for_tests(&[protected_pid]);
        assert!(
            reported
                .iter()
                .any(|(pid, harness)| *pid == protected_pid && harness.as_str() == "opencode"),
            "the orphan report names the exact-shape orphan: {reported:?}"
        );
        windows_process::reap_orphans_for_tests(
            std::slice::from_ref(&protected_identity),
            &[protected_pid],
        );
        assert!(
            managed_child_identity_is_current(&protected_identity),
            "a protected adopted identity is excluded from the sweep"
        );
        windows_process::reap_orphans_for_tests(&[], &[protected_pid]);
        wait_windows_identity_gone(&protected_identity);
        protected_guard.disarm();

        let (reaped_pid, reaped_identity, _) = spawn_orphan("reaped");
        let mut reaped_guard = WindowsIdentityGuard::new(reaped_identity.clone());
        assert_ne!(reaped_pid, protected_pid);
        assert!(
            windows_process::report_orphans_for_tests(&[reaped_pid])
                .iter()
                .any(|(pid, _)| *pid == reaped_pid)
        );
        windows_process::reap_orphans_for_tests(&[], &[reaped_pid]);
        wait_windows_identity_gone(&reaped_identity);
        reaped_guard.disarm();
    }

    struct SilentTcpServer {
        url: String,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl SilentTcpServer {
        /// Accepts connections and (optionally) writes `first_frame`, then holds
        /// every socket open without sending another byte.
        fn start(first_frame: Option<&'static str>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.set_nonblocking(true).expect("nonblocking");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut open = Vec::new();
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf);
                            if let Some(frame) = first_frame {
                                let _ = stream.write_all(frame.as_bytes());
                                let _ = stream.flush();
                            }
                            open.push(stream);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                drop(open);
            });
            Self {
                url,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for SilentTcpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn api_client_within_helpers_enforce_short_deadlines() {
        let server = SilentTcpServer::start(None);
        let client = ApiClient::new(&server.url);
        let timeout = Duration::from_millis(50);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(8), async {
                assert!(client.create_session_within(None, timeout).await.is_err());
                assert!(
                    client
                        .rename_session_within("s1", "t", timeout)
                        .await
                        .is_err()
                );
                assert!(client.delete_session_within("s1", timeout).await.is_err());
                assert!(
                    client
                        .respond_permission_within("s1", "p1", "once", timeout)
                        .await
                        .is_err()
                );
                assert!(
                    client
                        .reply_question_within("q1", &[vec!["yes".into()]], timeout)
                        .await
                        .is_err()
                );
                assert!(client.reject_question_within("q1", timeout).await.is_err());
                assert!(client.get_agents_within(timeout).await.is_err());
                assert!(client.get_permissions_within(timeout).await.is_err());
                assert!(
                    client
                        .compact_session_within("s1", "prov/model", timeout)
                        .await
                        .is_err()
                );
                assert!(client.list_sessions_within(timeout).await.is_err());
                assert!(client.get_messages_within("s1", timeout).await.is_err());
            })
            .await
            .expect("every _within helper must honor its short deadline, not the 60s default");
        });
    }

    #[test]
    fn get_permissions_within_errors_on_404_and_parses_array_on_200() {
        let client = ApiClient::new(&health_server(
            "404 Not Found",
            "Content-Type: application/json\r\n",
            "{}",
        ));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let err = client
                .get_permissions_within(Duration::from_secs(2))
                .await
                .expect_err("404 is an Err so callers keep their cache");
            assert!(
                format!("{err:#}").starts_with("404"),
                "unexpected error: {err:#}"
            );

            let ok_client = ApiClient::new(&health_server(
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"[{"id":"p1","sessionID":"s1","permission":"bash"}]"#,
            ));
            let values = ok_client
                .get_permissions_within(Duration::from_secs(2))
                .await
                .expect("200 permission array");
            assert_eq!(values.len(), 1);
            assert_eq!(values[0].get("id").and_then(Value::as_str), Some("p1"));
        });
    }

    #[test]
    fn sse_stream_idle_timeout_fails_silent_stream_after_attach() {
        let server = SilentTcpServer::start(Some(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\ndata: {\"type\":\"server.connected\"}\n\n",
        ));
        let client = ApiClient::new(&server.url);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let attached = Arc::new(AtomicBool::new(false));
            let attached_flag = Arc::clone(&attached);
            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            let sink = Arc::clone(&events);
            let (_stop_tx, stop_rx) = async_channel::bounded::<()>(1);
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client.stream_events_with_idle(
                    Duration::from_millis(80),
                    Duration::from_secs(2),
                    move |value| sink.lock().expect("events").push(value),
                    move || attached_flag.store(true, Ordering::SeqCst),
                    stop_rx,
                ),
            )
            .await
            .expect("idle stream must return before outer deadline");
            let err = result.expect_err("silent stream after attach must error on idle");
            assert!(
                format!("{err:#}").contains("idle"),
                "unexpected error: {err:#}"
            );
            assert!(started.elapsed() < Duration::from_millis(800));
            assert!(attached.load(Ordering::SeqCst), "on_attached fired first");
            assert_eq!(
                events.lock().expect("events").len(),
                1,
                "first frame delivered"
            );
        });
    }

    #[test]
    fn sse_stream_header_timeout_bounds_hung_pre_attach_server() {
        let server = SilentTcpServer::start(None);
        let client = ApiClient::new(&server.url);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let attached = Arc::new(AtomicBool::new(false));
            let attached_flag = Arc::clone(&attached);
            let (_stop_tx, stop_rx) = async_channel::bounded::<()>(1);
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client.stream_events_with_idle(
                    Duration::from_secs(5),
                    Duration::from_millis(80),
                    |_| {},
                    move || attached_flag.store(true, Ordering::SeqCst),
                    stop_rx,
                ),
            )
            .await
            .expect("header timeout must return before outer deadline");
            assert_eq!(
                result.as_ref().ok().copied(),
                Some(EventStreamExit::HeaderTimeout),
                "hung headers must report HeaderTimeout distinctly: {result:?}"
            );
            assert!(started.elapsed() < Duration::from_millis(800));
            assert!(!attached.load(Ordering::SeqCst), "never attached");
        });
    }

    #[test]
    fn sse_stream_clean_eof_reports_ended_cleanly() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let frame = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"server.connected\"}\n\n";
            stream.write_all(frame.as_bytes()).expect("write");
            stream.flush().expect("flush");
            // Drop stream socket here: clean TCP EOF after the first frame.
        });
        let client = ApiClient::new(&url);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let attached = Arc::new(AtomicBool::new(false));
            let attached_flag = Arc::clone(&attached);
            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            let sink = Arc::clone(&events);
            let (_stop_tx, stop_rx) = async_channel::bounded::<()>(1);
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client.stream_events_with_idle(
                    Duration::from_secs(5),
                    Duration::from_secs(2),
                    move |value| sink.lock().expect("events").push(value),
                    move || attached_flag.store(true, Ordering::SeqCst),
                    stop_rx,
                ),
            )
            .await
            .expect("clean EOF returns before deadline");
            assert_eq!(
                result.as_ref().ok().copied(),
                Some(EventStreamExit::EndedCleanly),
                "got {result:?}"
            );
            assert!(attached.load(Ordering::SeqCst));
            assert_eq!(events.lock().expect("events").len(), 1);
        });
        server.join().expect("server thread");
    }

    #[test]
    fn sse_stream_stop_cancels_promptly_while_idle() {
        let server = SilentTcpServer::start(Some(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\ndata: {\"type\":\"server.connected\"}\n\n",
        ));
        let client = ApiClient::new(&server.url);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = stop_tx.try_send(());
            });
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client.stream_events_with_idle(
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                    |_| {},
                    || {},
                    stop_rx,
                ),
            )
            .await
            .expect("stop must interrupt idle wait promptly");
            assert_eq!(
                result.as_ref().ok().copied(),
                Some(EventStreamExit::Stopped),
                "stop reports Stopped: {result:?}"
            );
            assert!(started.elapsed() < Duration::from_millis(800));
        });
    }
}

// The Windows mid-turn dead-child regression drives the runtime service against
// a real fake managed process. It lives in its own file because the runtime
// sources deliberately never name this child-process module.
#[cfg(all(test, windows))]
#[path = "mid_turn_probe.rs"]
mod mid_turn_probe;
