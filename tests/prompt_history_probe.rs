//! The composer's ↑ history lives in an append-only JSONL log
//! (`~/.warp/agent/prompt_history.jsonl`), one JSON string per line, never in
//! `ui.json`. The probe drives the real store and the real files:
//!
//! - sends append one line each and never rewrite `ui.json`, whose pins,
//!   favorites and workspaces stay intact;
//! - a restart seeds recall from the log;
//! - oversized entries are skipped (not truncated), and entry-count and total
//!   character caps drop the oldest entries and compact the log;
//! - a legacy `ui.json` `prompt_history` migrates into the log, and the legacy
//!   `prompt_history`/`deleted_sessions` keys are removed while unknown keys
//!   survive;
//! - loading prunes `harness_by_session` to sessions still referenced.
//!
//! Unsupported, newer or corrupt `ui.json` documents are left untouched; those
//! are covered by the `UiState::load` unit tests in `src/settings.rs`.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::TestAppContext;
use std::path::PathBuf;
use warp_agent::store::Store;

const ENTRY_MAX: usize = 8192;
const TOTAL_MAX: usize = 131072;

/// `~/.warp/agent` under the guard's scratch home.
fn agent_dir(home: &HomeGuard) -> PathBuf {
    home.home.join(".warp").join("agent")
}

/// `~/.warp/agent/ui.json` under the guard's scratch home.
fn ui_json(home: &HomeGuard) -> PathBuf {
    agent_dir(home).join("ui.json")
}

/// `~/.warp/agent/prompt_history.jsonl` under the guard's scratch home.
fn history_jsonl(home: &HomeGuard) -> PathBuf {
    agent_dir(home).join("prompt_history.jsonl")
}

fn read_ui(home: &HomeGuard) -> serde_json::Value {
    let path = ui_json(home);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

/// Writes `ui.json` by hand, creating the app folder: the shape an older build
/// (or a hand edit) leaves behind.
fn write_ui(home: &HomeGuard, value: serde_json::Value) {
    let path = ui_json(home);
    std::fs::create_dir_all(path.parent().unwrap()).expect("app folder");
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).expect("write ui.json");
}

fn read_history_lines(home: &HomeGuard) -> Vec<String> {
    let path = history_jsonl(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => panic!("read {}: {err}", path.display()),
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<String>(line)
                .unwrap_or_else(|err| panic!("line is not a JSON string ({err}): {line}"))
        })
        .collect()
}

/// Writes `prompt_history.jsonl` by hand, one JSON string per line.
fn write_history(home: &HomeGuard, entries: &[String]) {
    let path = history_jsonl(home);
    std::fs::create_dir_all(path.parent().unwrap()).expect("app folder");
    let mut text = String::new();
    for entry in entries {
        text.push_str(&serde_json::to_string(entry).unwrap());
        text.push('\n');
    }
    std::fs::write(&path, text).expect("write prompt_history.jsonl");
}

fn workspace_folder(home: &HomeGuard) -> String {
    let folder = home.home.join("workspace");
    std::fs::create_dir_all(&folder).expect("workspace folder");
    folder.to_string_lossy().to_string()
}

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

/// Sends `prompt` through the real composer path of a fresh draft in the
/// selected workspace. The workspace's server is marked running first, because
/// a draft whose server is down parks the send instead of recording it.
fn send(store: &gpui::Entity<Store>, cx: &mut TestAppContext, prompt: &str) {
    store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = prompt.to_string();
        }
        store.send_from_tile(&key, cx);
    });
}

fn history_count(store: &gpui::Entity<Store>, cx: &mut TestAppContext) -> usize {
    store.read_with(cx, |store, _| store.prompt_history_count())
}

fn peek(store: &gpui::Entity<Store>, cx: &mut TestAppContext, steps_from_end: usize) -> String {
    store.read_with(cx, |store, _| store.peek_prompt_history(steps_from_end))
}

