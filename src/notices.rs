//! The one silent-agent alert service: every event worth a person's attention
//! walks in here and three outlets fan out from the same decision — the in-app
//! toast stack (rendered by the window, fed by [`Notices::push`]), the desktop
//! copy and the chime.
//!
//! The shape is warp-station's `notices`, minus its pipelines: one `push` that
//! always lands a toast and returns the notice the caller publishes (and, here,
//! the bell it rings). The rules that decide *whether* an event deserves an
//! interruption live in [`warpui_kit_platform::desktop_notify`] — the family's
//! one gate, shared with Warp Station and Warp Flow, so the three apps cannot
//! drift on "is this worth raising a bubble over" — and the player lives in
//! [`warpui_kit_platform::alert`] for the same reason.
//!
//! The events are the two an agent chat can raise without the person being at
//! the window: a turn reaching its end ([`AlertKind::TurnFinished`]) and an
//! agent stopping on an ask ([`AlertKind::NeedsYou`]).

pub use crate::settings::NotificationSettings;
use warpui_kit_platform::alert;
use warpui_kit_platform::desktop_notify::{self as desktop, Category, DesktopNotice, Severity};

/// A toast's severity: which glyph + color it shows and how long it stays up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlertKind {
    /// An agent stopped on a permission or a question and cannot move on.
    NeedsYou,
    /// An agent's turn reached its end.
    TurnFinished,
}

impl AlertKind {
    /// Errors read longer; both of these are news, and a turn that finished
    /// clears quickly so a burst cannot pile a wall of cards on screen.
    pub fn ttl(self) -> std::time::Duration {
        match self {
            AlertKind::NeedsYou => std::time::Duration::from_secs(8),
            AlertKind::TurnFinished => std::time::Duration::from_secs(4),
        }
    }

    /// The word the toast's header and the desktop summary carry.
    pub fn label(self) -> &'static str {
        match self {
            AlertKind::NeedsYou => "Needs you",
            AlertKind::TurnFinished => "Turn finished",
        }
    }

    /// The settings row that owns this kind. `NeedsYou` is the one thing that
    /// cannot advance without the person, so it reads as the louder tone.
    fn severity(self) -> Severity {
        match self {
            AlertKind::NeedsYou => Severity::Error,
            AlertKind::TurnFinished => Severity::Info,
        }
    }

    /// Both kinds are "background results" to the family gate — the person did
    /// not cause them and they arrive while they are elsewhere. Which of the
    /// two is allowed stays this app's own per-event switch, checked below.
    fn category(self) -> Category {
        Category::BackgroundResults
    }

    /// Whether this app's settings allow the kind at all.
    fn allowed(self, settings: &NotificationSettings) -> bool {
        match self {
            AlertKind::NeedsYou => settings.needs_you,
            AlertKind::TurnFinished => settings.turn_finished,
        }
    }

    /// The family's gate over this app's settings.
    fn gating(settings: &NotificationSettings) -> desktop::Gating {
        desktop::Gating {
            enabled: settings.enabled,
            only_when_unfocused: settings.only_when_unfocused,
            errors: true,
            action_confirmations: true,
            background_results: true,
        }
    }
}

/// One toast in the window's corner stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: u64,
    pub kind: AlertKind,
    /// The chat or workspace the event happened in, as the toast's header.
    pub title: String,
    /// The one line under it.
    pub text: String,
    born: std::time::Instant,
}

/// A toast burst never stacks a wall of cards on top of each other.
const TOAST_CAP: usize = 4;

/// Both outlets' shared state: the toast stack and the routing bookkeeping.
/// The store owns one instance; `push` walks every event through the gate,
/// `tick`/`dismiss`/`list` serve the window's per-second beat and renderer.
#[derive(Debug, Default)]
pub struct Notices {
    toasts: Vec<Notice>,
    next_id: u64,
    dedup: desktop::Dedup,
    /// What the last `push` decided the desktop should hear, and whether the
    /// bell rings with it. Held for the probe: the real path publishes and
    /// forgets.
    last: Option<AlertPlan>,
}

/// One event's plan, as the gate decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertPlan {
    pub kind: AlertKind,
    /// The desktop copy, when the gate let it through.
    pub desktop: Option<DesktopNotice>,
    /// Whether the chime rings. False when the gate silenced the event, when
    /// the sound switch is off and when the volume is zero — the bell shares
    /// the desktop decision, so it never arrives without its notice.
    pub sound: bool,
}

