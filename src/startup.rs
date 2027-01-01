//! GUI startup: ensure the protocol-4 runtime through the shared companion
//! resolver, attach this window, or act as the second-launch client.
//!
//! All network/process waits happen before the GPUI application starts (or on
//! the client adapter's own thread for later events); no in-process harness,
//! door listener or stale-child reaper is involved and there is no
//! PATH/neighbour fallback for the companion.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_channel::Receiver;
use gpui::prelude::*;
use warp_agent_core::paths::AppPaths;
use warpui_kit_platform::agent::{self, AgentError};

use crate::client::{ClientEvent, ClientRuntime, ClientSender, ClientState, Timing};

/// How long the GUI waits for the headless host to start and attach on a cold
/// (possibly slow Windows) machine. The shared kit helper's 15 s default is
/// sized for a warm launch; the host publishes its endpoint only after
/// adoption/recovery, and a recovered opencode v1 turn may cold-start its
/// managed child (60 s readiness on Windows). A 30 s deadline failed the GUI
/// while the host was still legitimately recovering, so the whole start
/// (ensure + handshake + attach) shares this longer deadline instead.
const GUI_START_DEADLINE: Duration = Duration::from_secs(120);

/// Clear named startup failure. Missing companion and an old/unknown owner are
/// intentionally distinct and never fall back to an in-process runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupError {
    MissingCompanion,
    SpawnFailed { path: String, message: String },
    OldOwner { version: Option<u32> },
    AuthRefused,
    Timeout { waited: Duration },
    AttachRefused(String),
    Shutdown,
    Client(String),
}

impl StartupError {
    pub fn name(&self) -> &'static str {
        match self {
            Self::MissingCompanion => "missing-companion",
            Self::SpawnFailed { .. } => "spawn-failed",
            Self::OldOwner { .. } => "old-owner",
            Self::AuthRefused => "auth-refused",
            Self::Timeout { .. } => "timeout",
            Self::AttachRefused(_) => "attach-refused",
            Self::Shutdown => "shutdown",
            Self::Client(_) => "client-error",
        }
    }
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCompanion => formatter.write_str(
                "warp-agent-cli is missing beside the registered warp-agent executable; reinstall the suite",
            ),
            Self::SpawnFailed { path, message } => {
                write!(formatter, "could not start {path}: {message}")
            }
            Self::OldOwner {
                version: Some(version),
            } => write!(
                formatter,
                "an old Warp Agent window owns the door (protocol {version}); close/update it"
            ),
            Self::OldOwner { version: None } => formatter
                .write_str("an old or unknown process owns the Warp Agent door; close/update it"),
            Self::AuthRefused => {
                formatter.write_str("the Warp Agent door refused the endpoint token")
            }
            Self::Timeout { waited } => write!(
                formatter,
                "no protocol-4 Warp Agent door answered within {:.1} s",
                waited.as_secs_f64()
            ),
            Self::AttachRefused(reason) => {
                write!(formatter, "Warp Agent attachment was refused: {reason}")
            }
            Self::Shutdown => formatter.write_str("the Warp Agent host shut down during startup"),
            Self::Client(detail) => write!(formatter, "Warp Agent startup failed: {detail}"),
        }
    }
}

impl std::error::Error for StartupError {}

impl From<AgentError> for StartupError {
    fn from(error: AgentError) -> Self {
        match error {
            AgentError::MissingCompanion => Self::MissingCompanion,
            AgentError::SpawnFailed { path, message } => Self::SpawnFailed {
                path: path.display().to_string(),
                message,
            },
            AgentError::OldDoor { version } => Self::OldOwner { version },
            AgentError::AuthRefused => Self::AuthRefused,
            AgentError::Timeout { waited } => Self::Timeout { waited },
            AgentError::Aborted => Self::Client("the companion start was aborted".into()),
        }
    }
}

/// An attached GUI's live client pieces, ready to hand to the Store.
pub struct AttachedGui {
    pub runtime: ClientRuntime,
    pub sender: ClientSender,
    pub events: Receiver<ClientEvent>,
}