#[gpui_kit::gpui::test]
fn sends_append_jsonl_lines_and_a_restart_reads_them_back(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-restart");
    init(cx);
    let folder = workspace_folder(&home);

    // a pin and a star first: the same document must still carry them after
    // the history's own writes
    {
        let store = home.attach(cx);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            store.toggle_workspace_favorite(&folder, cx);
            store.toggle_pin("probe-chat", cx);
        });
    }

    let store = home.attach(cx);
    assert_eq!(history_count(&store, cx), 0);
    assert!(
        !history_jsonl(&home).exists(),
        "loading an empty history does not create the log"
    );

    send(&store, cx, "first prompt");
    let after_first = std::fs::read_to_string(history_jsonl(&home)).expect("log after one send");
    assert_eq!(read_history_lines(&home), vec!["first prompt"]);

    send(&store, cx, "second prompt");
    let after_second = std::fs::read_to_string(history_jsonl(&home)).expect("log after two sends");
    assert!(
        after_second.starts_with(&after_first),
        "a send appends to the log instead of rewriting it: {after_second:?}"
    );

    send(&store, cx, "third prompt");
    assert_eq!(
        history_count(&store, cx),
        3,
        "three sends record three prompts"
    );
    assert_eq!(
        peek(&store, cx, 0),
        "third prompt",
        "the newest prompt is the last entry"
    );
    assert_eq!(
        read_history_lines(&home),
        vec!["first prompt", "second prompt", "third prompt"],
        "the JSONL log holds one JSON string per send, oldest first"
    );

    let persisted = read_ui(&home);
    assert!(
        persisted.get("prompt_history").is_none(),
        "ui.json no longer carries prompt_history: {persisted}"
    );
    assert_eq!(
        persisted["favorites"][&folder], true,
        "the favorite survives: {persisted}"
    );
    assert_eq!(
        persisted["pins"]["probe-chat"], true,
        "the pin survives: {persisted}"
    );
    assert!(
        persisted["workspaces"]
            .as_array()
            .is_some_and(|workspaces| workspaces
                .iter()
                .any(|workspace| workspace["path"] == folder.as_str())),
        "the workspace list is still in the document: {persisted}"
    );

    // drop the store, then build a new one under the same HOME
    drop(store);
    let reopened = home.attach(cx);
    assert_eq!(
        history_count(&reopened, cx),
        3,
        "a restart seeds recall from the JSONL log"
    );
    assert_eq!(
        peek(&reopened, cx, 0),
        "third prompt",
        "↑ on a fresh store recalls the last prompt of the previous run"
    );
    assert_eq!(
        peek(&reopened, cx, 2),
        "first prompt",
        "the oldest prompt is still index 2 from the end"
    );
    reopened.read_with(cx, |store, _| {
        assert_eq!(
            store.ui.favorites.get(&folder),
            Some(&true),
            "the favorite is still there after the restart"
        );
        assert_eq!(
            store.ui.pins.get("probe-chat"),
            Some(&true),
            "the pin is still there after the restart"
        );
    });
}

#[gpui_kit::gpui::test]
fn a_file_written_before_prompt_history_still_loads(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-legacy");
    let folder = workspace_folder(&home);
    init(cx);

    // no `prompt_history` key, exactly what the previous build wrote
    write_ui(
        &home,
        serde_json::json!({
            "schema_version": 1,
            "pins": {"legacy-chat": true},
            "favorites": {&folder: true},
            "workspaces": [{"path": &folder, "sessions": [], "active_session": null,
                            "open_sessions": [], "collapsed": false}],
            "active_workspace": &folder,
        }),
    );

    let store = home.attach(cx);
    assert_eq!(
        history_count(&store, cx),
        0,
        "an older file has no history yet"
    );
    store.read_with(cx, |store, _| {
        assert_eq!(store.ui.pins.get("legacy-chat"), Some(&true));
        assert_eq!(store.ui.favorites.get(&folder), Some(&true));
    });
    assert!(
        !history_jsonl(&home).exists(),
        "loading a legacy file with no history creates no log"
    );

    send(&store, cx, "the first prompt after the upgrade");
    assert_eq!(
        read_history_lines(&home),
        vec!["the first prompt after the upgrade"]
    );
    let persisted = read_ui(&home);
    assert!(persisted.get("prompt_history").is_none());
    assert_eq!(persisted["pins"]["legacy-chat"], true);
    assert_eq!(persisted["favorites"][&folder], true);
}

