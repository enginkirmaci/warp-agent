//! Headless host ownership and the foreground `serve` lifecycle.
//!
//! One Warp Agent host owns `~/.warp/agent`: an operating-system file lock on
//! `instance.lock` serializes hosts (the kernel drops it on any exit, so a
//! stale file never blocks a later start), while a live protocol-4 door makes
//! `serve` idempotent. A live old/unknown owner is never stolen: `serve` reports
//! the named old-owner error and exits 1. `start`/`stop`/`doctor` use
//! [`HostLock::acquire_in`], [`read_lock_info_in`] and the passive
//! [`crate::client::probe_in`] without starting a runtime.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::client::{self, EndpointProbe};
use crate::door::DoorServer;
use crate::harness::HarnessRegistry;
use crate::logging;
use crate::paths::AppPaths;
use crate::runtime::RuntimeService;

/// The lock file's name inside the agent data folder.
pub const INSTANCE_LOCK_FILE: &str = "instance.lock";
/// The short-lived start-flight lock name: only one `start` spawns a host.
pub const START_LOCK_FILE: &str = "start.lock";
/// Probe bound used by host admission and passive status checks.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
/// How long a concurrent `serve` waits for a lock owner to answer protocol 4.
pub const OWNER_WAIT: Duration = Duration::from_secs(8);

/// The lock file's human-readable contents (the OS lock is the real claim).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLockInfo {
    pub pid: u32,
    pub version: String,
}

/// This process's claim on the agent data folder.
pub struct HostLock {
    _file: File,
    path: PathBuf,
}

