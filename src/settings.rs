//! settings.json (user preferences) + ui.json (client-side chat state).
//! Both are versioned snake_case documents. The pre-versioning PascalCase
//! files are imported once at the edge; the live types never see them.

use crate::harness::{HarnessId, HarnessRegistry};
use crate::paths::AppPaths;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use warpui_kit_platform::config::{Error, KeyMap, Store, rename_legacy_keys};

pub const DEFAULT_EXECUTABLE: &str = "opencode";
pub const DEFAULT_DSH_EXECUTABLE: &str = "dsh";

/// One registry harness's user settings: whether the app may use it and the
/// executable the managed connection spawns.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessEntry {
    pub enabled: bool,
    #[serde(default = "default_executable")]
    pub executable: String,
}

impl HarnessEntry {
    pub fn new(enabled: bool, executable: impl Into<String>) -> Self {
        Self {
            enabled,
            executable: executable.into(),
        }
    }
}

/// How many of a workspace's chats the All sidebar list shows by default:
/// pinned rows lead, then the most recent.
pub const DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE: i64 = 20;

/// What the silent-agent alerts may interrupt a desktop with.
///
/// The section is new (files before it carry no `notifications` key at all),
/// so absence reads as every default: alerts on, mirrored to the desktop while
/// Warp Agent is unfocused, both events allowed and the chime on. The wording
/// follows warp-station's `NotificationsSettings` on purpose — the family's one
/// gate decides "is this worth interrupting someone" and both apps speak its
/// vocabulary.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", default)]
pub struct NotificationSettings {
    /// The master switch: off silences the desktop channel and the chime. The
    /// in-app toasts are unaffected — they are the app's own visible feedback.
    pub enabled: bool,
    /// Only raise the desktop copy while no Warp Agent window has focus:
    /// anything on screen already shows its own toast.
    pub only_when_unfocused: bool,
    /// "Needs you": an agent stopped on a permission or a question.
    pub needs_you: bool,
    /// "Turn finished": an agent's turn reached its end.
    pub turn_finished: bool,
    /// The chime, played through `warpui_kit_platform::alert` under the same
    /// gate as the desktop copy: a bell never arrives without the notice that
    /// explains it.
    pub sound: bool,
    /// The alert's level, as a percentage of the bundled chime's recorded one;
    /// 0 is the mute.
    pub sound_volume: i64,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            only_when_unfocused: true,
            needs_you: true,
            turn_finished: true,
            sound: true,
            sound_volume: 100,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case", default)]
pub struct AppSettings {
    /// Per-harness settings keyed by the stable wire id; the registry supplies
    /// the rows and the default executable, so a new adapter adds no settings
    /// type here.
    #[serde(default)]
    pub harnesses: BTreeMap<String, HarnessEntry>,
    /// The silent-agent alerts: which events reach the desktop and the chime.
    pub notifications: NotificationSettings,
    #[serde(default = "default_executable")]
    pub opencode_executable: String,
    #[serde(default = "default_dsh_executable")]
    pub dsh_executable: String,
    /// Harness new chats start on (the composer pill can switch per chat).
    pub default_harness: HarnessId,
    pub default_model: Option<String>,
    pub default_variant: Option<String>,
    pub default_variant_highest: bool,
    pub default_agent: Option<String>,
    /// The one owner of the auto-allow switch: the composer shield and the
    /// Settings switch both write this key. `None` until the first save or the
    /// one-time migration from `ui.json`.
    pub auto_allow_always: Option<bool>,
    pub auto_allow_instant: bool,
    #[serde(default = "d1")]
    pub auto_allow_default_min_seconds: i64,
    #[serde(default = "d15")]
    pub auto_allow_default_max_seconds: i64,
    #[serde(default = "d60")]
    pub auto_allow_away_min_seconds: i64,
    #[serde(default = "d600")]
    pub auto_allow_away_max_seconds: i64,
    /// Minutes an opencode workspace server stays up with no busy chat before
    /// the idle sweep stops it (the port closes); 0 keeps servers running.
    #[serde(default = "idle10")]
    pub server_idle_stop_minutes: i64,
    #[serde(default = "h12")]
    pub lunch_start_hour: i64,
    #[serde(default = "h14")]
    pub lunch_end_hour: i64,
    #[serde(default = "h18")]
    pub off_hours_start_hour: i64,
    #[serde(default = "h8")]
    pub workday_start_hour: i64,
    #[serde(default = "chats20")]
    pub sidebar_chats_per_workspace: i64,
    pub text_size: Option<String>,
    #[serde(default = "tru")]
    pub show_tooltips: bool,
    /// Turns the family motion off, spinners included; busy words stay.
    pub reduce_motion: bool,
    /// Master switch: keep every workspace's MCP servers disconnected,
    /// overriding the composer's per-workspace toggle.
    pub mcp_disabled: bool,
    /// How the open chats are arranged in the stage beside the list: the equal
    /// grid every window has drawn so far, or one focused chat with the rest
    /// in a strip. New windows open with this layout; switching it rearranges
    /// the same chats rather than opening or closing any.
    #[serde(default)]
    pub chat_layout: ChatLayout,
}

/// The chat stage's arrangement, the design's "Chat layout" setting.
///
/// The serialized names are the setting's wire values (`"grid"`,
/// `"focus_strip"`), so a hand-edited settings file and the segmented control
/// speak the same vocabulary. `Grid` is the default: it is what every existing
/// file gets when the key is absent, and the layout a first window opens with.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChatLayout {
    /// Equal flush tiles, one track per `ceil(sqrt(n))`-shaped step.
    #[default]
    Grid,
    /// One chat at reading measure, the open chats in a strip beside it.
    FocusStrip,
}

