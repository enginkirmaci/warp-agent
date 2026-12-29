//! WarpAgent — a tile-grid chat client for opencode serve, on GPUI.
//!
//! The binary is a thin launcher; this crate owns startup and the views, so
//! integration probes can open the real window (see `tests/`).

mod assets;
pub mod client;
pub mod flow;
pub mod flow_runtime;
// The UI-free cluster lives in `crates/warp-agent-core`; these re-exports keep
// the app's existing `crate::oc` / `crate::harness` paths working through the
// extraction. The GUI speaks protocol 4 to the CLI-owned runtime.
#[cfg(test)]
use warp_agent_core::dsh;
pub use warp_agent_core::{harness, oc};
use warp_agent_core::{logging, paths};
pub mod notices;
mod prompt_history;
mod services;
mod settings;
pub mod shortcuts;
pub mod startup;
pub mod store;
pub mod theme;
pub mod ui;

use gpui::prelude::*;
use gpui::{App, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_platform::application;
use store::Store;
use ui::window::WarpWindow;

/// The app's one startup: runtime attach, store, shared bootstrap, key bindings,
/// the window and its shutdown hook.
pub fn run() {
    let _log_guard = logging::initialize();
    services::install_panic_hook();

    // The GUI owns no harness, runtime loop, door listener or child-reaper.
    // Ensure the registered CLI companion and attach over protocol 4, or exit
    // as the second instance after focusing the live window/forwarding folders.
    let folders = startup::launch_folders(std::env::args().skip(1));
    let gui = match startup::prepare(&folders) {
        Ok(startup::StartupOutcome::Attached(gui)) => gui,
        Ok(startup::StartupOutcome::SecondInstance { .. }) => return,
        Err(error) => {
            // Named failure, never an embedded/in-process fallback.
            tracing::error!(error = %error, "Warp Agent startup failed");
            eprintln!("Warp Agent: {error}");
            startup::show_startup_error(&error);
            return;
        }
    };

    application()
        .with_assets(assets::EmbedAssets::new())
        .run(move |cx: &mut App| {
            let startup::AttachedGui {
                runtime: client_runtime,
                sender: client_sender,
                events: client_events_rx,
            } = gui;
            // warp-flow's door client is the GUI's own background worker (its
            // own OS thread and tokio runtime), independent of the agent
            // runtime. Its events have their own lane and pump below.
            let (flow_events_tx, flow_events_rx) =
                async_channel::unbounded::<crate::flow::FlowEvent>();
            let flow_runtime = flow_runtime::FlowRuntime::spawn(flow_events_tx);
            let flow_sender = flow_runtime.sender();
            let store = Store::new_runtime(cx, client_sender, client_runtime, flow_sender);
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

            // Workspaces named on the first launch command open right away.
            if !folders.is_empty() {
                let launch_folders = folders.clone();
                let launch_store = store.downgrade();
                cx.spawn(async move |cx| {
                    let Some(store) = launch_store.upgrade() else {
                        return;
                    };
                    store.update(cx, |store, cx| {
                        for folder in &launch_folders {
                            let _ = store.open_workspace_at(folder, cx);
                        }
                    });
                })
                .detach();
            }

            // Protocol-4 runtime events -> store. One ordered lane: state,
            // run-state/harness events, ask lifecycle, gui-call/focus.
            warpui_kit_core::pump::spawn(cx, client_events_rx, {
                let store = store.downgrade();
                move |cx, event| {
                    let Some(store) = store.upgrade() else {
                        return false;
                    };
                    store.update(cx, |s, cx| s.on_runtime_event(event, cx));
                    true
                }
            });

            // Flow events → the Flow sheet's state; a second pump on its own
            // lane, never mixed into the agent runtime event lane.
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

            // tick notices and drain runtime results once per second
            let countdown_store = store.downgrade();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(1))
                        .await;
                    if let Some(store) = countdown_store.upgrade() {
                        store.update(cx, |s, cx| s.tick(cx));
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

            // A quit detaches only: Store::shutdown stops the local client and
            // Flow worker; the CLI runtime and its work survive.
            let quit_store = store.downgrade();
            cx.on_app_quit(move |cx| {
                if let Some(store) = quit_store.upgrade() {
                    store.update(cx, |s, _| s.shutdown());
                }
                async move {}
            })
            .detach();

            // closing the window detaches the GUI client, then quits
            let shutdown_store = store.downgrade();
            cx.on_window_closed(move |cx, _window_id| {
                if let Some(store) = shutdown_store.upgrade() {
                    store.update(cx, |s, _| s.shutdown());
                }
                cx.quit();
            })
            .detach();

            cx.activate(true);
        });
}
