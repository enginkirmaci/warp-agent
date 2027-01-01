//! When a silent agent event is worth interrupting someone, and how it reaches
//! the three outlets.
//!
//! The window draws its own surfaces for an event it announces; the desktop
//! copy and the chime are the second channel, for a person who is working in
//! another window. This module owns *what an event is* — the two kinds an agent
//! chat raises while nobody is looking — and delegates the platform branch and
//! the routing gate (focus, categories, dedup) to [`crate::notices`], which
//! delegates to [`warpui_kit_platform::desktop_notify`], the same code Warp
//! Station and Warp Flow use.
//!
//! A notice is about a **change in what a chat asks of a person**, not about
//! traffic:
//!
//! - [`AlertKind::NeedsYou`] — an ask landed that blocks the agent. A
//!   permission the auto-allow countdown is about to answer is **not** an ask:
//!   the app is already responding, so the person is not being waited on.
//! - [`AlertKind::TurnFinished`] — a chat's turn reached its end and nobody
//!   stopped it. A subagent finishing is not this event (its parent chat is
//!   still working, and its row in the run tree already says so), and a
//!   background door run is not either: it has its own client watching it.
//!
//! The two filters below are why this lives beside the events instead of inline
//! in each arm: a subagent's idle and a self-answering permission would
//! otherwise turn every turn into a bell.

use super::*;
use crate::notices::AlertKind;

impl Store {
    /// The 1 Hz focus poll: keeps [`Store::window_focused`] current for the
    /// alert gate. Any open window of this app counts as focused, so a window
    /// that is merely not the frontmost one still counts as "the person is
    /// here" — matching the family gate's meaning.
    pub fn poll_window_focus(&mut self, cx: &mut Context<Self>) {
        let focused = Self::any_window_focused(cx);
        self.window_focused = Some(focused);
    }

    /// Whether any open window is the focused one.
    fn any_window_focused(cx: &mut App) -> bool {
        cx.windows().into_iter().any(|handle| {
            handle
                .update(cx, |_, window, _| window.is_window_active())
                .unwrap_or(false)
        })
    }

    /// The gate's view of the focus state, for the probes.
    #[doc(hidden)]
    pub fn window_focused_for_probe(&self) -> Option<bool> {
        self.window_focused
    }

    /// Records a focus state without a compositor, so a probe can drive both
    /// sides of the gate.
    #[doc(hidden)]
    pub fn set_window_focused_for_probe(&mut self, focused: Option<bool>) {
        self.window_focused = focused;
    }

    /// The once-per-second tick's alert work: expire the toasts past their ttl
    /// and poll the window's focus. Repaints only when a toast actually
    /// expired, so an idle window stays idle.
    pub fn tick_notices(&mut self, cx: &mut Context<Self>) {
        self.poll_window_focus(cx);
        if self.notices.tick() {
            cx.notify();
        }
    }

    /// One alert: a toast always, plus whatever the gate lets through to the
    /// desktop and the chime. `title` is the chat or workspace the event
    /// happened in; `text` is the one line under it.
    pub fn push_alert(
        &mut self,
        kind: AlertKind,
        title: impl Into<String>,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let settings = self.settings.notifications.clone();
        let plan = self
            .notices
            .push(kind, title, text, self.window_focused, &settings);
        // the desktop copy and the chime ride detached threads, so neither
        // a WinRT notifier's spin-up nor a player's spawn costs this frame
        plan.publish(&settings);
        cx.notify();
    }

    /// A turn reached its end: the chat's own finish, not a subagent's and not
    /// a background run's.
    pub(super) fn alert_turn_finished(
        &mut self,
        session_id: &str,
        stopped: bool,
        failed: bool,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        // a turn the person stopped is not news; they are the one who stopped
        // it, and `note_turn_duration` has already said so in the transcript
        if stopped {
            return;
        }
        // a subagent's turn is not its own chat: its parent is still working,
        // and the run tree's row is the surface that reports it
        if self.subagent_by_session.contains_key(session_id) {
            return;
        }
        // a background door run has its own client watching it; a toast would
        // land on the person's own tiles once the hidden tile retires
        if self
            .tile_for_session(session_id)
            .is_some_and(|tile| tile.background)
        {
            return;
        }
        // a chat nobody opened is still worth knowing about — the sidebar row
        // carries it — but the toast must name it, so fall back to the
        // session's own title and workspace
        let title = self.alert_title(session_id);
        let word = if failed {
            "failed after"
        } else {
            "finished in"
        };
        let text = format!("{word} {}", format_duration(elapsed));
        self.push_alert(AlertKind::TurnFinished, title, text, cx);
    }

    /// An ask landed that blocks the agent. `auto_answered` is true when the
    /// auto-allow countdown already owns the card: the app is responding, so
    /// the person is not being waited on and nothing is raised.
    pub(super) fn alert_needs_you(
        &mut self,
        session_id: &str,
        detail: &str,
        auto_answered: bool,
        cx: &mut Context<Self>,
    ) {
        if auto_answered {
            return;
        }
        // a subagent's ask belongs to the chat that spawned it, and that chat
        // is the one the person must open; name it, so the toast points at a
        // surface the sidebar actually lists
        let owner = self.owner_session_id(session_id);
        let title = self.alert_title(&owner);
        let detail = detail.trim();
        let text = if detail.is_empty() {
            "waiting for your answer".to_string()
        } else {
            format!("waiting: {detail}")
        };
        self.push_alert(AlertKind::NeedsYou, title, text, cx);
    }

    /// The name a toast's header carries for a chat: the chat's title, else the
    /// workspace it lives in, else the raw id.
    fn alert_title(&self, session_id: &str) -> String {
        let title = self.title_for(session_id);
        if !title.trim().is_empty() {
            return title;
        }
        let workspace = self.workspace_name_for(session_id);
        if !workspace.trim().is_empty() {
            return workspace;
        }
        session_id.to_string()
    }

    // ---- probe seams -------------------------------------------------------
    //
    // The hooks above read a live run (a turn's start, a countdown's arm, the
    // subagent tree), which a headless store has none of. These call the same
    // functions with the same arguments, so a probe proves the filter and not a
    // reimplementation of it.

    /// [`Self::alert_turn_finished`] without a live turn: the elapsed time is
    /// the probe's, the filters are the real ones.
    #[doc(hidden)]
    pub fn alert_turn_finished_for_probe(
        &mut self,
        session_id: &str,
        stopped: bool,
        cx: &mut Context<Self>,
    ) {
        self.alert_turn_finished(
            session_id,
            stopped,
            false,
            std::time::Duration::from_secs(42),
            cx,
        );
    }

    /// [`Self::alert_needs_you`] without a live ask.
    #[doc(hidden)]
    pub fn alert_needs_you_for_probe(
        &mut self,
        session_id: &str,
        detail: &str,
        auto_answered: bool,
        cx: &mut Context<Self>,
    ) {
        self.alert_needs_you(session_id, detail, auto_answered, cx);
    }
}