/// Result of GUI startup.
pub enum StartupOutcome {
    /// This process owns the exclusive GUI attachment and should open its window.
    Attached(AttachedGui),
    /// Another GUI is already attached. It was focused (and any launch folders
    /// were forwarded as `open-workspace`); this process must exit without
    /// opening a second window.
    SecondInstance { forwarded: usize },
}

/// Production launch: ensure the registered companion/headless host at the
/// default app endpoint, then attach or forward as the second instance.
pub fn prepare(folders: &[String]) -> Result<StartupOutcome, StartupError> {
    prepare_in(
        &AppPaths::config_dir(),
        &warpui_kit_platform::registry::file(),
        folders,
        GUI_START_DEADLINE,
    )
}

/// Test seam for [`prepare`]: explicit endpoint directory, registry file and
/// deadline, using the shared kit helper's exact companion resolution rule.
pub fn prepare_in(
    agent_dir: &Path,
    registry_file: &Path,
    folders: &[String],
    deadline: Duration,
) -> Result<StartupOutcome, StartupError> {
    let started = Instant::now();
    let ensure_deadline = deadline.max(Duration::from_millis(1));
    agent::ensure_started_within(agent_dir, registry_file, ensure_deadline)?;

    loop {
        if started.elapsed() >= deadline {
            return Err(StartupError::Timeout {
                waited: started.elapsed(),
            });
        }
        let remaining = deadline.saturating_sub(started.elapsed());
        let (events_tx, events_rx) = async_channel::unbounded::<ClientEvent>();
        let runtime =
            ClientRuntime::spawn_with(agent_dir.to_path_buf(), events_tx, Timing::default());
        let sender = runtime.sender();
        let until = Instant::now() + remaining.max(Duration::from_millis(1));
        match wait_for_attach(&events_rx, until, started) {
            AttachWait::Attached => {
                return Ok(StartupOutcome::Attached(AttachedGui {
                    runtime,
                    sender,
                    events: events_rx,
                }));
            }
            AttachWait::AlreadyAttached => {
                drop(runtime);
                match forward_second_instance(agent_dir, folders, deadline)? {
                    ForwardOutcome::Forwarded(forwarded) => {
                        return Ok(StartupOutcome::SecondInstance { forwarded });
                    }
                    // The old GUI detached in the race: our forwarding
                    // connection attached as the new GUI. Drop it and retry
                    // normal startup rather than forwarding over it.
                    ForwardOutcome::Attached => continue,
                }
            }
            AttachWait::Error(error) => {
                drop(runtime);
                return Err(error);
            }
        }
    }
}

enum AttachWait {
    Attached,
    AlreadyAttached,
    Error(StartupError),
}

