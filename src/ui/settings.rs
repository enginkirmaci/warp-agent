//! Settings page edit buffers — the SettingsPageViewModel port. Values live in
//! plain strings until Save parses and persists them.

use crate::store::Store;
use gpui::Entity;
use std::collections::BTreeMap;

/// The harness the Chat defaults page is configuring. A tiny entity because
/// the model picker's data closure outlives a render and must re-scope when
/// the segmented control changes without borrowing the window view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessChoice(pub crate::harness::HarnessId);

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsBuffers {
    /// Per-harness settings keyed by wire id; the Server section renders a row
    /// per registry descriptor and Save writes this map straight back.
    pub harnesses: BTreeMap<String, crate::settings::HarnessEntry>,
    pub default_harness: crate::harness::HarnessId,
    pub default_model: String,
    pub default_variant: String,
    pub variant_highest: bool,
    pub default_agent: String,
    /// The composer prompt optimizer's master switch, harness and model; the
    /// model is the explicit switch while enabled (empty until the person
    /// picks one).
    pub optimizer_enabled: bool,
    pub optimizer_harness: crate::harness::HarnessId,
    pub optimizer_model: String,
    pub auto_allow: bool,
    pub auto_allow_instant: bool,
    pub show_tooltips: bool,
    pub reduce_motion: bool,
    pub mcp_disabled: bool,
    /// The silent-agent alerts (see [`crate::notices`]): the master switch, the
    /// focus rule, the two event rows and the chime.
    pub notifications_enabled: bool,
    pub notifications_unfocused_only: bool,
    pub notifications_needs_you: bool,
    pub notifications_turn_finished: bool,
    pub notifications_sound: bool,
    pub notifications_volume: String,
    pub chats_per_workspace: String,
    pub auto_allow_default_min: String,
    pub auto_allow_default_max: String,
    pub auto_allow_away_min: String,
    pub auto_allow_away_max: String,
    pub server_idle_min: String,
    pub lunch_start: String,
    pub lunch_end: String,
    pub off_hours_start: String,
    pub workday_start: String,
}

impl SettingsBuffers {
    pub fn harness_entry(&self, id: &str) -> Option<&crate::settings::HarnessEntry> {
        self.harnesses.get(id)
    }

    pub fn harness_enabled(&self, id: &str) -> bool {
        self.harness_entry(id).is_some_and(|entry| entry.enabled)
    }

    /// The executable one harness row shows.
    pub fn harness_executable(&self, id: &str) -> String {
        self.harnesses
            .get(id)
            .map(|entry| entry.executable.trim().to_string())
            .filter(|executable| !executable.is_empty())
            .or_else(|| {
                crate::harness::HarnessRegistry::builtin()
                    .resolve(id)
                    .ok()
                    .map(|descriptor| descriptor.default_executable.to_string())
            })
            .unwrap_or_else(|| crate::settings::DEFAULT_EXECUTABLE.to_string())
    }

    /// Writes one harness row's executable back.
    pub fn set_harness_executable(&mut self, id: &str, executable: String) {
        let entry = self
            .harnesses
            .entry(id.to_string())
            .or_insert_with(|| crate::settings::HarnessEntry::new(true, ""));
        entry.executable = executable;
    }

    /// The harness the buffers currently select.
    pub fn harness(&self) -> crate::harness::HarnessId {
        self.default_harness.clone()
    }

    pub fn from_settings(s: &crate::settings::AppSettings) -> Self {
        Self {
            harnesses: s.harnesses.clone(),
            default_harness: s.default_harness.clone(),
            default_model: s.default_model.clone().unwrap_or_default(),
            default_variant: s.default_variant.clone().unwrap_or_default(),
            variant_highest: s.default_variant_highest,
            default_agent: s.default_agent.clone().unwrap_or_default(),
            optimizer_enabled: s.prompt_optimizer.enabled,
            optimizer_harness: s.prompt_optimizer.harness.clone(),
            optimizer_model: s.prompt_optimizer.model.clone().unwrap_or_default(),
            auto_allow: s.auto_allow_always.unwrap_or(true),
            auto_allow_instant: s.auto_allow_instant,
            show_tooltips: s.show_tooltips,
            reduce_motion: s.reduce_motion,
            mcp_disabled: s.mcp_disabled,
            notifications_enabled: s.notifications.enabled,
            notifications_unfocused_only: s.notifications.only_when_unfocused,
            notifications_needs_you: s.notifications.needs_you,
            notifications_turn_finished: s.notifications.turn_finished,
            notifications_sound: s.notifications.sound,
            notifications_volume: s.notifications.sound_volume.to_string(),
            chats_per_workspace: s.sidebar_chats_per_workspace.to_string(),
            auto_allow_default_min: s.auto_allow_default_min_seconds.to_string(),
            auto_allow_default_max: s.auto_allow_default_max_seconds.to_string(),
            auto_allow_away_min: s.auto_allow_away_min_seconds.to_string(),
            auto_allow_away_max: s.auto_allow_away_max_seconds.to_string(),
            server_idle_min: s.server_idle_stop_minutes.to_string(),
            lunch_start: s.lunch_start_hour.to_string(),
            lunch_end: s.lunch_end_hour.to_string(),
            off_hours_start: s.off_hours_start_hour.to_string(),
            workday_start: s.workday_start_hour.to_string(),
        }
    }

