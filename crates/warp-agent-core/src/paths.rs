//! Global per-user locations: the app's own data lives under `~/.warp/agent`
//! — settings.json, ui.json, prompt_history.jsonl, the model cache, the General
//! workspace and the door endpoint — and the rolling logs go to the suite's
//! shared `~/.warp/logs`.

use std::path::PathBuf;
use warpui_kit_platform::paths;

pub struct AppPaths;

impl AppPaths {
    /// The app's own folder, `~/.warp/agent`.
    pub fn config_dir() -> PathBuf {
        paths::app_dir("agent")
    }
    /// The suite's shared logs folder, `~/.warp/logs`.
    pub fn logs_dir() -> PathBuf {
        paths::logs_dir()
    }
    pub fn settings_file() -> PathBuf {
        Self::config_dir().join("settings.json")
    }
    pub fn ui_state_file() -> PathBuf {
        Self::config_dir().join("ui.json")
    }
    /// Append-only JSONL log of composer prompts sent from the GUI, one JSON
    /// string per line, kept out of `ui.json` so a send never rewrites it.
    pub fn prompt_history_file() -> PathBuf {
        Self::config_dir().join("prompt_history.jsonl")
    }
    pub fn models_cache_file() -> PathBuf {
        Self::config_dir().join("cache").join("models.json")
    }
    /// Durable workspaces/session index/run index/idempotency map.
    pub fn runtime_state_file() -> PathBuf {
        Self::config_dir().join("runtime.json")
    }
    /// Per-run durable journal records, one `<run-id>.json` each.
    pub fn runs_dir() -> PathBuf {
        Self::config_dir().join("runs")
    }
    /// The assistant folder: user-editable prompt templates (the prompt
    /// optimizer skill) live here, one file each. General to the app's AI
    /// surface, like Warp Station's assistant folder.
    pub fn assistant_dir() -> PathBuf {
        Self::config_dir().join("assistant")
    }
    /// Cwd of the built-in General workspace: general-purpose chats that belong
    /// to no project folder. The server still needs a directory; this one is ours.
    pub fn general_workspace_path() -> PathBuf {
        Self::config_dir().join("general")
    }
}

/// `path` as an absolute folder, read against this process's directory. Symlinks
/// stay as typed, since a workspace is known by the path the person uses; only
/// a path with `..` is resolved on disk, where its meaning depends on them.
pub fn absolute_folder(path: &std::path::Path) -> std::path::PathBuf {
    let has_parent = path
        .components()
        .any(|part| part == std::path::Component::ParentDir);
    if has_parent && let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_lives_under_the_suite_root() {
        let _lock = crate::test_support::lock_home();
        assert_eq!(AppPaths::config_dir(), paths::suite_root().join("agent"));
        assert_eq!(AppPaths::logs_dir(), paths::suite_root().join("logs"));
        assert!(AppPaths::settings_file().ends_with("settings.json"));
        assert_eq!(
            AppPaths::prompt_history_file(),
            AppPaths::config_dir().join("prompt_history.jsonl")
        );
        assert!(AppPaths::general_workspace_path().ends_with("general"));
        assert_eq!(
            AppPaths::models_cache_file(),
            AppPaths::config_dir().join("cache").join("models.json")
        );
        assert_eq!(
            AppPaths::assistant_dir(),
            AppPaths::config_dir().join("assistant")
        );
    }

    #[test]
    fn a_folder_argument_becomes_absolute_in_the_callers_directory() {
        use std::path::Path;
        let here = std::env::current_dir().expect("cwd");
        assert_eq!(super::absolute_folder(Path::new(".")), here);
        assert_eq!(super::absolute_folder(Path::new("src")), here.join("src"));
        assert_eq!(
            super::absolute_folder(Path::new("src/..")),
            here.canonicalize().expect("cwd on disk")
        );
        assert_eq!(super::absolute_folder(&here), here);
    }
}
