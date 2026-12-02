//! The composer's ↑ history is persisted: every send writes the one global
//! list into `~/.warp/agent/ui.json`, and a new store under the same HOME reads
//! it back. The probe drives the real store and the real files, never a copy
//! of the rule:
//!
//! - three sends, a dropped store and a fresh store keep count and newest;
//! - the file on disk carries the prompts and still carries the keys the
//!   document already had (a star, a pin and the workspaces list);
//! - a `ui.json` written before the field existed still loads;
//! - a hand-edited 150-entry file loads as the newest 100.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::Store;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`. Tests in one binary share the process environment, so the
/// scenarios take turns behind `HOME_LOCK`.
struct HomeGuard {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("warp-agent-probe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        // edition 2024 marks the process environment as unsafe to mutate
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
        }
        Self {
            home,
            old_home,
            old_profile,
        }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.old_profile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// `~/.warp/agent/ui.json` under the guard's scratch home — the exact path the
/// store loads and saves.
fn ui_json(home: &HomeGuard) -> PathBuf {
    home.home.join(".warp").join("agent").join("ui.json")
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
        if let Some(workspace) = store.selected_workspace.clone() {
            store.probe_mark_server_running(&workspace);
        }
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = prompt.to_string();
        }
        store.send_from_tile(&key, cx);
    });
}

fn history_strings(value: &serde_json::Value) -> Vec<String> {
    value["prompt_history"]
        .as_array()
        .unwrap_or_else(|| panic!("prompt_history is not an array: {value}"))
        .iter()
        .map(|entry| entry.as_str().expect("a prompt string").to_string())
        .collect()
}

#[gpui_kit::gpui::test]
fn a_restart_keeps_the_prompt_history_and_the_rest_of_ui_json(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("prompt-history-restart");
    init(cx);
    let folder = workspace_folder(&home);

    // a pin and a star first: the same document must still carry them after
    // the history's own writes
    {
        let store = cx.update(Store::for_probe);
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            store.toggle_workspace_favorite(&folder, cx);
            store.toggle_pin("probe-chat", cx);
        });
    }

    let store = cx.update(Store::for_probe);
    assert_eq!(
        store.read_with(cx, |store, _| store.prompt_history_count()),
        0
    );
    for prompt in ["first prompt", "second prompt", "third prompt"] {
        send(&store, cx, prompt);
    }
    assert_eq!(
        store.read_with(cx, |store, _| store.prompt_history_count()),
        3,
        "three sends record three prompts"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.peek_prompt_history(0)),
        "third prompt",
        "the newest prompt is the last entry"
    );

    // the persisted document really holds the prompts, without waiting for a
    // quit: the send path wrote it
    let persisted = read_ui(&home);
    assert_eq!(
        history_strings(&persisted),
        vec!["first prompt", "second prompt", "third prompt"],
        "ui.json holds the prompts oldest first"
    );
    assert_eq!(
        persisted["favorites"][&folder], true,
        "the favorite survives the history's write-through: {persisted}"
    );
    assert_eq!(
        persisted["pins"]["probe-chat"], true,
        "the pin survives the history's write-through: {persisted}"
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
    let reopened = cx.update(Store::for_probe);
    assert_eq!(
        reopened.read_with(cx, |store, _| store.prompt_history_count()),
        3,
        "a restart reads the three prompts back"
    );
    assert_eq!(
        reopened.read_with(cx, |store, _| store.peek_prompt_history(0)),
        "third prompt",
        "↑ on a fresh store recalls the last prompt of the previous run"
    );
    assert_eq!(
        reopened.read_with(cx, |store, _| store.peek_prompt_history(2)),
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
fn a_file_written_before_the_field_still_loads(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    let store = cx.update(Store::for_probe);
    assert_eq!(
        store.read_with(cx, |store, _| store.prompt_history_count()),
        0,
        "an older file has no history yet"
    );
    store.read_with(cx, |store, _| {
        assert_eq!(store.ui.pins.get("legacy-chat"), Some(&true));
        assert_eq!(store.ui.favorites.get(&folder), Some(&true));
    });

    // the first send upgrades the document instead of failing on the missing
    // key, and keeps what the older file already carried
    send(&store, cx, "the first prompt after the upgrade");
    let persisted = read_ui(&home);
    assert_eq!(
        history_strings(&persisted),
        vec!["the first prompt after the upgrade"]
    );
    assert_eq!(persisted["pins"]["legacy-chat"], true);
    assert_eq!(persisted["favorites"][&folder], true);
}

#[gpui_kit::gpui::test]
fn a_hand_edited_long_history_loads_as_the_newest_hundred(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("prompt-history-cap");
    let folder = workspace_folder(&home);
    init(cx);

    let prompts: Vec<String> = (0..150).map(|index| format!("prompt {index}")).collect();
    write_ui(
        &home,
        serde_json::json!({
            "schema_version": 1,
            "prompt_history": prompts,
            "workspaces": [{"path": &folder, "sessions": [], "active_session": null,
                            "open_sessions": [], "collapsed": false}],
        }),
    );

    let store = cx.update(Store::for_probe);
    assert_eq!(
        store.read_with(cx, |store, _| store.prompt_history_count()),
        100,
        "150 entries load as the cap"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.peek_prompt_history(0)),
        "prompt 149",
        "the newest entry survives the truncation"
    );
    assert_eq!(
        store.read_with(cx, |store, _| store.peek_prompt_history(99)),
        "prompt 50",
        "the oldest survivor is the 100th from the end"
    );
    assert!(
        !store.read_with(cx, |store, _| {
            (0..100).any(|step| store.peek_prompt_history(step) == "prompt 49")
        }),
        "the entries past the cap are dropped, not the newest ones"
    );

    // the next send writes the capped list back, so the file never stays long
    send(&store, cx, "prompt 150");
    let persisted = read_ui(&home);
    let saved = history_strings(&persisted);
    assert_eq!(saved.len(), 100, "the write-through keeps the cap");
    assert_eq!(saved.first().map(String::as_str), Some("prompt 51"));
    assert_eq!(saved.last().map(String::as_str), Some("prompt 150"));
}
