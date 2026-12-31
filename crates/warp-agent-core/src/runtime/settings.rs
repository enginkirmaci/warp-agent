//! Runtime-owned settings and regenerable model cache.
//!
//! The runtime is the single writer of `settings.json` and `cache/models.json`.
//! Both are current-schema versioned documents (`schema_version` is part of
//! the written value; the kit's `Store` is used for current-schema reads).
//! Missing, corrupt, unsupported or newer files read as
//! defaults/empty and are left exactly where they are; an explicit mutation or
//! regeneration writes a new current-schema document atomically. The temp
//! file is created owner-only before the rename, so there is no post-rename
//! permission window on Unix.
//!
//! UI state (`ui.json`) is intentionally absent here: runtime paths only name
//! the settings document and the model cache.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use warpui_kit_platform::config::Store;

use super::persistence::write_versioned_json;
use crate::harness::{HarnessId, HarnessRegistry};
use crate::paths::AppPaths;
use crate::settings::{AppSettings, ModelInfo};

/// The runtime-owned document paths. Tests inject scratch paths; production
/// uses [`RuntimePaths::app_defaults`] (`~/.warp/agent/settings.json` and
/// `~/.warp/agent/cache/models.json`). No UI-state path exists here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePaths {
    pub settings_file: PathBuf,
    pub models_cache_file: PathBuf,
    pub runtime_state_file: PathBuf,
    pub runs_dir: PathBuf,
}

impl RuntimePaths {
    pub fn app_defaults() -> Self {
        Self {
            settings_file: AppPaths::settings_file(),
            models_cache_file: AppPaths::models_cache_file(),
            runtime_state_file: AppPaths::runtime_state_file(),
            runs_dir: AppPaths::runs_dir(),
        }
    }

    /// Paths under a caller-chosen data root, e.g. a scratch folder in probes.
    pub fn under(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            settings_file: root.join("settings.json"),
            models_cache_file: root.join("cache").join("models.json"),
            runtime_state_file: root.join("runtime.json"),
            runs_dir: root.join("runs"),
        }
    }
}

impl Default for RuntimePaths {
    fn default() -> Self {
        Self::app_defaults()
    }
}

/// The live defaults a prompt/door resolver needs from settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDefaults {
    pub harness: HarnessId,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub variant_highest: bool,
    pub agent: Option<String>,
}