impl ChatLayout {
    /// Every layout, in the order the segmented control draws them.
    pub const ALL: [ChatLayout; 2] = [ChatLayout::Grid, ChatLayout::FocusStrip];

    /// The setting's wire value, which is also the segmented control's key.
    pub fn as_str(self) -> &'static str {
        match self {
            ChatLayout::Grid => "grid",
            ChatLayout::FocusStrip => "focus_strip",
        }
    }

    /// The name the row shows.
    pub fn label(self) -> &'static str {
        match self {
            ChatLayout::Grid => "Equal grid",
            ChatLayout::FocusStrip => "Focus + strip",
        }
    }

    /// The sentence under the row: what the layout does, in the same voice as
    /// the other settings hints.
    pub fn hint(self) -> &'static str {
        match self {
            ChatLayout::Grid => "One track per chat count — a narrower window narrows tiles",
            ChatLayout::FocusStrip => "One chat at full reading measure, the rest in a strip",
        }
    }

    /// Parses a wire value; an unknown one is the default layout, so a file
    /// written by a newer build cannot leave the stage with no arrangement.
    pub fn from_wire(value: &str) -> Self {
        ChatLayout::ALL
            .into_iter()
            .find(|layout| layout.as_str() == value.trim())
            .unwrap_or_default()
    }

    /// The layout after this one in [`ChatLayout::ALL`], wrapping. The title
    /// bar's cycle button walks this order, so a third layout needs only a
    /// row in `ALL` and its own arm above.
    pub fn next(self) -> Self {
        let all = Self::ALL;
        let index = all.iter().position(|layout| *layout == self).unwrap_or(0);
        all[(index + 1) % all.len()]
    }
}

fn default_executable() -> String {
    DEFAULT_EXECUTABLE.into()
}

fn default_harness_id() -> HarnessId {
    HarnessRegistry::builtin().default_id()
}
fn default_dsh_executable() -> String {
    DEFAULT_DSH_EXECUTABLE.into()
}