    /// These values as an edit of `baseline` laid over the `live` settings: a
    /// value the page did not touch since `baseline` was shown keeps what
    /// another surface (the composer, the CLI, a second write) gave it since.
    pub fn rebased(&self, baseline: &Self, live: &crate::settings::AppSettings) -> Self {
        let mut merged = Self::from_settings(live);
        macro_rules! take_edited {
            ($($field:ident),+ $(,)?) => {
                $(if self.$field != baseline.$field {
                    merged.$field = self.$field.clone();
                })+
            };
        }
        take_edited!(
            default_harness,
            default_model,
            default_variant,
            variant_highest,
            default_agent,
            optimizer_enabled,
            optimizer_harness,
            optimizer_model,
            auto_allow,
            auto_allow_instant,
            show_tooltips,
            reduce_motion,
            mcp_disabled,
            notifications_enabled,
            notifications_unfocused_only,
            notifications_needs_you,
            notifications_turn_finished,
            notifications_sound,
            notifications_volume,
            chats_per_workspace,
            auto_allow_default_min,
            auto_allow_default_max,
            auto_allow_away_min,
            auto_allow_away_max,
            server_idle_min,
            lunch_start,
            lunch_end,
            off_hours_start,
            workday_start,
        );
        // A model belongs to the harness that listed it: they move together.
        if self.default_harness != baseline.default_harness {
            merged.default_model = self.default_model.clone();
            merged.default_variant = self.default_variant.clone();
        }
        if self.optimizer_harness != baseline.optimizer_harness {
            merged.optimizer_model = self.optimizer_model.clone();
        }
        for (id, entry) in &self.harnesses {
            let before = baseline.harnesses.get(id);
            let target = merged
                .harnesses
                .entry(id.clone())
                .or_insert_with(|| entry.clone());
            if before.is_none_or(|before| before.enabled != entry.enabled) {
                target.enabled = entry.enabled;
            }
            if before.is_none_or(|before| before.executable != entry.executable) {
                target.executable = entry.executable.clone();
            }
        }
        merged
    }

