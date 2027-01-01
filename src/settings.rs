//! ui.json (client-side chat state): pins, favorites, workspaces, drafts and
//! window layout. It is a versioned snake_case document at the current schema;
//! an unversioned or older-schema file is unsupported, left untouched and read
//! as defaults. The composer's ↑ prompt history lives beside it in
//! `prompt_history.jsonl` (see [`crate::prompt_history`]); legacy `ui.json`
//! keys `prompt_history` and `deleted_sessions` are migrated/removed once on
//! load of a current-schema document.
//!
//! `AppSettings` and the model cache are core-owned (`warp-agent-core`); they
//! are re-exported here so the app's existing `crate::settings::…` paths keep
//! working through the extraction.

pub use warp_agent_core::settings::{
    AppSettings, ChatLayout, DEFAULT_EXECUTABLE, DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE, HarnessEntry,
    NotificationSettings,
};

use crate::harness::HarnessId;
use crate::paths::AppPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use warpui_kit_platform::config::{Error, KeyMap, Store};
use warpui_kit_platform::io::write_atomically;

/// Whether the document's schema predates this build or is not a versioned
/// object, so the live store cannot read it.
fn unsupported_schema(err: &Error) -> bool {
    matches!(
        err,
        Error::Unversioned | Error::Older { .. } | Error::NotAnObject
    )
}

/// How many durable run ids `ui.json` remembers as already handled. Oldest
/// entries are dropped first; the cap keeps the document bounded while still
/// covering far more completed chats than a person is likely to relaunch past.
pub const HANDLED_RUNS_CAP: usize = 256;

/// Normalizes the persisted handled-run ids: non-empty, no duplicates, oldest
/// entries dropped past [`HANDLED_RUNS_CAP`]. The tail is newest, so a
/// hand-edited oversized file keeps the runs most likely to be checked again.
fn bounded_handled_runs(runs: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut unique: Vec<String> = runs
        .into_iter()
        .rev()
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect();
    unique.reverse();
    if unique.len() > HANDLED_RUNS_CAP {
        unique.drain(..unique.len() - HANDLED_RUNS_CAP);
    }
    unique
}

/// One bound chat's composer picks. The app-wide `model`/`variant`/`agent`
/// fields above are only the seeds for the next new draft; a chat that already
/// has a session restores its own row so another chat's picks cannot rewrite
/// it on relaunch or reattach. Missing fields from an older record fall back
/// to the usual seed/transcript rules.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case", default)]
pub struct SessionComposerChoice {
    pub model: Option<String>,
    pub variant: Option<String>,
    pub agent: Option<String>,
}

/// `ui.json`'s maps carry user keys: session ids under `pins`, `drafts` and
/// `harness_by_session`, folder paths under `favorites`. Keys are opaque; only
/// the top-level fields use snake_case.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct UiState {
    /// The file on disk belongs to another build: never written over.
    #[serde(skip)]
    read_only: bool,
    pub pins: KeyMap<bool>,
    /// Favorite workspace folder paths (the station repos list's star). Chats
    /// are kept by pins, not favorites; the store prunes anything that is not
    /// a workspace path.
    pub favorites: KeyMap<bool>,
    pub workspaces: Vec<WorkspaceState>,
    /// Folders the person removed. The runtime still reports their records, so
    /// this is what keeps them out of the sidebar until they are opened again
    /// or a chat turns up in them.
    pub removed_workspaces: Vec<String>,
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
    ///
    /// This map used to accumulate every session id the profile ever saw, so
    /// [`UiState::load`] prunes it to sessions still referenced by
    /// `workspaces` (sessions, open sessions, active session), pins,
    /// `composer_by_session` or `drafts`; live snapshot pruning continues to
    /// drop rows the runtime reports gone.
    pub harness_by_session: KeyMap<HarnessId>,
    /// Session id → the composer's chosen model, variant and agent. Restored
    /// when a bound chat's tile is reopened after a relaunch or reattach.
    pub composer_by_session: KeyMap<SessionComposerChoice>,
    /// Durable run ids whose terminal outcome was already applied to this
    /// profile: a live terminal run-state observed while attached, or a
    /// recovered-result note consumed after attach/relaunch. Oldest first,
    /// capped at [`HANDLED_RUNS_CAP`] and normalized on load. Seeding the
    /// runtime's seen set from this is what keeps a viewed result from being
    /// announced again as `Recovered result from run …` on the next launch.
    #[serde(default)]
    pub handled_runs: Vec<String>,
}