fn default_harnesses() -> BTreeMap<String, HarnessEntry> {
    crate::harness::HarnessRegistry::builtin()
        .iter()
        .map(|descriptor| {
            (
                descriptor.id.as_str().to_string(),
                HarnessEntry::new(
                    descriptor.id.as_str() != "opencode-v2",
                    descriptor.default_executable,
                ),
            )
        })
        .collect()
}
fn d1() -> i64 {
    1
}
fn d15() -> i64 {
    15
}
fn d60() -> i64 {
    60
}
fn d600() -> i64 {
    600
}
fn idle10() -> i64 {
    10
}
fn chats20() -> i64 {
    DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE
}
fn h12() -> i64 {
    12
}
fn h14() -> i64 {
    14
}
fn h18() -> i64 {
    18
}
fn h8() -> i64 {
    8
}
fn tru() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            opencode_executable: default_executable(),
            dsh_executable: default_dsh_executable(),
            harnesses: default_harnesses(),
            notifications: NotificationSettings::default(),
            default_harness: default_harness_id(),
            default_model: None,
            default_variant: None,
            default_variant_highest: false,
            default_agent: None,
            auto_allow_always: None,
            auto_allow_instant: false,
            auto_allow_default_min_seconds: 1,
            auto_allow_default_max_seconds: 15,
            auto_allow_away_min_seconds: 60,
            auto_allow_away_max_seconds: 600,
            server_idle_stop_minutes: 10,
            sidebar_chats_per_workspace: DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE,
            lunch_start_hour: 12,
            lunch_end_hour: 14,
            off_hours_start_hour: 18,
            workday_start_hour: 8,
            text_size: None,
            show_tooltips: true,
            reduce_motion: false,
            mcp_disabled: false,
            chat_layout: ChatLayout::Grid,
        }
    }
}

impl AppSettings {
    pub fn harness_entry(&self, id: &str) -> Option<&HarnessEntry> {
        self.harnesses.get(id)
    }