impl std::fmt::Debug for HostLock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostLock")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl HostLock {
    /// Claim `agent_dir/instance.lock`. Returns `Ok(None)` when another live
    /// process holds it. The lock file is created privately (0600 on Unix).
    pub fn acquire_in(agent_dir: &Path) -> io::Result<Option<Self>> {
        std::fs::create_dir_all(agent_dir)?;
        let path = agent_dir.join(INSTANCE_LOCK_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        file.set_len(0)?;
        writeln!(
            file,
            "pid {}\nversion {}",
            std::process::id(),
            crate::VERSION
        )?;
        let _ = file.sync_all();
        Ok(Some(Self { _file: file, path }))
    }

    pub fn acquire_default() -> io::Result<Option<Self>> {
        Self::acquire_in(&AppPaths::config_dir())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Cross-process start flight. A `start` holds this lock only while it spawns
/// `serve` and waits for protocol 4, so concurrent `start` invocations converge
/// without each spawning a second host. The kernel releases it if the starter
/// exits or crashes; the small diagnostic file is left in place.
pub struct StartFlight {
    _file: File,
    path: PathBuf,
}

impl std::fmt::Debug for StartFlight {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StartFlight")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl StartFlight {
    /// Try to become the one starter for `agent_dir`; `Ok(None)` means another
    /// start currently holds the flight.
    pub fn try_acquire_in(agent_dir: &Path) -> io::Result<Option<Self>> {
        std::fs::create_dir_all(agent_dir)?;
        let path = agent_dir.join(START_LOCK_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        file.set_len(0)?;
        writeln!(file, "pid {}", std::process::id())?;
        let _ = file.sync_all();
        Ok(Some(Self { _file: file, path }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Read the diagnostic lock file without taking the lock or creating anything.
pub fn read_lock_info_in(agent_dir: &Path) -> Option<HostLockInfo> {
    let text = std::fs::read_to_string(agent_dir.join(INSTANCE_LOCK_FILE)).ok()?;
    let mut pid = None;
    let mut version = String::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("pid ") {
            pid = value.trim().parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("version ") {
            version = value.trim().to_string();
        }
    }
    pid.map(|pid| HostLockInfo { pid, version })
}

pub fn read_lock_info_default() -> Option<HostLockInfo> {
    read_lock_info_in(&AppPaths::config_dir())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeOutcome {
    /// This process started and ran the host until clean shutdown.
    Started,
    /// A live protocol-4 host already owned the endpoint; nothing was started.
    AlreadyRunning,
    /// A termination signal arrived during startup; cleanup completed before
    /// any endpoint was published.
    Interrupted,
}

/// Run the foreground headless host until door shutdown or an OS termination
/// signal. Only `serve` initializes shared logging. A live protocol-4 owner is
/// idempotent (exit 0); an old/unknown owner is refused without stealing.
pub fn serve() -> anyhow::Result<ServeOutcome> {
    let _log_guard = logging::initialize();
    let reap = std::env::var_os("WARP_AGENT_DISABLE_REAP").is_none();
    serve_at(&AppPaths::config_dir(), reap)
}

/// Run the host at an explicit agent directory. Production calls this through
/// [`serve`]; tests use scratch directories with the reaper suppressed.
fn serve_at(agent_dir: &Path, reap: bool) -> anyhow::Result<ServeOutcome> {
    match client::probe_in(agent_dir, PROBE_TIMEOUT) {
        EndpointProbe::Ready { .. } => return Ok(ServeOutcome::AlreadyRunning),
        EndpointProbe::OldProtocol { version } => {
            anyhow::bail!(old_owner_message(version));
        }
        EndpointProbe::AuthRefused | EndpointProbe::Timeout => {
            anyhow::bail!(unknown_owner_message());
        }
        EndpointProbe::NotRunning => {}
    }

    // The runtime host owns the General workspace directory; the GUI only
    // presents it and never writes outside ui.json.
    let general = AppPaths::general_workspace_path();
    if !general.is_dir()
        && let Err(error) = std::fs::create_dir_all(&general)
    {
        anyhow::bail!("create General workspace {}: {error}", general.display());
    }
    let deadline = Instant::now() + OWNER_WAIT;
    let lock = loop {
        match HostLock::acquire_in(agent_dir)? {
            Some(lock) => break lock,
            None => {
                // Another host holds the lock. If it becomes a live protocol-4
                // owner, this serve is the idempotent second instance; an old
                // or unknown owner is still refused, never replaced.
                match client::probe_in(agent_dir, PROBE_TIMEOUT) {
                    EndpointProbe::Ready { .. } => return Ok(ServeOutcome::AlreadyRunning),
                    EndpointProbe::OldProtocol { version } => {
                        anyhow::bail!(old_owner_message(version));
                    }
                    EndpointProbe::AuthRefused | EndpointProbe::Timeout => {
                        anyhow::bail!(unknown_owner_message());
                    }
                    EndpointProbe::NotRunning => {}
                }
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "another Warp Agent host owns the instance lock but did not publish a protocol-4 door"
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };

    // Re-check after taking the lock: a foreign v3/unknown owner may have
    // appeared in the race window. Never overwrite it.
    match client::probe_in(agent_dir, PROBE_TIMEOUT) {
        EndpointProbe::Ready { .. } => return Ok(ServeOutcome::AlreadyRunning),
        EndpointProbe::OldProtocol { version } => anyhow::bail!(old_owner_message(version)),
        EndpointProbe::AuthRefused | EndpointProbe::Timeout => {
            anyhow::bail!(unknown_owner_message());
        }
        EndpointProbe::NotRunning => {}
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| anyhow::anyhow!("cannot start the host runtime: {error}"))?;
    runtime.block_on(async move {
        // Install signal watchers before creating/loading/recovering the
        // runtime service, so SIGINT/SIGTERM or a Windows console signal
        // during recovery takes the clean shutdown path instead of the default
        // disposition.
        let mut signals = ShutdownSignals::new()
            .map_err(|error| anyhow::anyhow!("cannot install host signal handlers: {error}"))?;
        let service = RuntimeService::new(HarnessRegistry::builtin());
        let startup = async {
            // Tests can suppress the process-table reaper while still exercising
            // adoption; production always adopts then sweeps exact-shape orphans.
            if reap {
                if let Err(error) = service.adopt_and_reap_managed_children().await {
                    tracing::warn!("managed-child adoption/reap failed: {error}");
                }
            } else if let Err(error) = service.adopt_managed_children().await {
                tracing::warn!("managed-child adoption failed: {error}");
            }
            if let Err(error) = service.recover().await {
                tracing::warn!("run recovery failed: {error}");
            }
        };
        tokio::select! {
            biased;
            _ = signals.wait() => {
                let _ = service.shutdown().await;
                drop(lock);
                return Ok(ServeOutcome::Interrupted);
            }
            () = startup => {}
        }

        // A foreign owner may have published while adoption/recovery ran.
        // Re-probe immediately before the door starts, never overwrite it.
        match client::probe_in(agent_dir, PROBE_TIMEOUT) {
            EndpointProbe::Ready { .. } => {
                let _ = service.shutdown().await;
                drop(lock);
                return Ok(ServeOutcome::AlreadyRunning);
            }
            EndpointProbe::OldProtocol { version } => {
                let _ = service.shutdown().await;
                drop(lock);
                anyhow::bail!(old_owner_message(version));
            }
            EndpointProbe::AuthRefused | EndpointProbe::Timeout => {
                let _ = service.shutdown().await;
                drop(lock);
                anyhow::bail!(unknown_owner_message());
            }
            EndpointProbe::NotRunning => {}
        }

        // The door repeats admission immediately before writing the endpoint
        // files, closing the remaining publish race. If start fails for any
        // reason, stop recovery-started children before returning.
        let admit_dir = agent_dir.to_path_buf();
        let started = DoorServer::start_admitted(
            service.clone(),
            agent_dir.to_path_buf(),
            move |bound_port| admit_endpoint_publication(&admit_dir, bound_port),
        )
        .await;
        let door = match started {
            Ok(door) => door,
            Err(error) => {
                let _ = service.shutdown().await;
                drop(lock);
                match client::probe_in(agent_dir, PROBE_TIMEOUT) {
                    EndpointProbe::Ready { .. } => return Ok(ServeOutcome::AlreadyRunning),
                    EndpointProbe::OldProtocol { version } => {
                        anyhow::bail!(old_owner_message(version));
                    }
                    EndpointProbe::AuthRefused | EndpointProbe::Timeout => {
                        anyhow::bail!(unknown_owner_message());
                    }
                    EndpointProbe::NotRunning => return Err(error),
                }
            }
        };

        let outcome = tokio::select! {
            biased;
            _ = signals.wait() => door.shutdown().await,
            result = door.wait() => result,
        };
        drop(door);
        let service_result = service.shutdown().await;
        drop(lock);
        outcome?;
        if let Err(error) = service_result {
            tracing::warn!("runtime shutdown after door shutdown failed: {error}");
        }
        Ok(ServeOutcome::Started)
    })
}

/// Final publish admission: only an absent endpoint (or stale files naming the
/// port this host has just bound) may be claimed. A foreign owner that
/// published after the host's previous probe is refused.
pub fn admit_endpoint_publication(agent_dir: &Path, bound_port: u16) -> Result<(), String> {
    // If the published files name the loopback port this door has already
    // bound, no other process can own that port: those files are stale. Probing
    // would connect to our own bound-but-not-yet-accepting listener and
    // misclassify it as an unresponsive foreign owner. Replace the stale files.
    if warpui_kit_platform::door::read_endpoint_in(agent_dir)
        .is_some_and(|(published_port, _token)| published_port == bound_port)
    {
        return Ok(());
    }
    match client::probe_in(agent_dir, PROBE_TIMEOUT) {
        EndpointProbe::NotRunning => Ok(()),
        EndpointProbe::Ready { port } => Err(format!(
            "another Warp Agent host published 127.0.0.1:{port} during startup"
        )),
        EndpointProbe::OldProtocol { version } => Err(old_owner_message(version)),
        EndpointProbe::AuthRefused | EndpointProbe::Timeout => Err(unknown_owner_message()),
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

fn unknown_owner_message() -> String {
    "old Warp Agent window owns the door; close/update it (unknown or unresponsive owner)".into()
}

struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_close: Option<tokio::signal::windows::CtrlClose>,
    #[cfg(windows)]
    ctrl_shutdown: Option<tokio::signal::windows::CtrlShutdown>,
}

impl ShutdownSignals {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows;
            Ok(Self {
                ctrl_c: windows::ctrl_c().ok(),
                ctrl_close: windows::ctrl_close().ok(),
                ctrl_shutdown: windows::ctrl_shutdown().ok(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {})
        }
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => {}
                _ = self.terminate.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            use std::future::pending;
            let Self {
                ctrl_c,
                ctrl_close,
                ctrl_shutdown,
            } = self;
            let ctrl_c = async {
                match ctrl_c {
                    Some(signal) => {
                        let _ = signal.recv().await;
                    }
                    None => pending::<()>().await,
                }
            };
            let ctrl_close = async {
                match ctrl_close {
                    Some(signal) => {
                        let _ = signal.recv().await;
                    }
                    None => pending::<()>().await,
                }
            };
            let ctrl_shutdown = async {
                match ctrl_shutdown {
                    Some(signal) => {
                        let _ = signal.recv().await;
                    }
                    None => pending::<()>().await,
                }
            };
            tokio::select! {
                _ = ctrl_c => {}
                _ = ctrl_close => {}
                _ = ctrl_shutdown => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