impl UiState {
    /// Session ids a workspace currently lists, plus every pinned session:
    /// pins are an explicit "keep this" choice and are never subject to the
    /// pruning rules applied to stale presentation rows.
    fn referenced_sessions(&self) -> std::collections::BTreeSet<String> {
        let mut referenced: std::collections::BTreeSet<String> =
            self.pins.keys().cloned().collect();
        for workspace in &self.workspaces {
            referenced.extend(workspace.sessions.iter().cloned());
            referenced.extend(workspace.open_sessions.iter().cloned());
            if let Some(active) = &workspace.active_session {
                referenced.insert(active.clone());
            }
        }
        referenced
    }

    /// Drops drafts whose session is no longer referenced by any workspace
    /// (deleted chats). `persist_drafts` already applies this rule on save;
    /// doing it on load also removes stale rows written by older builds.
    fn prune_stale_drafts(&mut self) {
        let referenced = self.referenced_sessions();
        self.drafts
            .retain(|session, _| referenced.contains(session));
    }

    /// Prunes `harness_by_session` to session ids something still references:
    /// a workspace's sessions, open sessions or active session, a composer
    /// choice, or a draft. Live snapshot reconciliation keeps pruning rows the
    /// runtime reports gone; this bounds the rest at load.
    fn prune_harness_by_session(&mut self) {
        let mut referenced = self.referenced_sessions();
        referenced.extend(self.composer_by_session.keys().cloned());
        referenced.extend(self.drafts.keys().cloned());
        self.harness_by_session
            .retain(|session, _| referenced.contains(session));
    }

