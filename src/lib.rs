//! WarpAgent — a tile-grid chat client for opencode serve, on GPUI.
//!
//! The binary is a thin launcher; this crate owns startup and the views, so
//! integration probes can open the real window (see `tests/`).

mod assets;
pub mod client;
pub mod flow;
pub mod flow_runtime;
// The UI-free cluster lives in `crates/warp-agent-core`; these re-exports keep
// the app's existing `crate::oc` / `crate::harness` / `crate::ipc` / ... paths
// working through the extraction. The legacy in-process net thread and door
// are the core's compatibility section until T22 replaces them.
#[cfg(test)]
use warp_agent_core::dsh;
pub use warp_agent_core::{harness, ipc, oc};
use warp_agent_core::{logging, paths};
pub mod notices;
mod services;
mod settings;
pub mod shortcuts;
pub mod store;
pub mod theme;
pub mod ui;

use gpui::prelude::*;
use gpui::{App, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_platform::application;
use store::Store;
use ui::window::WarpWindow;

/// Folder args from the launch command, opened once the store exists.
static LAUNCH_FOLDERS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// How long a quit waits for the net thread to report its children stopped.
/// Well under gpui's own `SHUTDOWN_TIMEOUT` (200 ms) so our wait can never be
/// the reason a quit is cut short; a normal stop answers in milliseconds,
/// because stopping an adapter only signals its child.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(150);

/// Supervises the net thread to the end of the process: a panic there is
/// logged with its message instead of vanishing in a detached thread.
/// Dropping the `JoinHandle` (the old shape) left it unsupervised.
fn supervise_net_thread(handle: std::thread::JoinHandle<()>) {
    std::thread::Builder::new()
        .name("net-supervisor".into())
        .spawn(move || {
            if handle.join().is_err() {
                tracing::error!("the net thread panicked; a later launch reaps any child it left");
            }
        })
        .ok();
}

/// Waits on the net thread's stop acknowledgement, bounded so a wedged lane
/// cannot delay the exit past the platform's own quit budget.
async fn stop_with_deadline(waited: std::sync::mpsc::Receiver<()>, timeout: std::time::Duration) {
    let started = std::time::Instant::now();
    loop {
        match waited.try_recv() {
            Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if started.elapsed() >= timeout {
                    tracing::warn!("the net thread did not confirm its stop in {timeout:?}");
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

/// The app's one startup: net thread, store, shared bootstrap, key bindings,
/// the window and its shutdown hook.
pub fn run() {
    let _log_guard = logging::initialize();
    services::install_panic_hook();

    // A previous run killed with SIGTERM/SIGKILL leaves its managed
    // `dsh web` / `opencode serve` children behind as orphans (PPID 1). Stop
    // them before this run starts its own. Only exact managed argv shapes with
    // PPID 1 are touched (see `oc::reap_stale_children`); a sweep failure is
    // logged and never blocks startup.
    oc::reap_stale_children();

    // single instance: a live door owner takes the launch folders (a bare
    // liveness probe when there are none) and this launch exits
    let folders: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-') && std::path::Path::new(arg).is_dir())
        .collect();
    if ipc::try_forward(&folders) {
        return;
    }
    let _ = LAUNCH_FOLDERS.set(folders);

    application()
        .with_assets(assets::EmbedAssets::new())
        .run(|cx: &mut App| {
            let (net_handle, net_sender, _, event_rx) = oc::spawn_net_thread();
            // warp-flow's door client is the GUI's own background worker (its
            // own OS thread and tokio runtime), not part of the agent net
            // thread. Its events have their own lane and pump below, so the
            // agent `UiEvent` type carries no Flow event at all.
            let (flow_events_tx, flow_events_rx) =
                async_channel::unbounded::<crate::flow::FlowEvent>();
            let flow_runtime = flow_runtime::FlowRuntime::spawn(flow_events_tx);
            let flow_sender = flow_runtime.sender();
            let store = Store::new(cx, net_sender, flow_sender);
            store.update(cx, |s, _| s.attach_flow_runtime(flow_runtime));

            // the shared startup: kit init, the shared text size (seeded from
            // this app's old setting) and palette, follow hooks, the first
            // kit-theme pass and reduced motion. The retheme closure re-derives
            // the font tokens first — the text size adopted inside may have
            // rescaled the type.
            let (text_size, reduce_motion) = {
                let s = store.read(cx);
                (s.settings.text_size.clone(), s.settings.reduce_motion)
            };
            warpui_kit_core::bootstrap::init(cx, text_size.as_deref(), reduce_motion, {
                let store = store.clone();
                move |cx: &mut gpui::App| {
                    // a palette switch moves both the surfaces and the accent;
                    // keep the store's accent family in step before re-mapping
                    let (accent, fonts) = store.update(cx, |s, _| {
                        s.fonts = theme::active_tokens();
                        s.accent = theme::accent_colors();
                        (s.accent, s.fonts)
                    });
                    theme::apply_kit_theme(accent, &fonts, cx);
                }
            });

            // composer key overrides: bound after gpui_kit::init (inside the
            // bootstrap) so our later bindings win the "Input" context ties
            // (up/down history, shift-tab)
            cx.bind_keys([
                gpui::KeyBinding::new("up", ui::tile::ComposerUp, Some("Input")),
                gpui::KeyBinding::new("down", ui::tile::ComposerDown, Some("Input")),
                gpui::KeyBinding::new("shift-tab", ui::tile::ComposerCycleAgent, Some("Input")),
                // slash-menu keys: the descendant predicate matches only the
                // composer frame's textarea (the frame sets "Composer", the
                // textarea is "Input" below it) — at the same depth as the
                // plain "Input" bindings above, winning as the later
                // registration, while every other input keeps the stock
                // editor up/down/enter/escape behavior
                gpui::KeyBinding::new("up", ui::tile::ComposerSlashUp, Some("Composer > Input")),
                gpui::KeyBinding::new(
                    "down",
                    ui::tile::ComposerSlashDown,
                    Some("Composer > Input"),
                ),
                gpui::KeyBinding::new(
                    "enter",
                    ui::tile::ComposerSlashEnter,
                    Some("Composer > Input"),
                ),
                gpui::KeyBinding::new(
                    "escape",
                    ui::tile::ComposerSlashEscape,
                    Some("Composer > Input"),
                ),
                // the Flow sheet's Escape: bound over the card's own context so
                // it wins the "Input" tie a focused answer field would
                // otherwise take, and closes the sheet from anywhere inside it
                gpui::KeyBinding::new("escape", ui::flow::FlowClose, Some("Flow")),
                gpui::KeyBinding::new("escape", ui::flow::FlowClose, Some("Flow > Input")),
            ]);

            // workspaces named on the launch command open right away
            if let Some(folders) = LAUNCH_FOLDERS.get() {
                let folders = folders.clone();
                let launch_store = store.downgrade();
                cx.spawn(async move |cx| {
                    let Some(store) = launch_store.upgrade() else {
                        return;
                    };
                    store.update(cx, |store, cx| {
                        for folder in &folders {
                            let _ = store.open_workspace_at(folder, cx);
                        }
                    });
                })
                .detach();
            }

            // network events → store; the timer-fallback cadence, the burst
            // cap and the gpui-rev caveat live in the pump
            warpui_kit_core::pump::spawn(cx, event_rx, {
                let store = store.downgrade();
                move |cx, event| {
                    let Some(store) = store.upgrade() else {
                        return false;
                    };
                    store.update(cx, |s, cx| s.on_net_event(event, cx));
                    true
                }
            });

            // Flow events → the Flow sheet's state; a second pump on its own
            // lane, never mixed into the agent `UiEvent` lane.
            warpui_kit_core::pump::spawn(cx, flow_events_rx, {
                let store = store.downgrade();
                move |cx, event| {
                    let Some(store) = store.upgrade() else {
                        return false;
                    };
                    store.update(cx, |s, cx| s.on_flow_event(event, cx));
                    true
                }
            });

            // count down auto-allow timers once per second
            let countdown_store = store.downgrade();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(1))
                        .await;
                    if let Some(store) = countdown_store.upgrade() {
                        store.update(cx, |s, cx| s.tick_countdowns(cx));
                    } else {
                        break;
                    }
                }
            })
            .detach();

            // system text scale (gsettings) with live updates
            services::init_font_scale(&store, cx);

            let bounds = Bounds::centered(None, size(px(1500.), px(960.)), cx);
            let window_store = store.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    // empty by default in GPUI — needed so Hyprland/launchers match
                    // StartupWMClass=warp-agent in the desktop entry
                    app_id: Some("warp-agent".into()),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("Warp Agent".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |_, cx| cx.new(|cx| WarpWindow::new(window_store, cx)),
            )
            .detach_and_log_err(cx);

            // a quit that does not go through the window must still stop the
            // long-lived children: on non-Linux builds nothing kills them with
            // this process, and another quit path would leave `opencode serve`
            // / `dsh web` running.
            //
            // The future is where the waiting happens, not the closure: gpui
            // drops the window before it polls quit handlers and gives them
            // only `SHUTDOWN_TIMEOUT` (200 ms), so the wait is bounded well
            // under that and can never hold the exit hostage. Store::shutdown
            // is idempotent, so the window path below may call it again.
            let quit_store = store.downgrade();
            cx.on_app_quit(move |cx| {
                let waited = quit_store
                    .upgrade()
                    .map(|store| store.update(cx, |s, _| s.shutdown_and_wait()));
                async move {
                    let Some(waited) = waited else { return };
                    stop_with_deadline(waited, STOP_TIMEOUT).await;
                }
            })
            .detach();

            // closing the window stops every spawned server, then quits
            let shutdown_store = store.downgrade();
            cx.on_window_closed(move |cx, _window_id| {
                if let Some(store) = shutdown_store.upgrade() {
                    store.update(cx, |s, _| s.shutdown());
                }
                cx.quit();
            })
            .detach();

            // the net thread is supervised, never dropped: a panic there is
            // logged with its message instead of vanishing inside a detached
            // thread, and the handle is joined when the app's run loop ends
            supervise_net_thread(net_handle);

            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quit's stop wait is bounded: a net thread that never acknowledges
    /// must not hold the exit, and an answered one returns at once.
    #[test]
    fn the_stop_wait_is_bounded_and_returns_on_ack() {
        let (ack, waited) = std::sync::mpsc::sync_channel(1);
        ack.send(()).expect("the ack slot");
        let started = std::time::Instant::now();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime for one future");
        runtime.block_on(stop_with_deadline(waited, STOP_TIMEOUT));
        assert!(
            started.elapsed() < STOP_TIMEOUT,
            "an ack ends the wait immediately"
        );

        // nobody ever answers: the wait still ends, at its deadline
        let (_ack, waited) = std::sync::mpsc::sync_channel::<()>(1);
        let started = std::time::Instant::now();
        runtime.block_on(stop_with_deadline(waited, STOP_TIMEOUT));
        assert!(
            started.elapsed() >= STOP_TIMEOUT,
            "an unanswered stop waits its bounded window, then gives up"
        );
    }

    /// The quit path's stop asks the store for the acknowledgement, and the
    /// store's own shutdown is what sends the per-server stops first.
    #[gpui_kit::gpui::test]
    fn shutdown_and_wait_asks_for_a_stop_and_hands_back_its_ack(cx: &mut gpui::TestAppContext) {
        let _lock = store::test_support::lock_home();
        let _home = store::test_support::HomeGuard::new();
        let (store, net) = cx.update(Store::for_probe_with_net);
        let waited = store.update(cx, |store, _| store.shutdown_and_wait());
        let command = std::iter::from_fn(|| net.try_recv().ok())
            .find(|command| matches!(command, oc::NetCommand::Shutdown { .. }))
            .expect("the quit path asks the net thread to stop");
        let oc::NetCommand::Shutdown { ack } = command else {
            unreachable!()
        };
        ack.send(()).expect("the ack is accepted");
        assert!(waited.try_recv().is_ok(), "the ack reaches the quit wait");
    }
}