impl RuntimeDefaults {
    pub(super) fn from_settings(settings: &AppSettings) -> Self {
        Self {
            harness: settings.default_harness_id(),
            model: settings.default_model.clone(),
            variant: settings.default_variant.clone(),
            variant_highest: settings.default_variant_highest,
            agent: settings.default_agent.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ModelCacheDoc {
    models: Vec<ModelInfo>,
}

fn default_settings() -> AppSettings {
    AppSettings::default()
}

/// Validate a JSON settings value as a complete current snapshot. Used by the
/// read-only doctor to report parse/schema/value errors without writing.
pub fn validate_settings_value(value: &serde_json::Value) -> Result<AppSettings, String> {
    let candidate: AppSettings =
        serde_json::from_value(value.clone()).map_err(|error| format!("settings: {error}"))?;
    normalize_settings(candidate, &HarnessRegistry::builtin())
        .map_err(|message| format!("settings: {message}"))
}

/// Normalize harness rows/defaults and validate the value ranges the runtime
/// relies on. Mutates only the caller's candidate; persistence happens only
/// after this returns `Ok`.
pub(super) fn normalize_settings(
    mut settings: AppSettings,
    registry: &HarnessRegistry,
) -> Result<AppSettings, String> {
    settings.normalize_harnesses_for(registry);
    validate_range(
        "auto_allow_default_min_seconds",
        "auto_allow_default_max_seconds",
        settings.auto_allow_default_min_seconds,
        settings.auto_allow_default_max_seconds,
    )?;
    validate_range(
        "auto_allow_away_min_seconds",
        "auto_allow_away_max_seconds",
        settings.auto_allow_away_min_seconds,
        settings.auto_allow_away_max_seconds,
    )?;
    for (name, hour) in [
        ("workday_start_hour", settings.workday_start_hour),
        ("lunch_start_hour", settings.lunch_start_hour),
        ("lunch_end_hour", settings.lunch_end_hour),
        ("off_hours_start_hour", settings.off_hours_start_hour),
    ] {
        if !(0..=24).contains(&hour) {
            return Err(format!("{name} must be between 0 and 24"));
        }
    }
    if !(0..=100).contains(&settings.notifications.sound_volume) {
        return Err("notifications.sound_volume must be between 0 and 100".into());
    }
    if settings.sidebar_chats_per_workspace < 1 {
        return Err("sidebar_chats_per_workspace must be at least 1".into());
    }
    if settings.server_idle_stop_minutes < 0 {
        return Err("server_idle_stop_minutes must be at least 0".into());
    }
    Ok(settings)
}

fn validate_range(min_name: &str, max_name: &str, min: i64, max: i64) -> Result<(), String> {
    if min < 0 {
        return Err(format!("{min_name} must be at least 0"));
    }
    if max < min {
        return Err(format!("{max_name} must be at least {min_name}"));
    }
    Ok(())
}

/// Read settings without ever rewriting or moving the file. A missing,
/// corrupt, unsupported, newer or semantically invalid document reads as
/// defaults and stays untouched; a current valid document is normalized in
/// memory only (the next explicit save persists the normalized shape and
/// carries unknown keys forward).
pub(super) fn load_settings_file(path: &Path, registry: &HarnessRegistry) -> AppSettings {
    let store = Store::<AppSettings>::new(path.to_path_buf()).preserving_unknown();
    match store.load() {
        Ok(settings) => match normalize_settings(settings, registry) {
            Ok(settings) => settings,
            Err(message) => {
                tracing::warn!(
                    "{} has invalid settings ({message}); leaving it alone, using defaults",
                    path.display()
                );
                default_settings()
            }
        },
        Err(error) => {
            tracing::warn!(
                "{} could not be read as current settings ({error}); leaving it alone, using defaults",
                path.display()
            );
            default_settings()
        }
    }
}

/// Atomically save a validated settings document. A temp file is created
/// owner-only in the target folder and renamed over the target; a document
/// written by a newer build is refused and left untouched; unknown
/// top-level/nested keys in a current-schema file are carried forward.
pub(super) fn save_settings_file(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let value = serde_json::to_value(settings)
        .map_err(|error| format!("settings could not be serialized: {error}"))?;
    write_versioned_json(path, value, true, "settings")
}

fn normalize_model_entries(models: &[ModelInfo]) -> Vec<ModelInfo> {
    let mut entries: Vec<ModelInfo> = Vec::with_capacity(models.len());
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
    entries
}

/// Read the current-schema model cache. Missing, corrupt, unsupported or newer
/// files read empty and stay untouched.
pub(super) fn load_model_cache_file(path: &Path) -> Vec<ModelInfo> {
    let store = Store::<ModelCacheDoc>::new(path.to_path_buf());
    match store.load() {
        Ok(cache) => normalize_model_entries(&cache.models),
        Err(error) => {
            tracing::warn!(
                "{} could not be read as the current model cache ({error}); leaving it alone, using no models",
                path.display()
            );
            Vec::new()
        }
    }
}

/// Atomically write a normalized current-schema model cache. Invalid entries
/// (empty keys, parser placeholders, duplicates within a harness) are filtered
/// exactly as the legacy writer did; the cache is left off unknown-key
/// preservation because it is regenerable. The runtime owner deliberately
/// writes an empty cache as a valid current-schema document when normalization
/// or an empty refresh leaves nothing (the in-memory snapshot follows the
/// written cache); the app's legacy helper keeps its skip-empty behavior.
pub(super) fn save_model_cache_file(
    path: &Path,
    models: &[ModelInfo],
) -> Result<Vec<ModelInfo>, String> {
    let entries = normalize_model_entries(models);
    let document = ModelCacheDoc {
        models: entries.clone(),
    };
    let value = serde_json::to_value(&document)
        .map_err(|error| format!("model cache could not be serialized: {error}"))?;
    write_versioned_json(path, value, false, "model cache")?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_rejects_negative_ranges_and_out_of_range_hours() {
        let settings = AppSettings {
            auto_allow_default_min_seconds: -1,
            ..AppSettings::default()
        };
        assert!(normalize_settings(settings, &HarnessRegistry::builtin()).is_err());

        let settings = AppSettings {
            auto_allow_away_min_seconds: 30,
            auto_allow_away_max_seconds: 10,
            ..AppSettings::default()
        };
        assert!(normalize_settings(settings, &HarnessRegistry::builtin()).is_err());

        let settings = AppSettings {
            lunch_start_hour: 25,
            ..AppSettings::default()
        };
        assert!(normalize_settings(settings, &HarnessRegistry::builtin()).is_err());

        let mut settings = AppSettings::default();
        settings.notifications.sound_volume = 101;
        assert!(normalize_settings(settings, &HarnessRegistry::builtin()).is_err());
    }

    #[test]
    fn model_entry_normalization_filters_placeholders_and_duplicates() {
        let model = |key: &str, harness: &str| ModelInfo {
            key: key.into(),
            harness: HarnessId::new(harness),
            variants: vec!["high".into()],
            context_limit: 10,
        };
        let entries = normalize_model_entries(&[
            model(" opencode/x ", "opencode"),
            model("", "opencode"),
            model("(parser)", "opencode"),
            model("opencode/x", "opencode"),
            model("opencode/x", "opencode-v2"),
        ]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "opencode/x");
        assert_eq!(entries[0].harness, HarnessId::new("opencode"));
        assert_eq!(entries[1].harness, HarnessId::new("opencode-v2"));
    }
}
