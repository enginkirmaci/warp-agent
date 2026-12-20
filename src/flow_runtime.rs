//! The GUI's own background runtime for warp-flow's door client.
//!
//! `crate::flow` speaks warp-flow's door and nothing else; the agent net thread
//! in `crate::oc` must not own or depend on warp-flow. This module is the seam:
//! a dedicated OS thread with its own tokio runtime runs the Flow client, owns
//! its command lane, and reports every [`FlowEvent`] on the app's own Flow
//! event lane (a second `warpui_kit_core::pump` beside the agent `UiEvent`
//! pump). The app starts it in `run()` and stops it through `Store::shutdown`;
//! the Flow sheet and the door protocol are unchanged.

use std::path::PathBuf;

use crate::flow::{self, FlowCommand, FlowEvent, FlowSender, Timing};

/// The GUI's Flow client: commands in, events out into the Flow event lane.
///
/// Dropping the runtime (or calling [`Self::stop`]) stops the client on its
/// background thread; the store's [`FlowSender`] clone cannot keep the driver
/// alive, because the runtime's thread cancels it through its own stop lane.
pub struct FlowRuntime {
    commands: FlowSender,
    stop: async_channel::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FlowRuntime {
    /// Start the app's Flow client on its own thread, reporting into `events`.
    pub fn spawn(events: async_channel::Sender<FlowEvent>) -> Self {
        Self::spawn_with(flow::endpoint_dir(), events, Timing::default())
    }

    /// [`Self::spawn`] with an explicit endpoint and clocks: the seam probes
    /// drive so a poll or a reconnect does not cost real seconds.
    #[doc(hidden)]
    pub fn spawn_with(
        endpoint: PathBuf,
        events: async_channel::Sender<FlowEvent>,
        timing: Timing,
    ) -> Self {
        let (command_tx, command_rx) = async_channel::unbounded::<FlowCommand>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let handle = std::thread::Builder::new()
            .name("flow".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                runtime.block_on(flow_main(endpoint, events, command_rx, stop_rx, timing));
            })
            .expect("flow thread");
        Self {
            commands: FlowSender(command_tx),
            stop: stop_tx,
            handle: Some(handle),
        }
    }

    /// The UI's end of the client, cloned into the store.
    pub fn sender(&self) -> FlowSender {
        self.commands.clone()
    }

    /// Stop the client without blocking the UI thread. Closing the stop lane
    /// wakes the driver's select and cancels its sockets; the thread owns no
    /// child processes, so the handle is detached rather than joined here.
    pub fn stop(&mut self) {
        self.stop.close();
        self.handle = None;
    }
}

impl Drop for FlowRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The Flow client's task on the GUI-owned runtime: forward its events onto the
/// Flow event lane until the client exits or the GUI stops the runtime.
async fn flow_main(
    endpoint: PathBuf,
    events: async_channel::Sender<FlowEvent>,
    commands: async_channel::Receiver<FlowCommand>,
    stop: async_channel::Receiver<()>,
    timing: Timing,
) {
    let (flow_events_tx, flow_events_rx) = async_channel::unbounded::<FlowEvent>();
    let drive = tokio::spawn(flow::drive_with(endpoint, flow_events_tx, commands, timing));
    let forward = async move {
        while let Ok(event) = flow_events_rx.recv().await {
            if events.send(event).await.is_err() {
                break;
            }
        }
    };
    tokio::pin!(forward);
    tokio::select! {
        _ = &mut forward => {}
        _ = stop.recv() => {}
    }
    drive.abort();
    let _ = drive.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// `Store::shutdown` is one of the app's quit paths; it must stop the
    /// GUI-owned Flow runtime it was handed, not leave its thread behind.
    #[gpui_kit::gpui::test]
    fn store_shutdown_stops_its_attached_flow_runtime(cx: &mut gpui::TestAppContext) {
        let _lock = crate::store::test_support::lock_home();
        let _home = crate::store::test_support::HomeGuard::new();
        let store = cx.update(crate::store::Store::for_probe);
        let (events_tx, events_rx) = async_channel::unbounded::<FlowEvent>();
        let missing = std::env::temp_dir().join(format!(
            "warp-agent-flow-runtime-shutdown-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let runtime = FlowRuntime::spawn_with(
            missing,
            events_tx,
            Timing {
                poll: Duration::from_millis(50),
                retry: Duration::from_millis(50),
                call: Duration::from_millis(200),
            },
        );
        store.update(cx, |store, _| store.attach_flow_runtime(runtime));
        store.update(cx, |store, _| store.shutdown());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !events_rx.is_closed() {
            assert!(
                Instant::now() < deadline,
                "Store::shutdown stops its attached Flow runtime"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Shutdown is idempotent: the runtime was already taken and stopped.
        store.update(cx, |store, _| store.shutdown());
    }
}