#[gpui_kit::gpui::test]
fn legacy_ui_history_migrates_into_jsonl_and_legacy_keys_are_removed(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-migrate");
    let folder = workspace_folder(&home);
    init(cx);

    let oversize = "x".repeat(ENTRY_MAX + 1);
    write_ui(
        &home,
        serde_json::json!({
            "schema_version": 1,
            "pins": {"legacy-chat": true},
            "favorites": {&folder: true},
            "workspaces": [{"path": &folder, "sessions": [], "active_session": null,
                            "open_sessions": [], "collapsed": false}],
            "active_workspace": &folder,
            "deleted_sessions": ["ses_gone"],
            "future_field": {"kept": true},
            "prompt_history": [
                "old one",
                "old two",
                "old one",
                oversize,
                "old three"
            ],
        }),
    );

    let store = home.attach(cx);
    assert_eq!(history_count(&store, cx), 3);
    assert_eq!(peek(&store, cx, 0), "old three");
    assert_eq!(peek(&store, cx, 2), "old two");
    assert_eq!(
        read_history_lines(&home),
        vec!["old two", "old one", "old three"],
        "the filtered legacy tail seeds the log once"
    );

    let persisted = read_ui(&home);
    assert!(
        persisted.get("prompt_history").is_none(),
        "prompt_history is removed from ui.json: {persisted}"
    );
    assert!(
        persisted.get("deleted_sessions").is_none(),
        "deleted_sessions is removed from ui.json: {persisted}"
    );
    assert_eq!(persisted["pins"]["legacy-chat"], true);
    assert_eq!(persisted["favorites"][&folder], true);
    assert_eq!(
        persisted["future_field"],
        serde_json::json!({"kept": true}),
        "other unknown keys survive the cleanup"
    );

    // the next send only appends; the legacy keys never come back
    send(&store, cx, "a new prompt");
    assert_eq!(
        read_history_lines(&home),
        vec!["old two", "old one", "old three", "a new prompt"]
    );
    let after_send = read_ui(&home);
    assert!(after_send.get("prompt_history").is_none());
    assert!(after_send.get("deleted_sessions").is_none());
    assert_eq!(
        after_send["future_field"],
        serde_json::json!({"kept": true})
    );
}

#[gpui_kit::gpui::test]
fn migration_does_not_overwrite_an_existing_log(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-existing-log");
    init(cx);
    write_history(&home, &["existing entry".to_string()]);
    write_ui(
        &home,
        serde_json::json!({
            "schema_version": 1,
            "pins": {"legacy-chat": true},
            "deleted_sessions": ["ses_gone"],
            "prompt_history": ["legacy entry"],
        }),
    );

    let store = home.attach(cx);
    assert_eq!(history_count(&store, cx), 1);
    assert_eq!(peek(&store, cx, 0), "existing entry");
    assert_eq!(
        read_history_lines(&home),
        vec!["existing entry"],
        "a non-empty log is not reseeded from the legacy keys"
    );
    let persisted = read_ui(&home);
    assert!(persisted.get("prompt_history").is_none());
    assert!(persisted.get("deleted_sessions").is_none());
    assert_eq!(persisted["pins"]["legacy-chat"], true);
}

#[gpui_kit::gpui::test]
fn oversized_entries_are_skipped_entirely(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-oversize");
    init(cx);
    let store = home.attach(cx);

    send(&store, cx, "short prompt");
    send(&store, cx, &"x".repeat(ENTRY_MAX + 1));
    assert_eq!(
        history_count(&store, cx),
        1,
        "an over-length prompt is skipped, not truncated"
    );
    assert_eq!(
        read_history_lines(&home),
        vec!["short prompt"],
        "the over-length prompt never reaches the log"
    );

    let at_limit = "y".repeat(ENTRY_MAX);
    send(&store, cx, &at_limit);
    assert_eq!(history_count(&store, cx), 2, "exactly the limit is kept");
    assert_eq!(peek(&store, cx, 0), at_limit);
    assert_eq!(
        read_history_lines(&home),
        vec!["short prompt".to_string(), at_limit]
    );
}

