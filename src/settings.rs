//! ui.json (client-side chat state): pins, favorites, workspaces, drafts and
//! window layout. It is a versioned snake_case document at the current schema;
//! an unversioned or older-schema file is unsupported, left untouched and read
//! as defaults.
//!
//! `AppSettings` and the model cache are core-owned (`warp-agent-core`); they
//! are re-exported here so the app's existing `crate::settings::…` paths keep
//! working through the extraction.

pub use warp_agent_core::settings::{
    AppSettings, ChatLayout, DEFAULT_EXECUTABLE, DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE, HarnessEntry,
    NotificationSettings, load_models_cache, save_models_cache,
};

use crate::harness::HarnessId;
use crate::paths::AppPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use warpui_kit_platform::config::{Error, KeyMap, Store};

/// Whether the document's schema predates this build or is not a versioned
/// object, so the live store cannot read it.
fn unsupported_schema(err: &Error) -> bool {
    matches!(
        err,
        Error::Unversioned | Error::Older { .. } | Error::NotAnObject
    )
}

/// `ui.json`'s maps carry user keys: session ids under `pins`, `drafts` and
/// `harness_by_session`, folder paths under `favorites`. Keys are opaque; only
/// the top-level fields use snake_case.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct UiState {
    pub pins: KeyMap<bool>,
    /// Favorite workspace folder paths (the station repos list's star). Chats
    /// are kept by pins, not favorites; the store prunes anything that is not
    /// a workspace path.
    pub favorites: KeyMap<bool>,
    pub workspaces: Vec<WorkspaceState>,
    pub active_workspace: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub agent: Option<String>,
    pub folder: Option<String>,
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
        let path = AppPaths::ui_state_file();
        let store = Store::<UiState>::new(path.clone()).preserving_unknown();
        match store.load() {
            Ok(ui) => ui,
            Err(err @ Error::Newer { .. }) => {
                tracing::warn!(
                    "{} was written by a newer build ({err}); leaving it alone",
                    path.display()
                );
                Self::default()
            }
            Err(err) if unsupported_schema(&err) => {
                tracing::warn!(
                    "{} has an unsupported schema ({err}); leaving it alone, using defaults",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_support::{HomeGuard, lock_home};

    #[test]
    fn the_current_ui_state_keeps_opaque_map_keys() {
        let ui: UiState = serde_json::from_str(
            r#"{
                "pins": {"ses_UPPER": true},
                "favorites": {"/mnt/Repo": true},
                "drafts": {"ses_DRAFT": "hello"},
                "harness_by_session": {"ses_HARNESS": "dsh"},
                "mcp_disabled_workspaces": ["/mnt/Repo"],
                "workspaces": [{"path": "/mnt/Repo", "sessions": ["ses_UPPER"]}]
            }"#,
        )
        .unwrap();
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
    }

    /// A pre-versioning, older-schema or non-object ui file is unsupported, so
    /// load reads defaults and leaves it untouched.
    #[test]
    fn an_unsupported_ui_file_is_ignored_and_left_untouched() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        for document in [
            r#"{"Pins":{"ses_old":true},"Workspaces":[]}"#,
            r#"{"schema_version":0,"pins":{"ses_old":true}}"#,
            r#"[]"#,
        ] {
            std::fs::write(&path, document).unwrap();
            let ui = UiState::load();
            assert!(ui.pins.is_empty(), "the unsupported file reads as defaults");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                document,
                "the unsupported file is left exactly as it was"
            );
            assert!(
                !path.with_extension("json.bad").exists(),
                "an unsupported file is not moved aside"
            );
        }
    }

    #[test]
    fn every_harness_id_value_still_loads() {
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
}