    pub fn harness_enabled(&self, id: &str) -> bool {
        self.harnesses.get(id).is_some_and(|entry| entry.enabled)
    }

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
            .unwrap_or_else(default_executable)
    }

    /// The enabled harness ids in registry order.
    pub fn enabled_harness_ids(&self) -> Vec<String> {
        crate::harness::HarnessRegistry::builtin()
            .iter()
            .filter(|descriptor| self.harness_enabled(descriptor.id.as_str()))
            .map(|descriptor| descriptor.id.as_str().to_string())
            .collect()
    }

    /// The default harness, falling back to the first enabled registry entry.
    pub fn default_harness_id(&self) -> HarnessId {
        let registry = HarnessRegistry::builtin();
        if self.harness_enabled(self.default_harness.as_str()) {
            return self.default_harness.clone();
        }
        registry
            .iter()
            .map(|descriptor| descriptor.id.clone())
            .find(|id| self.harness_enabled(id.as_str()))
            .unwrap_or_else(|| registry.default_id())
    }

    /// Fill the harness map from the defaults and the pre-map executable
    /// fields, then keep the "one enabled harness" and default invariants.
    /// Returns true when anything changed, so load can persist the migration.
    pub fn migrate_harnesses(&mut self) -> bool {
        let defaults = default_harnesses();
        let was_empty = self.harnesses.is_empty();
        let mut changed = was_empty;
        if was_empty {
            self.harnesses = defaults.clone();
        }
        for (id, entry) in &defaults {
            if !self.harnesses.contains_key(id) {
                self.harnesses.insert(id.clone(), entry.clone());
                changed = true;
            }
        }
        if was_empty {
            if let Some(entry) = self.harnesses.get_mut("opencode")
                && !self.opencode_executable.trim().is_empty()
            {
                entry.executable = self.opencode_executable.trim().to_string();
            }
            if let Some(entry) = self.harnesses.get_mut("dsh")
                && !self.dsh_executable.trim().is_empty()
            {
                entry.executable = self.dsh_executable.trim().to_string();
            }
        }
        for (id, entry) in &mut self.harnesses {
            if entry.executable.trim().is_empty() {
                entry.executable = defaults
                    .get(id)
                    .map(|default| default.executable.clone())
                    .unwrap_or_else(default_executable);
                changed = true;
            }
        }
        if !self.harnesses.values().any(|entry| entry.enabled) {
            if let Some(entry) = self.harnesses.get_mut("opencode") {
                entry.enabled = true;
            } else if let Some(entry) = self.harnesses.values_mut().next() {
                entry.enabled = true;
            }
            changed = true;
        }
        let registry = HarnessRegistry::builtin();
        if !registry
            .iter()
            .any(|descriptor| self.harness_enabled(descriptor.id.as_str()))
        {
            let first = registry.default_id();
            if let Some(entry) = self.harnesses.get_mut(first.as_str()) {
                entry.enabled = true;
            } else if let Some(entry) = self.harnesses.values_mut().next() {
                entry.enabled = true;
            }
            changed = true;
        }
        if !self.harness_enabled(self.default_harness.as_str()) {
            self.default_harness = self.default_harness_id();
            changed = true;
        }
        self.sync_legacy_executables();
        changed
    }

    fn sync_legacy_executables(&mut self) {
        self.opencode_executable = self.harness_executable("opencode");
        self.dsh_executable = self.harness_executable("dsh");
    }

    pub fn load() -> Self {
        AppPaths::migrate_legacy_file("settings.json");
        let path = AppPaths::settings_file();
        let store = Store::<AppSettings>::new(path.clone()).preserving_unknown();
        let mut settings = match store.load() {
            Ok(settings) => settings,
            Err(err) if err.needs_import() => {
                let settings = import_settings(&path).unwrap_or_default();
                let _ = store.save(&settings);
                settings
            }
            Err(err @ Error::Newer { .. }) => {
                tracing::warn!(
                    "{} was written by a newer build ({err}); leaving it alone",
                    path.display()
                );
                Self::default()
            }
            Err(err) => {
                // move the corrupt file aside: falling back to defaults and
                // then overwriting it would destroy the user's settings with
                // no trace
                tracing::warn!(
                    "{} unreadable ({}); moving it aside, using defaults",
                    path.display(),
                    err
                );
                let _ = fs::rename(&path, path.with_extension("json.bad"));
                Self::default()
            }
        };
        if settings.migrate_harnesses() {
            settings.save();
        }
        settings
    }

    pub fn save(&self) {
        let mut settings = self.clone();
        settings.sync_legacy_executables();
        if let Err(err) = Store::<AppSettings>::new(AppPaths::settings_file())
            .preserving_unknown()
            .save(&settings)
        {
            tracing::warn!("could not save settings: {err}");
        }
    }
}

/// The old PascalCase settings file, translated once. The live type is
/// tolerant; this is the only place that knows the old spelling.
fn import_settings(path: &std::path::Path) -> Option<AppSettings> {
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    rename_legacy_keys(&mut value, &[]).ok()?;
    move_key(&mut value, "open_code_executable", "opencode_executable");
    move_key(&mut value, "font_scale", "text_size");
    move_key(&mut value, "show_tool_tips", "show_tooltips");
    move_key(
        &mut value,
        "server_idle_stop_min",
        "server_idle_stop_minutes",
    );
    serde_json::from_value(value).ok()
}