impl Notices {
    /// One event, three outlets' worth of decision.
    ///
    /// The toast always lands (that is the app's visible feedback and it
    /// expires itself); the desktop copy and the chime are what the settings
    /// decide. `focused` is the store's tick-tracked window state, `None`
    /// before the first tick reads as focused, because a launch that starts
    /// visible must not rain notifications.
    ///
    /// Returns the plan — the caller publishes it on a detached thread so this
    /// stays inline in the store's existing call sites.
    pub fn push(
        &mut self,
        kind: AlertKind,
        title: impl Into<String>,
        text: impl Into<String>,
        focused: Option<bool>,
        settings: &NotificationSettings,
    ) -> AlertPlan {
        let title = title.into();
        let text = text.into();
        // ids start at 0: the probe selectors pin `toast-0`, so keep the
        // generation contract the family's toast stack keeps
        let id = self.next_id;
        self.next_id += 1;
        self.toasts.push(Notice {
            id,
            kind,
            title: title.clone(),
            text: text.clone(),
            born: std::time::Instant::now(),
        });
        if self.toasts.len() > TOAST_CAP {
            self.toasts.remove(0);
        }

        // The one gate. A disallowed kind, a focused window, the master switch
        // and the dedup window all answer here, so the chime below can ride the
        // same answer instead of re-deriving it.
        let mirrored = kind.allowed(settings).then(|| {
            desktop::wants_desktop(
                APP_NAME,
                kind.category(),
                kind.severity(),
                // the dedup key carries the chat, so two agents finishing the
                // same second are two bubbles rather than one that names only
                // whichever landed last
                &format!("{title} — {text}"),
                focused,
                AlertKind::gating(settings),
                &mut self.dedup,
            )
        });
        let desktop = mirrored.flatten().map(|notice| DesktopNotice {
            // the summary names the event, so a daemon's history reads
            // "Warp Agent · Needs you" rather than one undifferentiated name
            summary: format!("{APP_NAME} · {}", kind.label()),
            ..notice
        });
        let plan = AlertPlan {
            kind,
            sound: desktop.is_some() && settings.sound && settings.sound_volume > 0,
            desktop,
        };
        self.last = Some(plan.clone());
        plan
    }

    /// The toast stack for the window's render pass (newest last).
    pub fn list(&self) -> &[Notice] {
        &self.toasts
    }

    /// What the most recent push decided, for the probes.
    #[doc(hidden)]
    pub fn last_plan(&self) -> Option<&AlertPlan> {
        self.last.as_ref()
    }

    /// The toast's close button; true when a toast actually left.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|notice| notice.id != id);
        self.toasts.len() != before
    }

    /// Drops toasts past their kind's ttl; true when one actually expired (an
    /// idle window stays idle — no render, no notify).
    pub fn tick(&mut self) -> bool {
        let before = self.toasts.len();
        self.toasts
            .retain(|notice| notice.born.elapsed() < notice.kind.ttl());
        self.toasts.len() != before
    }
}

impl AlertPlan {
    /// Publishes both outlets the plan carries: the desktop copy on a detached
    /// thread, the chime likewise. A probe calls [`Self::desktop`] and
    /// [`Self::sound`] instead of this, so a test run never opens a daemon's
    /// history or a speaker.
    pub fn publish(&self, settings: &NotificationSettings) {
        if let Some(notice) = self.desktop.clone() {
            publish_desktop(notice);
        }
        if self.sound {
            alert::play_detached(volume(settings));
        }
    }
}

/// The app's product name on a daemon's history line.
const APP_NAME: &str = "Warp Agent";

/// The alert's volume, clamped into the player's range.
pub fn volume(settings: &NotificationSettings) -> u8 {
    settings.sound_volume.clamp(0, i64::from(alert::VOLUME_MAX)) as u8
}