#[gpui_kit::gpui::test]
fn entry_count_cap_compacts_the_log_and_duplicates_move_to_the_newest(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-count-cap");
    init(cx);
    let seeded: Vec<String> = (0..100).map(|i| format!("prompt {i}")).collect();
    write_history(&home, &seeded);

    let store = home.attach(cx);
    assert_eq!(history_count(&store, cx), 100);
    assert_eq!(
        read_history_lines(&home),
        seeded,
        "a clean log is not rewritten"
    );

    send(&store, cx, "prompt 100");
    assert_eq!(history_count(&store, cx), 100, "the count cap holds");
    assert_eq!(peek(&store, cx, 0), "prompt 100");
    let after_overflow = read_history_lines(&home);
    assert_eq!(after_overflow.len(), 100, "the log is compacted to the cap");
    assert_eq!(after_overflow.first().map(String::as_str), Some("prompt 1"));
    assert_eq!(
        after_overflow.last().map(String::as_str),
        Some("prompt 100")
    );

    // an exact repeat moves to the end instead of appearing twice
    send(&store, cx, "prompt 50");
    assert_eq!(history_count(&store, cx), 100);
    assert_eq!(peek(&store, cx, 0), "prompt 50");
    let after_repeat = read_history_lines(&home);
    assert_eq!(after_repeat.len(), 100, "the repeat is compacted away");
    assert_eq!(
        after_repeat
            .iter()
            .filter(|entry| *entry == "prompt 50")
            .count(),
        1,
        "the log has no duplicate line"
    );
    assert_eq!(
        after_repeat.last().map(String::as_str),
        Some("prompt 50"),
        "the repeated prompt is the newest"
    );
}

#[gpui_kit::gpui::test]
fn hand_edited_log_is_bounded_and_compacted_on_load(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-hand-edited");
    init(cx);
    let mut lines: Vec<String> = (0..150).map(|i| format!("prompt {i}")).collect();
    lines.push("z".repeat(ENTRY_MAX + 1));
    lines.push("prompt 100".to_string());
    let path = history_jsonl(&home);
    std::fs::create_dir_all(path.parent().unwrap()).expect("app folder");
    let mut text = String::new();
    for entry in &lines {
        text.push_str(&serde_json::to_string(entry).unwrap());
        text.push('\n');
    }
    text.push_str("{not json\n\n");
    std::fs::write(&path, text).expect("write hand-edited log");

    let store = home.attach(cx);
    assert_eq!(
        history_count(&store, cx),
        100,
        "150 entries load as the cap"
    );
    assert_eq!(
        peek(&store, cx, 0),
        "prompt 100",
        "the trailing duplicate is the newest occurrence"
    );
    assert_eq!(
        peek(&store, cx, 99),
        "prompt 50",
        "the oldest survivor is the 100th from the end"
    );
    assert!(
        !store.read_with(cx, |store, _| {
            (0..100).any(|step| store.peek_prompt_history(step) == "prompt 49")
        }),
        "the entries past the cap are dropped, not the newest ones"
    );
    let compacted = read_history_lines(&home);
    assert_eq!(
        compacted.len(),
        100,
        "loading compacts the over-cap log: {compacted:?}"
    );
    assert_eq!(compacted.first().map(String::as_str), Some("prompt 50"));
    assert_eq!(
        compacted.last().map(String::as_str),
        Some("prompt 100"),
        "the repeated prompt keeps its newest position"
    );
    assert!(
        compacted
            .iter()
            .all(|entry| entry.chars().count() <= ENTRY_MAX),
        "the over-length line is removed"
    );
    assert_eq!(
        compacted
            .iter()
            .filter(|entry| *entry == "prompt 100")
            .count(),
        1,
        "the duplicate is removed"
    );

    send(&store, cx, "prompt 150");
    let after_send = read_history_lines(&home);
    assert_eq!(after_send.len(), 100, "the write-through keeps the cap");
    assert_eq!(after_send.first().map(String::as_str), Some("prompt 51"));
    assert_eq!(after_send.last().map(String::as_str), Some("prompt 150"));
}

