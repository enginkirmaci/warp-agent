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
        #[cfg(windows)]
        let acquired = try_lock_instance_file(&file)?;
        #[cfg(not(windows))]
        let acquired = match file.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(error)) => return Err(error),
        };
        if !acquired {
            return Ok(None);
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

/// Exclusively claim the instance lock file on Windows.
///
/// Windows byte-range locks are mandatory: locking the whole file with
/// `File::try_lock` makes a concurrent `read_lock_info_in` fail with
/// `ERROR_LOCK_VIOLATION` while the host is alive. Lock a sentinel byte far
/// past the short diagnostic text instead. Exclusion between hosts is
/// unchanged, readers can still read the pid/version line, and the kernel
/// releases the lock when the handle closes (including on process death).
#[cfg(windows)]
fn try_lock_instance_file(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut core::ffi::c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LockFileEx(
            file: *mut core::ffi::c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    // Well clear of the diagnostic text this module writes at offset 0.
    const SENTINEL_OFFSET: u32 = 1 << 20;

    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: SENTINEL_OFFSET,
        offset_high: 0,
        h_event: std::ptr::null_mut(),
    };
    // SAFETY: `file` owns a valid open handle for the duration of the call and
    // the zeroed overlapped structure stays alive across it. The file was not
    // opened with FILE_FLAG_OVERLAPPED, so the synchronous call completes
    // before returning.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as *mut core::ffi::c_void,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        Ok(false)
    } else {
        Err(error)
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
    logging::install_panic_hook();
    let reap = std::env::var_os("WARP_AGENT_DISABLE_REAP").is_none();
    let outcome = serve_at(&AppPaths::config_dir(), reap);
    if let Err(error) = &outcome {
        tracing::error!("Warp Agent host failed: {error:#}");
    }
    outcome
}

/// Run the host at an explicit agent directory. Production calls this through
/// [`serve`]; tests use scratch directories with the reaper suppressed.
fn serve_at(agent_dir: &Path, reap: bool) -> anyhow::Result<ServeOutcome> {
    let general = AppPaths::general_workspace_path();
    serve_in(agent_dir, &general, reap, || {
        RuntimeService::new(HarnessRegistry::builtin())
    })
}

/// Serve seam with an explicit General workspace directory and runtime
/// factory. Production passes the app paths and `RuntimeService::new`;
/// unit tests pass scratch paths and a scratch-path runtime so nothing under
/// the developer's home is read or created. The admission rules are
/// identical to [`serve`].
fn serve_in<F>(
    agent_dir: &Path,
    general: &Path,
    reap: bool,
    make_runtime: F,
) -> anyhow::Result<ServeOutcome>
where
    F: FnOnce() -> RuntimeService,
{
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
    if !general.is_dir()
        && let Err(error) = std::fs::create_dir_all(general)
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
        let service = make_runtime();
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

        // Permission countdowns belong to the runtime: the host owns the 1 Hz
        // auto-allow tick, and the GUI only renders and replies to asks. A
        // host without this loop leaves every armed permission card waiting
        // forever, even with auto-allow enabled.
        let auto_allow_tick = {
            let service = service.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    match service.tick_auto_allow().await {
                        Ok(_) => {}
                        Err(crate::runtime::ServiceError::Shutdown) => break,
                        Err(error) => tracing::warn!("auto-allow tick failed: {error}"),
                    }
                }
            })
        };

        let outcome = tokio::select! {
            biased;
            _ = signals.wait() => door.shutdown().await,
            result = door.wait() => result,
        };
        auto_allow_tick.abort();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;

    use crate::client::DoorClient;
    use crate::harness::HarnessRegistry;
    use crate::runtime::RuntimePaths;

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "warp-agent-host-{tag}-{}-{}",
            std::process::id(),
            SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch root");
        root
    }

    fn write_endpoint(dir: &Path, port: u16, token: &str) {
        std::fs::create_dir_all(dir).expect("endpoint dir");
        std::fs::write(dir.join("ipc.port"), format!("{port}\n")).expect("port file");
        std::fs::write(dir.join("ipc.token"), format!("{token}\n")).expect("token file");
    }

    fn dead_loopback_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral listener");
        let port = listener.local_addr().expect("ephemeral addr").port();
        drop(listener);
        port
    }

    /// A still-live foreign owner that accepts TCP connections but never
    /// answers the protocol-4 handshake. Its accepted sockets stay open until
    /// the returned stop flag is raised.
    fn start_silent_owner() -> (u16, Arc<AtomicBool>, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("silent owner listener");
        let port = listener.local_addr().expect("silent owner addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });
        (port, stop, thread)
    }

    /// A still-live old-protocol owner answering auth + ping as `version`.
    fn start_old_owner(version: u32) -> (u16, Arc<AtomicBool>, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("old owner listener");
        let port = listener.local_addr().expect("old owner addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut writer = match stream.try_clone() {
                            Ok(writer) => writer,
                            Err(_) => continue,
                        };
                        let mut reader = BufReader::new(stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() {
                            continue;
                        }
                        let _ = writeln!(writer, "{}", serde_json::json!({"ok": true}));
                        let _ = writer.flush();
                        line.clear();
                        if reader.read_line(&mut line).is_err() {
                            continue;
                        }
                        let id = serde_json::from_str::<serde_json::Value>(line.trim())
                            .ok()
                            .and_then(|frame| frame.get("id").and_then(serde_json::Value::as_u64));
                        let pong = serde_json::json!({
                            "id": id,
                            "ok": true,
                            "version": version,
                            "app": crate::protocol::APP,
                        });
                        let _ = writeln!(writer, "{pong}");
                        let _ = writer.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, thread)
    }

    fn serve_scratch(
        agent_dir: &Path,
        general: &Path,
        state_root: &Path,
    ) -> anyhow::Result<ServeOutcome> {
        let paths = RuntimePaths::under(state_root);
        serve_in(agent_dir, general, false, move || {
            RuntimeService::with_paths(HarnessRegistry::new(), paths)
        })
    }

    fn wait_ready(agent_dir: &Path) -> u16 {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let EndpointProbe::Ready { port } =
                client::probe_in(agent_dir, Duration::from_millis(150))
            {
                return port;
            }
            assert!(
                Instant::now() < deadline,
                "host did not publish a protocol-4 endpoint within the wait bound"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn stop_host(agent_dir: &Path) {
        let mut client = DoorClient::connect_in(agent_dir, Duration::from_secs(2))
            .expect("connect to the running host");
        let shutdown = client
            .shutdown(Duration::from_secs(2))
            .expect("host shutdown answered");
        assert_eq!(shutdown["shutting_down"], true);
    }

    #[test]
    fn admission_accepts_a_dead_stale_endpoint_and_refuses_a_live_unresponsive_owner() {
        let root = scratch("admission-dead");
        let agent = root.join("agent");
        // Keep our own bound port alive so the stale/foreign ports cannot alias
        // the published port this host has bound.
        let own_listener = TcpListener::bind(("127.0.0.1", 0)).expect("own bound listener");
        let bound_port = own_listener.local_addr().expect("own addr").port();

        let stale_port = dead_loopback_port();
        write_endpoint(&agent, stale_port, "stale-token");
        assert_eq!(
            admit_endpoint_publication(&agent, bound_port),
            Ok(()),
            "a dead loopback port left by a force-killed host is stale, not an owner"
        );

        let (foreign_port, stop, thread) = start_silent_owner();
        write_endpoint(&agent, foreign_port, "foreign-token");
        let error = admit_endpoint_publication(&agent, bound_port)
            .expect_err("a live unresponsive owner must block publication");
        assert!(
            error.contains("old Warp Agent window owns the door"),
            "named refusal: {error}"
        );
        assert!(
            error.contains("unknown or unresponsive owner"),
            "named unresponsive owner: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.port")).expect("foreign port remains"),
            format!("{foreign_port}\n")
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.token")).expect("foreign token remains"),
            "foreign-token\n"
        );
        stop.store(true, Ordering::SeqCst);
        thread.join().expect("silent owner thread");
        drop(own_listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn serve_replaces_stale_endpoint_after_force_kill_style_dead_port() {
        let root = scratch("stale-dead");
        let agent = root.join("agent");
        let general = root.join("general");
        let state = root.join("state");
        let stale_port = dead_loopback_port();
        write_endpoint(&agent, stale_port, "stale-token");

        assert_eq!(
            client::probe_in(&agent, PROBE_TIMEOUT),
            EndpointProbe::NotRunning,
            "a dead published port is a stale endpoint even when its connect times out"
        );

        let serve_agent = agent.clone();
        let serve_general = general.clone();
        let serve_state = state.clone();
        let host =
            std::thread::spawn(move || serve_scratch(&serve_agent, &serve_general, &serve_state));
        let port = wait_ready(&agent);
        assert_eq!(
            client::probe_in(&agent, Duration::from_secs(2)),
            EndpointProbe::Ready { port }
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.port")).expect("fresh port"),
            format!("{port}\n")
        );
        assert_ne!(
            std::fs::read_to_string(agent.join("ipc.token"))
                .expect("fresh token")
                .trim(),
            "stale-token",
            "the new host published its own token"
        );
        assert!(general.is_dir(), "the host created the General workspace");

        stop_host(&agent);
        let outcome = host
            .join()
            .expect("host thread joined")
            .expect("host served cleanly");
        assert_eq!(outcome, ServeOutcome::Started);
        assert_eq!(
            client::probe_in(&agent, Duration::from_millis(200)),
            EndpointProbe::NotRunning
        );
        assert!(!agent.join("ipc.port").exists());
        assert!(!agent.join("ipc.token").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn serve_refuses_live_unresponsive_foreign_owner_without_touching_it() {
        let root = scratch("live-unresponsive");
        let agent = root.join("agent");
        let general = root.join("general");
        let state = root.join("state");
        let (port, stop, thread) = start_silent_owner();
        write_endpoint(&agent, port, "foreign-token");

        let started = Instant::now();
        let error = serve_scratch(&agent, &general, &state)
            .expect_err("a live unresponsive owner must refuse serve");
        let text = format!("{error:#}");
        assert!(
            text.contains("old Warp Agent window owns the door"),
            "named refusal: {text}"
        );
        assert!(
            text.contains("unknown or unresponsive owner"),
            "named refusal: {text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "refusal is bounded: {:?}",
            started.elapsed()
        );
        assert!(!general.exists(), "a refused serve creates no workspace");
        assert!(
            !agent.join(INSTANCE_LOCK_FILE).exists(),
            "a refused serve never takes instance ownership"
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.port")).expect("foreign port remains"),
            format!("{port}\n"),
            "the live owner's publication was not overwritten"
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.token")).expect("foreign token remains"),
            "foreign-token\n"
        );
        assert_eq!(
            client::probe_in(&agent, Duration::from_millis(200)),
            EndpointProbe::Timeout,
            "the foreign owner is still live after the refusal"
        );
        stop.store(true, Ordering::SeqCst);
        thread.join().expect("silent owner thread");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn serve_refuses_live_old_protocol_owner_without_stealing_or_killing_it() {
        let root = scratch("live-old");
        let agent = root.join("agent");
        let general = root.join("general");
        let state = root.join("state");
        let (port, stop, thread) = start_old_owner(3);
        write_endpoint(&agent, port, "old-token");

        let error =
            serve_scratch(&agent, &general, &state).expect_err("a live v3 owner must refuse serve");
        let text = format!("{error:#}");
        assert!(
            text.contains("old Warp Agent window owns the door (protocol 3)"),
            "named old-owner refusal: {text}"
        );
        assert!(!general.exists(), "a refused serve creates no workspace");
        assert!(
            !agent.join(INSTANCE_LOCK_FILE).exists(),
            "a refused serve never takes instance ownership"
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.port")).expect("old port remains"),
            format!("{port}\n")
        );
        assert_eq!(
            std::fs::read_to_string(agent.join("ipc.token")).expect("old token remains"),
            "old-token\n"
        );
        assert_eq!(
            client::probe_in(&agent, Duration::from_secs(2)),
            EndpointProbe::OldProtocol { version: Some(3) },
            "the old owner is still live after the refusal"
        );
        stop.store(true, Ordering::SeqCst);
        thread.join().expect("old owner thread");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_serves_over_stale_endpoint_converge_on_one_host() {
        let root = scratch("concurrent-stale");
        let agent = root.join("agent");
        let general = root.join("general");
        let stale_port = dead_loopback_port();
        write_endpoint(&agent, stale_port, "stale-token");

        let (tx, rx) = mpsc::channel::<Result<ServeOutcome, String>>();
        let mut handles = Vec::new();
        for index in 0..2 {
            let agent = agent.clone();
            let general = general.clone();
            let state = root.join(format!("state-{index}"));
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                let outcome =
                    serve_scratch(&agent, &general, &state).map_err(|error| format!("{error:#}"));
                let _ = tx.send(outcome);
            }));
        }
        drop(tx);

        let first = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("one of the concurrent serves converges while the other hosts");
        match first {
            Ok(ServeOutcome::AlreadyRunning) => {}
            other => panic!("losing concurrent serve must join the one host, got {other:?}"),
        }
        let port = wait_ready(&agent);
        assert_eq!(
            client::probe_in(&agent, Duration::from_secs(2)),
            EndpointProbe::Ready { port }
        );
        assert_ne!(
            std::fs::read_to_string(agent.join("ipc.token"))
                .expect("fresh token")
                .trim(),
            "stale-token"
        );
        stop_host(&agent);

        let second = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the owning host exits after shutdown");
        assert_eq!(
            second,
            Ok(ServeOutcome::Started),
            "the other concurrent serve is the one started host"
        );
        for handle in handles {
            handle.join().expect("serve thread joined");
        }
        assert_eq!(
            client::probe_in(&agent, Duration::from_millis(200)),
            EndpointProbe::NotRunning
        );
        assert!(!agent.join("ipc.port").exists());
        assert!(!agent.join("ipc.token").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