    pub fn load() -> Self {
        let path = AppPaths::ui_state_file();
        let store = Store::<UiState>::new(path.clone()).preserving_unknown();
        match store.load() {
            Ok(mut ui) => {
                ui.handled_runs = bounded_handled_runs(std::mem::take(&mut ui.handled_runs));
                ui.prune_stale_drafts();
                ui.prune_harness_by_session();
                migrate_legacy_prompt_history(&path);
                ui
            }
            Err(err @ Error::Newer { .. }) => {
                tracing::warn!(
                    "{} was written by a newer build ({err}); leaving it alone",
                    path.display()
                );
                Self::read_only()
            }
            Err(err) if unsupported_schema(&err) => {
                tracing::warn!(
                    "{} has an unsupported schema ({err}); leaving it alone, using defaults",
                    path.display()
                );
                Self::read_only()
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

    /// Records one durable run id as handled. Returns true when the persisted
    /// list changed (new id), false for an id already remembered or empty.
    pub fn remember_handled_run(&mut self, run: &str) -> bool {
        if run.is_empty() || self.handled_runs.iter().any(|known| known == run) {
            return false;
        }
        self.handled_runs.push(run.to_string());
        if self.handled_runs.len() > HANDLED_RUNS_CAP {
            let excess = self.handled_runs.len() - HANDLED_RUNS_CAP;
            self.handled_runs.drain(..excess);
        }
        true
    }

    /// Defaults standing in for a document this build must not touch.
    fn read_only() -> Self {
        Self {
            read_only: true,
            ..Self::default()
        }
    }

    pub fn save(&self) {
        if self.read_only {
            return;
        }
        if let Err(err) = Store::<UiState>::new(AppPaths::ui_state_file())
            .preserving_unknown()
            .save(self)
        {
            tracing::warn!("could not save ui state: {err}");
        }
    }
}

/// Migrates a current-schema `ui.json`'s legacy `prompt_history` into the
/// JSONL log (only when that log is absent or has no entries) and removes the
/// legacy/dead top-level keys `prompt_history` and `deleted_sessions`
/// atomically, keeping every other key (unknown ones included). Called only
/// after the kit store parsed the file as the current schema; an unsupported,
/// newer or corrupt document is never touched.
fn migrate_legacy_prompt_history(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(mut document) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(object) = document.as_object_mut() else {
        return;
    };
    if let Some(legacy) = object
        .get("prompt_history")
        .and_then(|value| value.as_array())
    {
        let entries: Vec<String> = legacy
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_string))
            .collect();
        // Seed before removing the key: a crash between the two writes leaves
        // the log populated, so the next load skips seeding and only removes.
        crate::prompt_history::seed_from_legacy(&AppPaths::prompt_history_file(), entries);
    }
    let removed_history = object.remove("prompt_history").is_some();
    let removed_deleted = object.remove("deleted_sessions").is_some();
    if !removed_history && !removed_deleted {
        return;
    }
    match serde_json::to_string_pretty(&document) {
        Ok(text) => {
            if let Err(err) = write_atomically(path, &text) {
                tracing::warn!(
                    "could not remove legacy keys from {}: {err:#}",
                    path.display()
                );
            }
        }
        Err(err) => {
            tracing::warn!("could not rewrite {}: {err}", path.display());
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
                "harness_by_session": {"ses_HARNESS": "opencode-v2"},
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
            Some(&HarnessId::new("opencode-v2"))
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
    /// load reads defaults and leaves it untouched; newer or wrongly-typed
    /// documents are left untouched too, legacy keys included. None of them
    /// seeds the prompt-history log.
    #[test]
    fn an_unsupported_ui_file_is_ignored_and_left_untouched() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        for document in [
            r#"{"Pins":{"ses_old":true},"Workspaces":[]}"#,
            r#"{"schema_version":0,"pins":{"ses_old":true}}"#,
            r#"{"prompt_history":["unversioned"],"deleted_sessions":["s"],"pins":{}}"#,
            r#"{"schema_version":2,"prompt_history":["newer"],"deleted_sessions":["s"]}"#,
            r#"{"schema_version":0,"prompt_history":["older"],"deleted_sessions":["s"]}"#,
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
            assert!(
                !AppPaths::prompt_history_file().exists(),
                "an untouched document never seeds the prompt-history log"
            );
        }
    }

    /// A current-schema corrupt document is moved aside to `ui.json.bad` so a
    /// later default save cannot overwrite the only surviving copy, and it
    /// never seeds the prompt-history log.
    #[test]
    fn a_corrupt_ui_file_is_moved_aside_and_does_not_seed_history() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        for document in [
            r#"{"schema_version":1,"pins":{"ses_old":true"#,
            r#"{"schema_version":1,"pins":"not-a-map","prompt_history":["bad"]}"#,
        ] {
            let bad = path.with_extension("json.bad");
            let _ = fs::remove_file(&bad);
            std::fs::write(&path, document).unwrap();

            let ui = UiState::load();
            assert!(ui.pins.is_empty());
            assert!(!path.exists(), "the corrupt document is moved aside");
            assert_eq!(
                std::fs::read_to_string(&bad).unwrap(),
                document,
                "the moved copy stays byte-identical"
            );
            assert!(
                !AppPaths::prompt_history_file().exists(),
                "a corrupt document never seeds the prompt-history log"
            );
        }
    }

    /// A document this build cannot read is somebody else's: it is neither
    /// replaced on load nor by the next save.
    #[test]
    fn a_foreign_ui_state_survives_a_save() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        for foreign in [
            r#"{"schema_version": 999, "pins": {"s": true}}"#,
            r#"{"pins": {"s": true}}"#,
        ] {
            std::fs::write(&path, foreign).expect("foreign document");
            let mut ui = UiState::load();
            assert!(ui.pins.is_empty());
            ui.pins.insert("mine".into(), true);
            ui.save();
            assert_eq!(std::fs::read_to_string(&path).expect("document"), foreign);
        }
    }

    /// A current-schema `ui.json` migrates its legacy `prompt_history` into
    /// the JSONL log, removes `prompt_history` and `deleted_sessions`
    /// atomically, prunes `harness_by_session` to referenced sessions, keeps
    /// unknown keys, and its next `save()` never writes the legacy keys back.
    #[test]
    fn current_ui_state_migrates_history_removes_legacy_keys_and_prunes_harness_map() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        let history = AppPaths::prompt_history_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        let oversize = "x".repeat(crate::prompt_history::PROMPT_HISTORY_ENTRY_MAX_CHARS + 1);
        let document = serde_json::json!({
            "schema_version": 1,
            "pins": {"ses_PIN": true, "s_pinned": true},
            "favorites": {"/mnt/Repo": true},
            "workspaces": [{
                "path": "/mnt/Repo",
                "sessions": ["s_session"],
                "open_sessions": ["s_open", "s_draft"],
                "active_session": "s_active",
                "collapsed": false
            }],
            "composer_by_session": {"s_composer": {"model": "m"}},
            "drafts": {
                "s_draft": "draft text",
                "s_pinned": "pinned draft text",
                "s_stale_draft": "stale"
            },
            "harness_by_session": {
                "s_session": "opencode-v2",
                "s_open": "opencode",
                "s_active": "opencode-v2",
                "s_composer": "opencode-v2",
                "s_draft": "opencode-v2",
                "s_pinned": "opencode",
                "s_stale": "opencode"
            },
            "deleted_sessions": ["ses_gone"],
            "future_key": {"nested": true},
            "prompt_history": ["one", "two", "one", oversize, "three"]
        });
        std::fs::write(&path, serde_json::to_string_pretty(&document).unwrap()).unwrap();