    pub fn parse_int(text: &str, current: i64, fallback: i64) -> i64 {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            current
        } else {
            trimmed.parse().unwrap_or(fallback)
        }
    }

    /// Writes the buffers into the shared settings and pushes them into live state.
    pub fn save(&self, store: &Entity<Store>, cx: &mut gpui::App) {
        store.update(cx, |s, cx| {
            let before_optimizer = s.settings.prompt_optimizer.clone();
            let set = &mut s.settings;
            let executable = |text: &str, fallback: &str| {
                let text = text.trim();
                if text.is_empty() {
                    fallback.to_string()
                } else {
                    text.to_string()
                }
            };
            set.harnesses = self.harnesses.clone();
            for descriptor in crate::harness::HarnessRegistry::builtin().iter() {
                let id = descriptor.id.as_str();
                let entry = set
                    .harnesses
                    .entry(id.to_string())
                    .or_insert_with(|| crate::settings::HarnessEntry::new(true, ""));
                entry.executable = executable(&entry.executable, descriptor.default_executable);
            }
            if !crate::harness::HarnessId::all()
                .iter()
                .any(|harness| set.harness_enabled(harness.as_str()))
                && let Some(entry) = set.harnesses.get_mut("opencode")
            {
                entry.enabled = true;
            }
            set.default_harness = if set.harness_enabled(self.default_harness.as_str()) {
                self.default_harness.clone()
            } else {
                set.default_harness_id()
            };
            let null_if_blank = |v: &String| {
                let t = v.trim();
                (!t.is_empty()).then(|| t.to_string())
            };
            set.default_model = null_if_blank(&self.default_model);
            set.default_variant = null_if_blank(&self.default_variant);
            set.default_variant_highest = self.variant_highest;
            // the picker's placeholder row is no agent's name
            set.default_agent = null_if_blank(&self.default_agent)
                .filter(|agent| agent != crate::store::DEFAULT_AGENT_ENTRY);
            set.prompt_optimizer.enabled = self.optimizer_enabled;
            set.prompt_optimizer.harness = if set.harness_enabled(self.optimizer_harness.as_str()) {
                self.optimizer_harness.clone()
            } else {
                set.default_harness_id()
            };
            set.prompt_optimizer.model = null_if_blank(&self.optimizer_model);
            set.auto_allow_always = Some(self.auto_allow);
            set.auto_allow_instant = self.auto_allow_instant;
            set.show_tooltips = self.show_tooltips;
            set.reduce_motion = self.reduce_motion;
            set.mcp_disabled = self.mcp_disabled;
            set.notifications.enabled = self.notifications_enabled;
            set.notifications.only_when_unfocused = self.notifications_unfocused_only;
            set.notifications.needs_you = self.notifications_needs_you;
            set.notifications.turn_finished = self.notifications_turn_finished;
            set.notifications.sound = self.notifications_sound;
            set.notifications.sound_volume = Self::parse_int(
                &self.notifications_volume,
                set.notifications.sound_volume,
                100,
            )
            .clamp(0, i64::from(warpui_kit_platform::alert::VOLUME_MAX));
            set.sidebar_chats_per_workspace = Self::parse_int(
                &self.chats_per_workspace,
                set.sidebar_chats_per_workspace,
                crate::settings::DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE,
            )
            .clamp(1, 500);
            set.auto_allow_default_min_seconds = Self::parse_int(
                &self.auto_allow_default_min,
                set.auto_allow_default_min_seconds,
                1,
            );
            set.auto_allow_default_max_seconds = Self::parse_int(
                &self.auto_allow_default_max,
                set.auto_allow_default_max_seconds,
                15,
            );
            set.auto_allow_away_min_seconds = Self::parse_int(
                &self.auto_allow_away_min,
                set.auto_allow_away_min_seconds,
                60,
            );
            set.auto_allow_away_max_seconds = Self::parse_int(
                &self.auto_allow_away_max,
                set.auto_allow_away_max_seconds,
                600,
            );
            // The runtime refuses a whole save over one value out of range, and
            // every later save with it. Bring them in range here instead.
            for (min, max) in [
                (
                    &mut set.auto_allow_default_min_seconds,
                    &mut set.auto_allow_default_max_seconds,
                ),
                (
                    &mut set.auto_allow_away_min_seconds,
                    &mut set.auto_allow_away_max_seconds,
                ),
            ] {
                *min = (*min).max(0);
                *max = (*max).max(*min);
            }
            set.server_idle_stop_minutes =
                Self::parse_int(&self.server_idle_min, set.server_idle_stop_minutes, 10)
                    .clamp(0, 1440);
            set.lunch_start_hour = Self::parse_int(&self.lunch_start, set.lunch_start_hour, 12);
            set.lunch_end_hour = Self::parse_int(&self.lunch_end, set.lunch_end_hour, 14);
            set.off_hours_start_hour =
                Self::parse_int(&self.off_hours_start, set.off_hours_start_hour, 18);
            set.workday_start_hour =
                Self::parse_int(&self.workday_start, set.workday_start_hour, 8);
            for hour in [
                &mut set.lunch_start_hour,
                &mut set.lunch_end_hour,
                &mut set.off_hours_start_hour,
                &mut set.workday_start_hour,
            ] {
                *hour = (*hour).clamp(0, 24);
            }
            if s.settings.prompt_optimizer != before_optimizer {
                s.cancel_all_prompt_optimizes(cx);
            }
            s.apply_saved_settings(cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::SettingsBuffers;
    use crate::store::test_support::{HomeGuard, lock_home, test_store};

    /// The page saves its own edits only. Writing its whole snapshot put back
    /// what the composer or the CLI had changed while the page was open.
    #[test]
    fn a_save_keeps_what_changed_elsewhere_while_the_page_was_open() {
        let opened = crate::settings::AppSettings::default();
        let baseline = SettingsBuffers::from_settings(&opened);
        let mut live = opened.clone();
        live.default_model = Some("p/elsewhere".into());
        live.mcp_disabled = !opened.mcp_disabled;
        live.harnesses.get_mut("opencode").unwrap().executable = "/elsewhere".into();

        let mut page = baseline.clone();
        page.reduce_motion = !page.reduce_motion;
        page.lunch_start = "11".into();
        page.harnesses.get_mut("opencode").unwrap().enabled ^= true;
        let saved = page.rebased(&baseline, &live);

        let mut expected = SettingsBuffers::from_settings(&live);
        expected.reduce_motion = page.reduce_motion;
        expected.lunch_start = "11".into();
        expected.harnesses.get_mut("opencode").unwrap().enabled ^= true;
        assert_eq!(saved, expected);

        // Another harness never keeps the old one's model.
        page.default_harness = crate::harness::HarnessId::new("opencode-v2");
        assert_eq!(page.rebased(&baseline, &live).default_model, "");
    }

    /// The runtime checks the whole document: one value out of range would
    /// refuse every later save, and a placeholder row is no agent.
    #[gpui_kit::gpui::test]
    fn a_save_sends_only_what_the_runtime_takes(cx: &mut gpui::TestAppContext) {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        cx.update(gpui_kit::init);
        let store = test_store(cx);
        let mut settings = store.read_with(cx, |store, _| store.settings.clone());
        settings.default_agent = Some(crate::store::DEFAULT_AGENT_ENTRY.into());
        settings.lunch_start_hour = 99;
        settings.auto_allow_default_min_seconds = 30;
        settings.auto_allow_default_max_seconds = 5;
        cx.update(|cx| SettingsBuffers::from_settings(&settings).save(&store, cx));
        store.read_with(cx, |store, _| {
            assert_eq!(store.settings.default_agent, None);
            assert_eq!(store.settings.lunch_start_hour, 24);
            assert_eq!(store.settings.auto_allow_default_min_seconds, 30);
            assert_eq!(store.settings.auto_allow_default_max_seconds, 30);
        });
    }
}