/// The detached publish: one thread per notice, so the Windows side's WinRT
/// notifier spin-up and the Linux one-shot process never cost the store's
/// toasts or the tick their frame. The thread owns the error: a missing
/// desktop is a log line, never a panic in the app.
pub fn publish_desktop(notice: DesktopNotice) {
    let _ = std::thread::Builder::new()
        .name("desktop-notify".into())
        .spawn(move || {
            if let Err(err) = desktop::publish(&notice) {
                tracing::warn!("desktop notification failed: {err}");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything on, unfocused-only on: the shipped default.
    fn settings() -> NotificationSettings {
        NotificationSettings::default()
    }

    #[test]
    fn a_finished_turn_while_the_window_is_open_is_a_toast_and_nothing_else() {
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::TurnFinished,
            "alpha",
            "finished in 42s",
            Some(true),
            &settings(),
        );
        assert_eq!(notices.list().len(), 1, "the toast always lands");
        assert_eq!(notices.list()[0].title, "alpha");
        assert!(plan.desktop.is_none(), "the window is right there");
        assert!(!plan.sound, "the chime shares the desktop decision");
    }

    #[test]
    fn the_same_turn_away_from_the_window_reaches_the_desktop_and_the_bell() {
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::TurnFinished,
            "alpha",
            "finished in 42s",
            Some(false),
            &settings(),
        );
        let desktop = plan
            .desktop
            .expect("away from the window, the only channel");
        assert_eq!(desktop.summary, "Warp Agent · Turn finished");
        assert_eq!(desktop.body, "alpha — finished in 42s");
        assert_eq!(desktop.severity, Severity::Info);
        assert!(plan.sound);
    }

    #[test]
    fn a_window_state_nobody_has_polled_yet_reads_as_focused() {
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::NeedsYou,
            "beta",
            "wants to run tests",
            None,
            &settings(),
        );
        assert!(
            plan.desktop.is_none(),
            "a launch that starts visible must not open with a wall of bubbles"
        );
    }

    #[test]
    fn each_event_switch_cuts_only_its_own_kind() {
        let settings = NotificationSettings {
            turn_finished: false,
            ..NotificationSettings::default()
        };
        let mut notices = Notices::default();
        let finished = notices.push(
            AlertKind::TurnFinished,
            "alpha",
            "done",
            Some(false),
            &settings,
        );
        assert!(finished.desktop.is_none(), "the row is off");
        assert!(!finished.sound);

        let needs = notices.push(
            AlertKind::NeedsYou,
            "alpha",
            "wants you",
            Some(false),
            &settings,
        );
        assert!(needs.desktop.is_some(), "a strip of its own");
        assert!(needs.sound);
    }

    #[test]
    fn the_master_switch_silences_the_desktop_and_the_chime_but_not_the_toast() {
        let settings = NotificationSettings {
            enabled: false,
            ..NotificationSettings::default()
        };
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::NeedsYou,
            "alpha",
            "wants you",
            Some(false),
            &settings,
        );
        assert!(plan.desktop.is_none());
        assert!(!plan.sound);
        assert_eq!(notices.list().len(), 1, "in-app feedback is unaffected");
    }

    #[test]
    fn the_sound_switch_and_a_zero_volume_both_silence_the_bell_only() {
        let muted = NotificationSettings {
            sound: false,
            ..NotificationSettings::default()
        };
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::NeedsYou,
            "alpha",
            "wants you",
            Some(false),
            &muted,
        );
        assert!(plan.desktop.is_some(), "the desktop copy still lands");
        assert!(!plan.sound);

        let silent = NotificationSettings {
            sound_volume: 0,
            ..NotificationSettings::default()
        };
        // its own service: this app's dedup remembers the identical text the
        // case above just pushed, and folding it is the gate doing its job
        let mut notices = Notices::default();
        let plan = notices.push(
            AlertKind::NeedsYou,
            "alpha",
            "wants you",
            Some(false),
            &silent,
        );
        assert!(plan.desktop.is_some(), "silence is not the desktop channel");
        assert!(!plan.sound, "the volume is the mute");
    }

    #[test]
    fn identical_events_inside_the_window_collapse() {
        let mut notices = Notices::default();
        let once = |notices: &mut Notices| {
            notices
                .push(
                    AlertKind::TurnFinished,
                    "alpha",
                    "done",
                    Some(false),
                    &settings(),
                )
                .desktop
                .is_some()
        };
        assert!(once(&mut notices));
        assert!(!once(&mut notices), "the same burst event stays one bubble");
        assert!(
            notices
                .push(
                    AlertKind::TurnFinished,
                    "beta",
                    "done",
                    Some(false),
                    &settings()
                )
                .desktop
                .is_some(),
            "another chat's finish is its own event"
        );
        assert_eq!(notices.list().len(), 3, "every push is still a toast");
    }

    #[test]
    fn a_toast_burst_is_capped_and_a_closed_one_leaves() {
        let mut notices = Notices::default();
        for _ in 0..(TOAST_CAP + 2) {
            notices.push(
                AlertKind::TurnFinished,
                "alpha",
                "done",
                Some(true),
                &settings(),
            );
        }
        assert_eq!(notices.list().len(), TOAST_CAP);
        let oldest = notices.list()[0].id;
        assert!(notices.dismiss(oldest));
        assert!(!notices.dismiss(oldest), "a second close is a no-op");
    }

    #[test]
    fn the_volume_is_clamped_into_the_players_range() {
        assert_eq!(volume(&settings()), 100);
        assert_eq!(
            volume(&NotificationSettings {
                sound_volume: 250,
                ..NotificationSettings::default()
            }),
            100
        );
        assert_eq!(
            volume(&NotificationSettings {
                sound_volume: -5,
                ..NotificationSettings::default()
            }),
            0
        );
    }
}