#[gpui_kit::gpui::test]
fn total_char_cap_drops_the_oldest_entries(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-total-cap");
    init(cx);
    let store = home.attach(cx);

    let entry = |index: usize| format!("{index:04}{}", "x".repeat(ENTRY_MAX - 4));
    for index in 0..16 {
        send(&store, cx, &entry(index));
        assert_eq!(
            history_count(&store, cx),
            index + 1,
            "entries below the total cap are kept and appended"
        );
    }
    assert_eq!(
        read_history_lines(&home).len(),
        16,
        "16 entries of 8192 chars reach exactly the total cap"
    );

    send(&store, cx, &entry(16));
    assert_eq!(
        history_count(&store, cx),
        16,
        "the total cap drops the oldest"
    );
    assert_eq!(peek(&store, cx, 0), entry(16));
    assert_eq!(peek(&store, cx, 15), entry(1));
    let lines = read_history_lines(&home);
    assert_eq!(lines.len(), 16, "the log is compacted to the total cap");
    assert_eq!(lines, (1..17).map(entry).collect::<Vec<_>>());
    let total: usize = lines.iter().map(|line| line.chars().count()).sum();
    assert_eq!(total, TOTAL_MAX, "the kept log fits the total char cap");
}

#[gpui_kit::gpui::test]
fn loading_ui_state_prunes_harness_by_session_to_referenced_sessions(cx: &mut TestAppContext) {
    let home = HomeGuard::new("prompt-history-harness-prune");
    let folder = workspace_folder(&home);
    init(cx);
    write_ui(
        &home,
        serde_json::json!({
            "schema_version": 1,
            "pins": {"ref-chat": true, "s_pinned": true},
            "favorites": {&folder: true},
            "workspaces": [{
                "path": &folder,
                "sessions": ["s_session"],
                "open_sessions": ["s_open", "s_draft"],
                "active_session": "s_active",
                "collapsed": false,
            }],
            "active_workspace": &folder,
            "composer_by_session": {
                "s_composer": {"model": "model-a", "variant": "low", "agent": "build"}
            },
            "drafts": {
                "s_draft": "half a prompt",
                "s_pinned": "pinned draft",
                "s_stale_draft": "stale"
            },
            "harness_by_session": {
                "s_session": "opencode-v2",
                "s_open": "opencode",
                "s_active": "opencode",
                "s_composer": "opencode-v2",
                "s_draft": "opencode-v2",
                "s_pinned": "opencode",
                "s_stale_a": "opencode",
                "s_stale_b": "opencode-v2",
            },
        }),
    );

    let store = home.attach(cx);
    store.read_with(cx, |store, _| {
        let kept: Vec<&str> = store
            .ui
            .harness_by_session
            .iter()
            .map(|(session, _)| session.as_str())
            .collect();
        assert_eq!(
            kept,
            vec![
                "s_active",
                "s_composer",
                "s_draft",
                "s_open",
                "s_pinned",
                "s_session"
            ],
            "only sessions referenced by workspaces/composer/drafts survive load"
        );
        assert_eq!(
            store
                .ui
                .harness_by_session
                .get("s_session")
                .map(|h| h.as_str()),
            Some("opencode-v2")
        );
        assert_eq!(
            store
                .ui
                .harness_by_session
                .get("s_composer")
                .map(|h| h.as_str()),
            Some("opencode-v2")
        );
        assert_eq!(store.ui.pins.get("ref-chat"), Some(&true));
        assert_eq!(store.ui.favorites.get(&folder), Some(&true));
        assert_eq!(
            store.ui.drafts.get("s_draft").map(String::as_str),
            Some("half a prompt")
        );
        assert!(
            !store.ui.drafts.contains_key("s_stale_draft"),
            "a stale draft for a deleted session is dropped on load"
        );
        assert_eq!(
            store.ui.drafts.get("s_pinned").map(String::as_str),
            Some("pinned draft"),
            "a pinned session's draft survives without a workspace row"
        );
        assert!(store.ui.composer_by_session.contains_key("s_composer"));
        assert!(
            store
                .ui
                .workspaces
                .iter()
                .any(|workspace| workspace.path == folder
                    && workspace.sessions == vec!["s_session".to_string()])
        );
    });
}