fn wait_for_attach(events: &Receiver<ClientEvent>, until: Instant, started: Instant) -> AttachWait {
    loop {
        while let Ok(event) = events.try_recv() {
            if let ClientEvent::State(state) = event {
                match state {
                    ClientState::Attached => return AttachWait::Attached,
                    ClientState::AttachRefused { .. } => return AttachWait::AlreadyAttached,
                    ClientState::OldOwner { version } => {
                        return AttachWait::Error(StartupError::OldOwner { version });
                    }
                    ClientState::AuthRefused => {
                        return AttachWait::Error(StartupError::AuthRefused);
                    }
                    ClientState::Shutdown => {
                        return AttachWait::Error(StartupError::Shutdown);
                    }
                    ClientState::Connecting
                    | ClientState::Disconnected { .. }
                    | ClientState::Timeout => {}
                }
            }
        }
        if Instant::now() >= until {
            return AttachWait::Error(StartupError::Timeout {
                waited: started.elapsed(),
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Focus the already-attached GUI by making a `gui-attach` attempt on a
/// separate door connection (the CLI sends `focus` to the live attachment and
/// refuses this one), then forward each launch folder as `open-workspace`.
/// Never attaches, never kills the old owner and never opens a window.
/// Result of a second-launch forwarding attempt: forwarded only after an
/// explicit refusal; `Attached` means the old GUI vanished and this connection
/// owns attachment (startup retries normal attach).
pub enum ForwardOutcome {
    Forwarded(usize),
    Attached,
}

#[doc(hidden)]
pub fn forward_second_instance(
    agent_dir: &Path,
    folders: &[String],
    deadline: Duration,
) -> Result<ForwardOutcome, StartupError> {
    let timeout = deadline.max(Duration::from_millis(1));
    let mut client = warp_agent_core::client::DoorClient::connect_in(agent_dir, timeout)
        .map_err(door_client_error)?;
    // Forwarding is valid only after an explicit gui-already-attached refusal,
    // which also makes the door send focus to the live GUI. If this connection
    // actually attached (the old GUI detached in the race), never forward over
    // it: report Attached so startup retries as the normal GUI.
    match client.request("gui-attach", serde_json::json!({}), timeout) {
        Ok(_) => return Ok(ForwardOutcome::Attached),
        Err(warp_agent_core::client::DoorClientError::Door(error))
            if error.contains("gui-already-attached") => {}
        Err(error) => return Err(door_client_error(error)),
    }
    let mut forwarded = 0;
    for folder in folders {
        let _ = client
            .request(
                "open-workspace",
                serde_json::json!({"path": folder}),
                timeout,
            )
            .map_err(door_client_error)?;
        forwarded += 1;
    }
    Ok(ForwardOutcome::Forwarded(forwarded))
}

fn door_client_error(error: warp_agent_core::client::DoorClientError) -> StartupError {
    use warp_agent_core::client::DoorClientError;
    match error {
        DoorClientError::AuthRefused => StartupError::AuthRefused,
        DoorClientError::OldProtocol { version } => StartupError::OldOwner { version },
        DoorClientError::Timeout { waited } => StartupError::Timeout { waited },
        DoorClientError::Door(error) => {
            if error.contains("gui-already-attached") {
                StartupError::AttachRefused(error)
            } else {
                StartupError::Client(error)
            }
        }
        DoorClientError::NotRunning => {
            StartupError::Client("Warp Agent host is not running".into())
        }
        DoorClientError::Transport(error) => StartupError::Client(error),
    }
}

/// Whether launch folder arguments should be forwarded (pure helper for `run`).
pub fn launch_folders<I: IntoIterator<Item = String>>(args: I) -> Vec<String> {
    args.into_iter()
        .filter(|arg| !arg.starts_with('-') && Path::new(arg).is_dir())
        // a running window resolves the folder in its own directory, not here
        .map(|arg| {
            warp_agent_core::paths::absolute_folder(Path::new(&arg))
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// The endpoint directory used by production startup (for callers/tests that
/// need to probe the same location).
pub fn endpoint_dir() -> PathBuf {
    AppPaths::config_dir()
}

/// Minimal visible startup error view. Public so a headless GPUI probe can
/// open and close the same view `show_startup_error` displays.
pub struct StartupErrorView {
    pub message: String,
}

impl StartupErrorView {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl gpui::Render for StartupErrorView {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        gpui::div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_8()
            .bg(warpui_kit_core::palette::SURFACE)
            .text_color(warpui_kit_core::palette::TEXT)
            .debug_selector(|| "startup-error-view".into())
            .child("Warp Agent could not start")
            .child(self.message.clone())
    }
}

/// Register the close/quit handler used by the startup error window.
pub fn install_error_window_quit(cx: &mut gpui::App) {
    cx.on_window_closed(|cx, _window_id| cx.quit()).detach();
}

/// Visible startup failure surface. A windowed build has no stderr; a missing
/// companion, old/unknown owner, auth refusal or timeout must be readable as a
/// named error, and the app must not fall back to an embedded runtime.
pub fn show_startup_error(error: &StartupError) {
    use gpui::prelude::*;
    use gpui::{Bounds, WindowBounds, WindowOptions, px, size};
    use gpui_platform::application;

    let message = error.to_string();
    application()
        .with_assets(crate::assets::EmbedAssets::new())
        .run(move |cx: &mut gpui::App| {
            warpui_kit_core::bootstrap::init(cx, None, false, |_: &mut gpui::App| {});
            let bounds = Bounds::centered(None, size(px(560.), px(220.)), cx);
            let message = message.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    app_id: Some("warp-agent".into()),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("Warp Agent".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |_, cx| cx.new(|_| StartupErrorView::new(message.clone())),
            )
            .detach_and_log_err(cx);
            install_error_window_quit(cx);
            cx.activate(true);
        });
}