/// `ui.json` carries user keys inside maps: session ids under `pins`, `drafts`
/// and `harness_by_session`, folder paths under `favorites`. Rename the
/// containers, never the keys inside them.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct UiState {
    pub pins: KeyMap<bool>,
    /// Favorite workspace folder paths (the station repos list's star). Chats
    /// are kept by pins, not favorites. Legacy files may still carry session
    /// ids here; the store prunes everything that is not a workspace path.
    pub favorites: KeyMap<bool>,
    pub workspaces: Vec<WorkspaceState>,
    pub active_workspace: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub agent: Option<String>,
    pub folder: Option<String>,
    /// The pre-settings auto-allow switch: read once by the startup migration
    /// into `settings.json`, never written or read after that.
    pub auto_allow_always: Option<bool>,
    pub sidebar_width: Option<f64>,
    pub sidebar_visible: Option<bool>,
    /// Unsent composer text per open chat, keyed by session id; restored when
    /// the chat's tile reopens. Draft-only tiles (no session yet) are not
    /// persisted — the app still never launches with a phantom draft.
    pub drafts: KeyMap<String>,
    /// Workspace folder paths whose MCP servers the composer toggle keeps
    /// disconnected; re-applied after every server (re)start.
    pub mcp_disabled_workspaces: Vec<String>,
    /// Session id → harness wire id. A chat keeps the backend it was created
    /// with across restarts, so reopening routes to the right server.
    pub harness_by_session: KeyMap<HarnessId>,
    /// Chat ids the user deleted. dsh archives are per-process, so an archived
    /// chat still rides `session/list` after the app restarts; these ids keep
    /// it out of every list instead of letting it reappear.
    pub deleted_sessions: Vec<String>,
    /// The composer's ↑ prompt history, oldest first — the newest prompt is the
    /// last element, which is what the composer's recall reads. One global
    /// list for every chat and workspace. Written on every send (not at quit,
    /// so a crash keeps the last prompt), capped at the newest 100 entries and
    /// truncated on load, so a hand-edited file cannot outgrow the memory copy.
    #[serde(default)]
    pub prompt_history: Vec<String>,
}