        let ui = UiState::load();
        assert_eq!(
            ui.harness_by_session
                .iter()
                .map(|(session, _)| session.as_str())
                .collect::<Vec<_>>(),
            vec![
                "s_active",
                "s_composer",
                "s_draft",
                "s_open",
                "s_pinned",
                "s_session"
            ],
            "unreferenced harness_by_session rows are pruned on load"
        );
        assert!(
            !serde_json::to_string(&ui)
                .unwrap()
                .contains("prompt_history"),
            "UiState no longer carries a prompt_history field"
        );
        assert_eq!(
            ui.drafts.get("s_draft").map(String::as_str),
            Some("draft text"),
            "a referenced draft survives"
        );
        assert!(
            !ui.drafts.contains_key("s_stale_draft"),
            "a draft for a deleted session is dropped on load"
        );
        assert_eq!(
            ui.drafts.get("s_pinned").map(String::as_str),
            Some("pinned draft text"),
            "a pinned session's draft survives even without a workspace row"
        );

        let log: Vec<String> = std::fs::read_to_string(&history)
            .expect("read migrated log")
            .lines()
            .map(|line| serde_json::from_str::<String>(line).expect("json string line"))
            .collect();
        assert_eq!(log, vec!["two", "one", "three"]);

        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(persisted.get("prompt_history").is_none());
        assert!(persisted.get("deleted_sessions").is_none());
        assert_eq!(persisted["pins"]["ses_PIN"], true);
        assert_eq!(persisted["favorites"]["/mnt/Repo"], true);
        assert_eq!(
            persisted["future_key"],
            serde_json::json!({"nested": true}),
            "unknown keys survive the legacy-key cleanup"
        );