impl UiState {
    pub fn load() -> Self {
        AppPaths::migrate_legacy_file("ui.json");
        let path = AppPaths::ui_state_file();
        let store = Store::<UiState>::new(path.clone()).preserving_unknown();
        match store.load() {
            Ok(ui) => ui,
            Err(err) if err.needs_import() => {
                let ui = import_ui(&path).unwrap_or_default();
                let _ = store.save(&ui);
                ui
            }
            Err(err @ Error::Newer { .. }) => {
                tracing::warn!(
                    "{} was written by a newer build ({err}); leaving it alone",
                    path.display()
                );
                Self::default()
            }
            Err(err) => {
                // move the corrupt file aside: falling back to defaults and
                // then overwriting it would destroy whatever is left of the
                // user's pins/workspaces/drafts with no trace
                tracing::warn!(
                    "{} unreadable ({}); moving it aside, using defaults",
                    path.display(),
                    err
                );
                let _ = fs::rename(&path, path.with_extension("json.bad"));
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        if let Err(err) = Store::<UiState>::new(AppPaths::ui_state_file())
            .preserving_unknown()
            .save(self)
        {
            tracing::warn!("could not save ui state: {err}");
        }
    }
}

fn import_ui(path: &std::path::Path) -> Option<UiState> {
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    rename_legacy_keys(
        &mut value,
        &["pins", "favorites", "drafts", "harness_by_session"],
    )
    .ok()?;
    move_key(&mut value, "mcp_disabled", "mcp_disabled_workspaces");
    serde_json::from_value(value).ok()
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct WorkspaceState {
    pub path: String,
    pub sessions: Vec<String>,
    pub active_session: Option<String>,
    /// Chats currently tiled in the grid, in reading order; only the restore
    /// banner's Restore button reopens them — connecting never does.
    pub open_sessions: Vec<String>,
    pub collapsed: bool,
}

/// Rename one top-level key when the target is absent. The old file's keys
/// already went through [`rename_legacy_keys`], so both use snake spelling.
fn move_key(value: &mut serde_json::Value, old: &str, new: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(moved) = object.remove(old) else {
        return;
    };
    if !object.contains_key(new) {
        object.insert(new.to_string(), moved);
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ModelsCache {
    models: Vec<crate::oc::ModelInfo>,
}

/// The last model catalog this app saw, carrying each model's harness and
/// variants so pickers (and the door's client) keep working before a server
/// starts. The released cache was a flat `["provider/model"]` list; that
/// shape still loads as opencode entries with no known variants.
pub fn load_models_cache() -> Vec<crate::oc::ModelInfo> {
    let path = AppPaths::models_cache_file();
    let store = Store::<ModelsCache>::new(path.clone());
    match store.load() {
        Ok(cache) => cache.models,
        Err(err) if err.needs_import() => {
            let models = fs::read_to_string(&path)
                .ok()
                .and_then(|text| parse_legacy_models(&text))
                .unwrap_or_default();
            if !models.is_empty() {
                let _ = store.save(&ModelsCache {
                    models: models.clone(),
                });
            }
            models
        }
        Err(err) => {
            tracing::warn!("could not read {}: {err}", path.display());
            Vec::new()
        }
    }
}

/// The released model cache predates harness ids: its entries are the
/// per-workspace harness's.
fn legacy_harness_id() -> HarnessId {
    HarnessRegistry::builtin()
        .workspace_id()
        .unwrap_or_else(|| HarnessRegistry::builtin().default_id())
}

fn parse_legacy_models(text: &str) -> Option<Vec<crate::oc::ModelInfo>> {
    if let Ok(models) = serde_json::from_str::<Vec<crate::oc::ModelInfo>>(text) {
        return Some(models);
    }
    let keys = serde_json::from_str::<Vec<String>>(text).ok()?;
    Some(
        keys.into_iter()
            .filter_map(|key| {
                let key = key.trim().to_string();
                (!key.is_empty() && !key.starts_with('(')).then_some(crate::oc::ModelInfo {
                    key,
                    harness: legacy_harness_id(),
                    variants: Vec::new(),
                    context_limit: 0,
                })
            })
            .collect(),
    )
}

pub fn save_models_cache(models: &[crate::oc::ModelInfo]) {
    let mut entries: Vec<crate::oc::ModelInfo> = Vec::with_capacity(models.len());
    for model in models {
        let key = model.key.trim();
        if key.is_empty() || key.starts_with('(') {
            continue;
        }
        if entries
            .iter()
            .any(|known| known.harness == model.harness && known.key == key)
        {
            continue;
        }
        let mut entry = model.clone();
        entry.key = key.to_string();
        entries.push(entry);
    }
    if !entries.is_empty()
        && let Err(err) = Store::<ModelsCache>::new(AppPaths::models_cache_file())
            .save(&ModelsCache { models: entries })
    {
        tracing::warn!("could not save models cache: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alert section is newer than every shipped settings file: a document
    /// written before it existed carries no `notifications` key at all, and
    /// must keep parsing with every alert on. The alternative — a required
    /// field — would reset a person's whole settings page on upgrade.
    #[test]
    fn a_settings_file_from_before_the_alerts_parses_with_their_defaults() {
        let legacy = r#"{
            "opencode_executable": "opencode",
            "dsh_executable": "dsh",
            "default_harness": "dsh",
            "show_tooltips": true,
            "reduce_motion": false,
            "mcp_disabled": false,
            "sidebar_chats_per_workspace": 20,
            "lunch_start_hour": 12,
            "lunch_end_hour": 14,
            "off_hours_start_hour": 18,
            "workday_start_hour": 8
        }"#;
        let parsed: AppSettings = serde_json::from_str(legacy).expect("a legacy file parses");
        assert_eq!(
            parsed.notifications,
            NotificationSettings::default(),
            "every alert reads its default when the key is absent"
        );
        assert_eq!(
            parsed.sidebar_chats_per_workspace, 20,
            "the rest is untouched"
        );

        // and a file that does carry the section round-trips, so the new keys
        // are stable names rather than something a save silently drops
        let written = serde_json::to_string(&parsed).expect("it serializes");
        let reread: AppSettings = serde_json::from_str(&written).expect("it reads back");
        assert_eq!(reread.notifications, parsed.notifications);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "warp-agent-settings-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The title bar's one button walks the same order the settings control
    /// lists and wraps at the end, so both speak one vocabulary.
    #[test]
    fn the_layout_cycle_visits_every_layout_and_wraps() {
        let mut seen = Vec::new();
        let mut layout = ChatLayout::Grid;
        for _ in 0..ChatLayout::ALL.len() {
            seen.push(layout);
            layout = layout.next();
        }
        assert_eq!(seen, ChatLayout::ALL.to_vec());
        assert_eq!(layout, ChatLayout::Grid, "the cycle wraps");
    }

    #[test]
    fn the_sidebar_chat_limit_defaults_and_round_trips() {
        assert_eq!(
            AppSettings::default().sidebar_chats_per_workspace,
            DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE
        );
        // a file written before the key existed still reads the default
        let old: AppSettings = serde_json::from_str(r#"{"show_tooltips":false}"#).unwrap();
        assert_eq!(
            old.sidebar_chats_per_workspace,
            DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE
        );
        let saved: AppSettings =
            serde_json::from_str(r#"{"sidebar_chats_per_workspace":5}"#).unwrap();
        assert_eq!(saved.sidebar_chats_per_workspace, 5);
    }

    #[test]
    fn the_harness_map_defaults_and_migrates_the_old_executables() {
        let settings = AppSettings::default();
        assert!(settings.harness_enabled("opencode"));
        assert!(settings.harness_enabled("dsh"));
        assert!(!settings.harness_enabled("opencode-v2"));
        assert_eq!(settings.harness_executable("opencode"), DEFAULT_EXECUTABLE);
        assert_eq!(settings.harness_executable("dsh"), DEFAULT_DSH_EXECUTABLE);

        let mut old: AppSettings = serde_json::from_str(
            r#"{
                "opencode_executable": "/tmp/oc",
                "dsh_executable": "/tmp/dsh",
                "default_harness": "dsh"
            }"#,
        )
        .unwrap();
        assert!(old.migrate_harnesses());
        assert_eq!(old.harness_executable("opencode"), "/tmp/oc");
        assert_eq!(old.harness_executable("dsh"), "/tmp/dsh");
        assert_eq!(old.default_harness, HarnessId::new("dsh"));
        assert!(!old.harness_enabled("opencode-v2"));
    }

    #[test]
    fn the_last_enabled_harness_and_default_fallback_are_kept() {
        let mut settings = AppSettings::default();
        for entry in settings.harnesses.values_mut() {
            entry.enabled = false;
        }
        assert!(settings.migrate_harnesses());
        assert!(settings.harness_enabled("opencode"));

        let mut settings = AppSettings::default();
        settings.harnesses.get_mut("opencode").unwrap().enabled = false;
        settings.default_harness = HarnessId::new("opencode");
        assert!(settings.migrate_harnesses());
        assert_eq!(settings.default_harness, HarnessId::new("dsh"));
    }

    #[test]
    fn opencode_v2_is_a_first_class_harness_id() {
        let registry = HarnessRegistry::builtin();
        let id = HarnessId::new("opencode-v2");
        assert_eq!(registry.resolve(id.as_str()).unwrap().id, id);
        assert_eq!(registry.label_for(&id), "opencode v2");
        assert_eq!(registry.iter().count(), 3);

        let mut settings = AppSettings::default();
        assert!(!settings.harness_enabled("opencode-v2"));
        settings.harnesses.get_mut("opencode-v2").unwrap().enabled = true;
        settings.default_harness = id.clone();
        assert_eq!(settings.default_harness_id(), id);
    }

    #[test]
    fn the_old_settings_file_keeps_its_values_under_new_keys() {
        let dir = scratch("settings");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{
                "open_code_executable": "/bin/opencode",
                "DefaultHarness": "dsh",
                "DefaultModel": "opencode-go/x",
                "ServerIdleStopMin": 25,
                "FontScale": "large",
                "ShowToolTips": false,
                "McpDisabled": true
            }"#,
        )
        .unwrap();

        let settings = import_settings(&path).expect("imports");
        assert_eq!(settings.opencode_executable, "/bin/opencode");
        assert_eq!(settings.default_harness, HarnessId::new("dsh"));
        assert_eq!(settings.default_model.as_deref(), Some("opencode-go/x"));
        assert_eq!(settings.server_idle_stop_minutes, 25);
        assert_eq!(settings.text_size.as_deref(), Some("large"));
        assert!(!settings.show_tooltips);
        assert!(settings.mcp_disabled);

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"opencode_executable\""));
        assert!(json.contains("\"text_size\""));
        assert!(json.contains("\"show_tooltips\""));
        assert!(!json.contains("DefaultHarness"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newer_settings_file_loads_and_keeps_its_unknown_keys() {
        // the same store pair `load`/`save` use: a file a newer build wrote
        // reads with the keys this build knows, and its next save keeps the
        // rest instead of dropping to defaults
        let dir = scratch("settings-newer");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{"schema_version":1,"default_harness":"dsh","later_flag":true}"#,
        )
        .unwrap();

        let store = Store::<AppSettings>::new(path.clone()).preserving_unknown();
        let mut settings = store.load().expect("a newer file still loads");
        assert_eq!(settings.default_harness, HarnessId::new("dsh"));
        settings.text_size = Some("large".into());
        store.save(&settings).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["later_flag"], true, "the newer key survives");
        assert_eq!(saved["text_size"], "large");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_old_ui_file_keeps_opaque_map_keys() {
        let dir = scratch("ui");
        let path = dir.join("ui.json");
        std::fs::write(
            &path,
            r#"{
                "Pins": {"ses_UPPER": true},
                "Favorites": {"/mnt/Repo": true},
                "Drafts": {"ses_DRAFT": "hello"},
                "HarnessBySession": {"ses_HARNESS": "dsh"},
                "McpDisabled": ["/mnt/Repo"],
                "Workspaces": [{"Path": "/mnt/Repo", "Sessions": ["ses_UPPER"]}]
            }"#,
        )
        .unwrap();

        let ui = import_ui(&path).expect("imports");
        assert_eq!(ui.pins.get("ses_UPPER"), Some(&true));
        assert_eq!(ui.favorites.get("/mnt/Repo"), Some(&true));
        assert_eq!(
            ui.drafts.get("ses_DRAFT").map(String::as_str),
            Some("hello")
        );
        assert_eq!(
            ui.harness_by_session.get("ses_HARNESS"),
            Some(&HarnessId::new("dsh"))
        );
        assert_eq!(ui.mcp_disabled_workspaces, vec!["/mnt/Repo"]);
        assert_eq!(ui.workspaces[0].path, "/mnt/Repo");
        assert_eq!(ui.workspaces[0].sessions, vec!["ses_UPPER"]);

        let json = serde_json::to_string(&ui).unwrap();
        assert!(json.contains("\"pins\""));
        assert!(json.contains("\"ses_UPPER\""));
        assert!(json.contains("\"mcp_disabled_workspaces\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_legacy_harness_value_still_loads() {
        let ui: UiState = serde_json::from_str(
            r#"{
                "harness_by_session": {
                    "ses_one": "opencode",
                    "ses_two": "dsh",
                    "ses_three": "opencode-v2"
                },
                "default_harness": "opencode-v2"
            }"#,
        )
        .unwrap();
        assert_eq!(
            ui.harness_by_session.get("ses_one"),
            Some(&HarnessId::new("opencode"))
        );
        assert_eq!(
            ui.harness_by_session.get("ses_two"),
            Some(&HarnessId::new("dsh"))
        );
        assert_eq!(
            ui.harness_by_session.get("ses_three"),
            Some(&HarnessId::new("opencode-v2"))
        );
        let settings: AppSettings =
            serde_json::from_str(r#"{"default_harness": "opencode-v2"}"#).unwrap();
        assert_eq!(settings.default_harness, HarnessId::new("opencode-v2"));

        let saved = serde_json::to_string(&ui).unwrap();
        assert!(saved.contains("\"opencode-v2\""));
        assert!(saved.contains("\"dsh\""));
    }

    #[test]
    fn the_flat_model_list_loads_as_opencode_entries() {
        let models = parse_legacy_models(r#"["a/x", "b/y", ""]"#).expect("legacy list");
        assert_eq!(models.len(), 2);
        assert!(
            models
                .iter()
                .all(|model| model.harness == legacy_harness_id())
        );
        assert!(models.iter().all(|model| model.variants.is_empty()));
    }
}