        // The kit store's unknown-key preservation must not write the legacy
        // keys back after the cleanup removed them from the file.
        ui.save();
        let after_save: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after_save.get("prompt_history").is_none());
        assert!(after_save.get("deleted_sessions").is_none());
        assert_eq!(
            after_save["future_key"],
            serde_json::json!({"nested": true}),
            "unknown keys still ride through saves"
        );
        assert_eq!(after_save["pins"]["ses_PIN"], true);
        assert_eq!(after_save["favorites"]["/mnt/Repo"], true);
        let log_after_save: Vec<String> = std::fs::read_to_string(&history)
            .expect("read log")
            .lines()
            .map(|line| serde_json::from_str::<String>(line).expect("json string line"))
            .collect();
        assert_eq!(log_after_save, log, "saving ui.json never touches the log");
    }

    /// A non-empty prompt-history log is the source of truth, so loading a
    /// current-schema `ui.json` that still carries legacy entries only removes
    /// the legacy keys and leaves the log alone.
    #[test]
    fn a_current_log_is_not_reseeded_from_legacy_history() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        let history = AppPaths::prompt_history_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");
        std::fs::write(&history, "\"existing entry\"\n").unwrap();
        std::fs::write(
            &path,
            r#"{"schema_version":1,"prompt_history":["legacy entry"],"deleted_sessions":["s"],"pins":{"ses_OLD":true}}"#,
        )
        .unwrap();

        let ui = UiState::load();
        assert_eq!(ui.pins.get("ses_OLD"), Some(&true));
        assert_eq!(
            std::fs::read_to_string(&history).unwrap(),
            "\"existing entry\"\n",
            "a non-empty log is not overwritten by legacy entries"
        );
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(persisted.get("prompt_history").is_none());
        assert!(persisted.get("deleted_sessions").is_none());
        assert_eq!(persisted["pins"]["ses_OLD"], true);
    }

    #[test]
    fn every_harness_id_value_still_loads() {
        let ui: UiState = serde_json::from_str(
            r#"{
                "harness_by_session": {
                    "ses_one": "opencode",
                    "ses_two": "opencode-v2",
                    "ses_three": "retired-harness"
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
            Some(&HarnessId::new("opencode-v2"))
        );
        assert_eq!(
            ui.harness_by_session.get("ses_three"),
            Some(&HarnessId::new("retired-harness"))
        );
        let settings: AppSettings =
            serde_json::from_str(r#"{"default_harness": "opencode-v2"}"#).unwrap();
        assert_eq!(settings.default_harness, HarnessId::new("opencode-v2"));

        let saved = serde_json::to_string(&ui).unwrap();
        assert!(saved.contains("\"opencode-v2\""));
        assert!(saved.contains("\"retired-harness\""));
    }

    /// The B7 polish fields are additive on the current schema: a file from
    /// before them still deserializes, and the handled-run list stays bounded
    /// newest-last in memory.
    #[test]
    fn polish_fields_default_for_old_documents_and_remember_runs_with_a_cap() {
        let legacy: UiState =
            serde_json::from_str(r#"{"schema_version":1,"pins":{"ses_old":true}}"#).unwrap();
        assert_eq!(legacy.pins.get("ses_old"), Some(&true));
        assert!(legacy.handled_runs.is_empty());
        assert!(legacy.composer_by_session.is_empty());

        let mut ui = UiState::default();
        for index in 0..(HANDLED_RUNS_CAP + 12) {
            assert!(ui.remember_handled_run(&format!("run-{index}")));
        }
        assert_eq!(ui.handled_runs.len(), HANDLED_RUNS_CAP);
        assert_eq!(ui.handled_runs.first().map(String::as_str), Some("run-12"));
        let newest = format!("run-{}", HANDLED_RUNS_CAP + 11);
        assert_eq!(ui.handled_runs.last(), Some(&newest));
        assert!(
            !ui.remember_handled_run(&newest),
            "an already handled run is idempotent"
        );
        assert!(
            !ui.remember_handled_run(""),
            "an empty run id is never stored"
        );
        assert_eq!(ui.handled_runs.len(), HANDLED_RUNS_CAP);

        ui.composer_by_session.insert(
            "ses_Polish".into(),
            SessionComposerChoice {
                model: Some("model-a".into()),
                variant: Some("low".into()),
                agent: Some("build".into()),
            },
        );
        let json = serde_json::to_string(&ui).unwrap();
        assert!(json.contains("\"composer_by_session\""));
        assert!(json.contains("\"handled_runs\""));
        assert!(json.contains("\"ses_Polish\""));
        let round_trip: UiState = serde_json::from_str(&json).unwrap();
        assert_eq!(
            round_trip.composer_by_session.get("ses_Polish"),
            Some(&SessionComposerChoice {
                model: Some("model-a".into()),
                variant: Some("low".into()),
                agent: Some("build".into()),
            })
        );
    }

    /// Loading a schema-1 file keeps opaque per-session keys and bounds an
    /// oversized/hand-edited handled-run list to the newest entries.
    #[test]
    fn ui_state_load_preserves_session_picks_and_bounds_oversized_handled_runs() {
        let _lock = lock_home();
        let _home = HomeGuard::new();
        let path = AppPaths::ui_state_file();
        std::fs::create_dir_all(path.parent().unwrap()).expect("ui folder");

        std::fs::write(
            &path,
            r#"{"schema_version":1,"pins":{"ses_OLD":true},"variant":"high"}"#,
        )
        .unwrap();
        let legacy = UiState::load();
        assert_eq!(legacy.pins.get("ses_OLD"), Some(&true));
        assert_eq!(legacy.variant.as_deref(), Some("high"));
        assert!(legacy.handled_runs.is_empty());
        assert!(legacy.composer_by_session.is_empty());

        let mut oversized = UiState {
            handled_runs: (0..(HANDLED_RUNS_CAP + 20))
                .map(|index| format!("run-{index}"))
                .collect(),
            ..Default::default()
        };
        oversized.composer_by_session.insert(
            "ses_UPPER".into(),
            SessionComposerChoice {
                model: Some("model-a".into()),
                variant: Some("low".into()),
                agent: None,
            },
        );
        Store::<UiState>::new(path.clone())
            .save(&oversized)
            .expect("write oversized ui state");
        let loaded = UiState::load();
        assert_eq!(loaded.handled_runs.len(), HANDLED_RUNS_CAP);
        assert_eq!(
            loaded.handled_runs.first().map(String::as_str),
            Some("run-20")
        );
        let newest = format!("run-{}", HANDLED_RUNS_CAP + 19);
        assert_eq!(loaded.handled_runs.last(), Some(&newest));
        assert_eq!(
            loaded.composer_by_session.get("ses_UPPER"),
            Some(&SessionComposerChoice {
                model: Some("model-a".into()),
                variant: Some("low".into()),
                agent: None,
            })
        );
    }
}
