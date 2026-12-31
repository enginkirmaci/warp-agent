//! The runtime-owned catalog and control paths: MCP names/toggles, slash
//! commands and compact, `@` file lookup, session rename, harness start/stop
//! and agent presets. Every one goes through protocol 4 against the fake CLI
//! door; no legacy store transport is involved.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::TestAppContext;
use serde_json::{Value, json};
use warp_agent::harness::HarnessId;
use warp_agent::store::{ChatItem, Store};

fn harness_requests(door: &client_support::FakeDoor, method: &str) -> Vec<Value> {
    door.requests()
        .into_iter()
        .filter(|frame| frame["cmd"] == "harness" && frame["method"] == method)
        .collect()
}

fn command_requests(door: &client_support::FakeDoor, command: &str) -> Vec<Value> {
    door.requests()
        .into_iter()
        .filter(|frame| frame["cmd"] == command)
        .collect()
}

fn wait_command(
    probe: &HomeGuard,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    command: &str,
    count: usize,
) -> Vec<Value> {
    probe.wait_until(cx, store, &format!("command {command} x{count}"), |_| {
        probe.door.request_count(command) >= count
    });
    command_requests(&probe.door, command)
}

fn wait_requests(
    probe: &HomeGuard,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    method: &str,
    count: usize,
) -> Vec<Value> {
    probe.wait_until(cx, store, &format!("harness {method} x{count}"), |_| {
        harness_requests(&probe.door, method).len() >= count
    });
    harness_requests(&probe.door, method)
}

fn workspace(probe: &HomeGuard) -> String {
    let folder = probe.home.join("work");
    std::fs::create_dir_all(&folder).expect("workspace folder");
    folder.to_string_lossy().to_string()
}

#[gpui::test]
fn mcp_names_and_toggles_route_through_protocol_4(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-mcp");
    probe.door.set_harness_response(
        "mcp_list",
        json!({"servers": [{"name": "github", "status": "connected"}, {"name": "docs", "status": "connected"}]}),
    );
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    probe.wait_until(cx, &store, "the MCP names load", |store| {
        store
            .mcp_names
            .get(&folder)
            .is_some_and(|names| names == &vec!["github".to_string(), "docs".to_string()])
    });
    let listed = harness_requests(&probe.door, "mcp_list");
    assert!(
        listed.iter().any(|frame| {
            frame["params"]["harness"] == "opencode" && frame["params"]["workspace"] == folder
        }),
        "the workspace's names came from the runtime: {listed:?}"
    );

    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("draft")
    });
    // first click disables both configured servers through the harness route
    store.update(cx, |store, cx| store.toggle_mcp(&key, cx));
    let offline = wait_requests(&probe, cx, &store, "mcp_disconnect", 2);
    for name in ["github", "docs"] {
        assert!(
            offline.iter().any(|frame| {
                frame["params"]["name"] == name
                    && frame["params"]["workspace"] == folder
                    && frame["params"]["harness"] == "opencode"
            }),
            "disconnect names {name}: {offline:?}"
        );
    }
    assert!(store.read_with(cx, |store, _| store.mcp_disabled.contains(&folder)));

    // the second click reconnects them
    store.update(cx, |store, cx| store.toggle_mcp(&key, cx));
    let online = wait_requests(&probe, cx, &store, "mcp_connect", 2);
    assert!(
        online
            .iter()
            .any(|frame| frame["params"]["name"] == "github")
    );
    assert!(store.read_with(cx, |store, _| !store.mcp_disabled.contains(&folder)));
}

#[gpui::test]
fn slash_commands_and_compact_route_through_the_runtime_harness_namespace(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-commands");
    probe.door.set_harness_response(
        "commands",
        json!({"commands": [{"name": "review", "description": "Review a change"}]}),
    );
    probe.door.set_harness_response(
        "skills",
        json!({"skills": [{"id": "sk", "name": "deploy", "description": "Deploy"}]}),
    );
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        let key = store.seed_probe_tile(
            &folder,
            "s-1",
            "Chat",
            vec![
                ChatItem::UserMessage {
                    key: 1,
                    text: "hi".into(),
                    created_ms: 0,
                    attachments: Vec::new(),
                },
                ChatItem::AssistantText {
                    key: "a1".into(),
                    text: "previous answer".into(),
                    meta_label: String::new(),
                    created_ms: 1,
                },
            ],
            false,
            cx,
        );
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode");
            tile.selected_model = Some("model-a".into());
        }
        store.refresh_commands(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the command catalog loads", |store| {
        let commands = store.tile_commands(&key);
        commands.iter().any(|command| command.name == "review")
            && commands.iter().any(|command| command.name == "deploy")
    });
    let listed = harness_requests(&probe.door, "commands");
    assert!(
        listed.iter().any(|frame| {
            frame["params"]["harness"] == "opencode"
                && frame["params"]["workspace"] == folder
                && frame["params"]["session"] == "s-1"
        }),
        "the catalog query names harness/workspace/session: {listed:?}"
    );
    assert!(
        harness_requests(&probe.door, "skills").iter().any(|frame| {
            frame["params"]["harness"] == "opencode" && frame["params"]["session"] == "s-1"
        }),
        "skills are asked for through the same call"
    );

    // A listed slash command runs as a tracked, runtime-owned `run-prompt`
    // carrying explicit `command` routing (never raw `harness run_command`,
    // which left the turn without a durable Run/Stop record).
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/review fast".into();
        }
        store.send_from_tile(&key, cx);
    });
    let prompts = wait_command(&probe, cx, &store, "run-prompt", 1);
    assert!(
        prompts.iter().any(|frame| {
            frame["command"]["name"] == "review"
                && frame["command"]["text"] == "fast"
                && frame["session"] == "s-1"
                && frame.get("skill").is_none()
        }),
        "the slash command rides tracked run-prompt with command routing: {prompts:?}"
    );
    assert_eq!(
        harness_requests(&probe.door, "run_command").len(),
        0,
        "no untracked harness run_command call is made"
    );
    // Once the first command's turn settles, a listed skill on OpenCode v1
    // also routes by its skill name through run-prompt `command` (v1's server
    // expands skill templates on /command).
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "completed",
            "owner": "runtime", "harness": "opencode", "session": "s-1",
            "workspace": folder, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode",
            "session": "s-1", "type": "session-status", "data": {"state": "idle"}
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the first command turn is no longer busy",
        |store| !store.is_busy("s-1"),
    );
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/deploy prod".into();
        }
        store.send_from_tile(&key, cx);
    });
    let prompts = wait_command(&probe, cx, &store, "run-prompt", 2);
    assert!(
        prompts.iter().any(|frame| {
            frame["command"]["name"] == "deploy" && frame["command"]["text"] == "prod"
        }),
        "v1 skill routes by its command name on run-prompt command: {prompts:?}"
    );

    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-2", "state": "completed",
            "owner": "runtime", "harness": "opencode", "session": "s-1",
            "workspace": folder, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode",
            "session": "s-1", "type": "session-status", "data": {"state": "idle"}
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the skill turn settled before compact",
        |store| !store.is_busy("s-1"),
    );
    // opencode's compact is app-owned: it goes to the harness compact route
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/compact".into();
        }
        store.send_from_tile(&key, cx);
    });
    let compacted = wait_requests(&probe, cx, &store, "compact", 1);
    assert!(
        compacted
            .iter()
            .any(|frame| frame["params"]["session"] == "s-1"),
        "compact names the session: {compacted:?}"
    );
    assert_eq!(
        probe.door.request_count("run-prompt"),
        2,
        "compact never becomes a prompt (still 2 command run-prompts)"
    );
}

#[gpui::test]
fn opencode_v2_skill_uses_skill_id_and_tracked_run_prompt_while_compact_uses_compact_route(
    cx: &mut TestAppContext,
) {
    let probe = HomeGuard::new("controls-v2-skills");
    probe.door.set_harness_response(
        "commands",
        json!({"commands": [{"name": "review", "description": "Review"}]}),
    );
    probe.door.set_harness_response(
        "skills",
        // `id` differs from `name`: invoking must pass `id` (`sk-deploy`),
        // never the display name (`deploy`), and never `/command`.
        json!({"skills": [{"id": "sk-deploy", "name": "deploy", "description": "Deploy"}]}),
    );
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        let key = store.seed_probe_tile(
            &folder,
            "s-v2",
            "V2 chat",
            vec![ChatItem::UserMessage {
                key: 1,
                text: "hi".into(),
                created_ms: 0,
                attachments: Vec::new(),
            }],
            false,
            cx,
        );
        store
            .settings
            .harnesses
            .get_mut("opencode-v2")
            .expect("opencode-v2 settings row")
            .enabled = true;
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode-v2");
            tile.selected_model = Some("model-a".into());
            tile.items
                .push(std::sync::Arc::new(ChatItem::AssistantText {
                    key: "a1".into(),
                    text: "answer".into(),
                    meta_label: String::new(),
                    created_ms: 1,
                }));
            store
                .ui
                .harness_by_session
                .insert("s-v2".into(), HarnessId::new("opencode-v2"));
        }
        store.refresh_commands(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the v2 catalog loads", |store| {
        let commands = store.tile_commands(&key);
        commands.iter().any(|command| command.name == "deploy")
    });

    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/deploy prod".into();
        }
        store.send_from_tile(&key, cx);
    });
    let prompts = wait_command(&probe, cx, &store, "run-prompt", 1);
    assert!(
        prompts.iter().any(|frame| {
            frame["skill"] == "sk-deploy"
                && frame["skill_text"] == "prod"
                && frame.get("command").is_none()
                && frame["session"] == "s-v2"
                && frame["harness"] == "opencode-v2"
        }),
        "v2 skill run-prompt carries skill id, not display name or command: {prompts:?}"
    );
    assert_eq!(
        harness_requests(&probe.door, "run_command").len(),
        0,
        "a skill never goes to run_command on v2"
    );

    // `/compact` on v2 routes to the real `compact` harness method, not
    // `run_command` (where `compact` is not a registered v2 command).
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "completed",
            "owner": "runtime", "harness": "opencode-v2", "session": "s-v2",
            "workspace": folder, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode-v2",
            "session": "s-v2", "type": "session-status", "data": {"state": "idle"}
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the v2 skill turn settled before compact",
        |store| !store.is_busy("s-v2"),
    );
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/compact".into();
        }
        store.send_from_tile(&key, cx);
    });
    let compacted = wait_requests(&probe, cx, &store, "compact", 1);
    assert!(
        compacted.iter().any(|frame| {
            frame["params"]["session"] == "s-v2" && frame["params"]["harness"] == "opencode-v2"
        }),
        "v2 /compact hits harness compact: {compacted:?}"
    );
    assert_eq!(
        harness_requests(&probe.door, "run_command").len(),
        0,
        "v2 compact never uses run_command"
    );
}

#[gpui::test]
fn file_search_and_rename_route_through_protocol_4(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-files-rename");
    probe
        .door
        .set_harness_response("find_files", json!({"files": ["src/main.rs"]}));
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        // Another open chat in the same workspace runs on a different harness;
        // the @ lookup must use the requesting tile's harness, not the first
        // open tile's backend.
        let other = store.seed_probe_tile(&folder, "s-dsh", "Dsh chat", Vec::new(), false, cx);
        if let Some(tile) = store.tile_by_key_mut(&other) {
            tile.harness = HarnessId::new("dsh");
        }
        if let Some(ws) = store.workspace_by_path_mut(&folder) {
            ws.chats.push(warp_agent::store::SessionItem {
                id: "s-1".into(),
                title: "Chat".into(),
                updated_ms: 1,
                created_ms: 1,
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
        let key = store.seed_probe_tile(&folder, "s-1", "Chat", Vec::new(), false, cx);
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode");
        }
        store
            .ui
            .harness_by_session
            .insert("s-1".into(), HarnessId::new("opencode"));
        store.search_files(&key, "src");
        key
    });
    probe.wait_until(cx, &store, "the file matches land", |store| {
        store
            .file_results_for(&key, "src")
            .is_some_and(|paths| paths == &vec!["src/main.rs".to_string()])
    });
    let searched = harness_requests(&probe.door, "find_files");
    assert!(
        searched.iter().any(|frame| {
            frame["params"]["query"] == "src"
                && frame["params"]["workspace"] == folder
                && frame["params"]["harness"] == "opencode"
        }),
        "the @ lookup names the requesting tile's query/workspace/harness, not the first open tile's: {searched:?}"
    );

    // rename an existing status-listed chat: the title rides harness rename
    store.update(cx, |store, cx| {
        store.begin_rename("s-1", cx);
        store.set_rename_draft("s-1", "Renamed chat".into());
        store.commit_rename("s-1", cx);
    });
    let renamed = wait_requests(&probe, cx, &store, "rename", 1);
    assert!(
        renamed.iter().any(|frame| {
            frame["params"]["session"] == "s-1"
                && frame["params"]["title"] == "Renamed chat"
                && frame["params"]["harness"] == "opencode"
        }),
        "rename names session/title/harness: {renamed:?}"
    );
    let _ = key;
}

#[gpui::test]
fn harness_start_stop_route_through_protocol_4_and_failures_are_named(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-harness");
    let store = probe.attach(cx);
    let attached = HarnessId::new("opencode-v2");
    assert!(
        !store.read_with(cx, |store, _| store.harness_server(&attached).live),
        "the runtime snapshot reports it stopped"
    );

    store.update(cx, |store, cx| store.start_harness(&attached, cx));
    assert!(
        store.read_with(cx, |store, _| store.harness_server(&attached).connecting),
        "the in-flight start reads connecting on the UI thread"
    );
    let started = wait_requests(&probe, cx, &store, "start", 1);
    assert!(
        started
            .iter()
            .any(|frame| frame["params"]["harness"] == "opencode-v2"),
        "start names the harness: {started:?}"
    );
    probe.wait_until(cx, &store, "the harness reports ready", |store| {
        store.harness_server(&attached).live
    });

    store.update(cx, |store, cx| store.stop_harness(&attached, cx));
    let stopped = wait_requests(&probe, cx, &store, "stop", 1);
    assert!(
        stopped
            .iter()
            .any(|frame| frame["params"]["harness"] == "opencode-v2"),
        "stop names the harness: {stopped:?}"
    );
    probe.wait_until(cx, &store, "the harness reports stopped", |store| {
        let view = store.harness_server(&attached);
        !view.live && !view.connecting
    });

    // a runtime refusal is a named failure on the row, never a silent success
    probe
        .door
        .fail_harness("start", "unavailable: service refused to start");
    store.update(cx, |store, cx| store.start_harness(&attached, cx));
    probe.wait_until(cx, &store, "the start failure surfaces", |store| {
        store
            .harness_server(&attached)
            .error
            .as_deref()
            .is_some_and(|error| error.contains("refused to start"))
    });
    assert!(!store.read_with(cx, |store, _| store.harness_server(&attached).live));
}

#[gpui::test]
fn agent_presets_load_on_initial_runtime_attach(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-agents");
    probe.door.set_harness_response(
        "agents",
        json!({"agents": [{"name": "planner", "mode": "primary", "hidden": false}]}),
    );
    let store = probe.attach(cx);
    probe.wait_until(cx, &store, "the presets load", |store| {
        store.agents.iter().any(|agent| agent == "planner")
    });
    let asked = harness_requests(&probe.door, "agents");
    assert!(
        asked
            .iter()
            .any(|frame| frame["params"]["harness"] == "opencode"),
        "the initial snapshot asks for the default harness's presets: {asked:?}"
    );
}

#[gpui::test]
fn draft_slash_commands_create_adopt_then_run_command(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-draft-opencode");
    probe.door.set_harness_response(
        "commands",
        json!({"commands": [{"name": "review", "description": "Review"}]}),
    );
    probe
        .door
        .set_harness_response("skills", json!({"skills": []}));
    probe.door.set_harness_response(
        "create",
        json!({"session": "s-draft", "session_id": "s-draft", "title": "New chat"}),
    );
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile_key().expect("draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode");
        }
        store.refresh_commands(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the draft command catalog loads", |store| {
        store
            .tile_commands(&key)
            .iter()
            .any(|command| command.name == "review")
    });
    assert!(
        harness_requests(&probe.door, "create").is_empty(),
        "a workspace harness lists its commands without creating a session"
    );

    // A listed command on a draft runs via takipli `run-prompt` with no session
    // id yet (the runtime creates and adopts its own runtime-owned session).
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/review fast".into();
        }
        store.send_from_tile(&key, cx);
    });
    let commands = wait_command(&probe, cx, &store, "run-prompt", 1);
    assert!(
        commands.iter().any(|frame| {
            frame["command"]["name"] == "review"
                && frame["command"]["text"] == "fast"
                && frame["session"].is_null()
                && frame["harness"] == "opencode"
                && frame["workspace"] == folder
        }),
        "draft command runs as a tracked run-prompt command: {commands:?}"
    );
    assert_eq!(
        harness_requests(&probe.door, "create").len(),
        0,
        "GUI draft command no longer pre-creates an untracked session via harness create"
    );
    assert_eq!(
        harness_requests(&probe.door, "run_command").len(),
        0,
        "draft command never uses raw harness run_command"
    );

    // Simulate the runtime naming the session for this run; it binds to the
    // open tile so the follow-up sends on the same session.
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "completed",
            "owner": "runtime", "harness": "opencode", "session": "s-draft",
            "workspace": folder, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode",
            "session": "s-draft", "type": "session-status", "data": {"state": "idle"}
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the draft command run names its session",
        |store| {
            store
                .tile_by_key(&key)
                .is_some_and(|tile| tile.session_id.as_deref() == Some("s-draft"))
                && !store.is_busy("s-draft")
        },
    );

    // The adopted session is runtime-owned: a normal follow-up goes through
    // run-prompt on that same session.
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "hello".into();
        }
        store.send_from_tile(&key, cx);
    });
    let prompts = wait_command(&probe, cx, &store, "run-prompt", 2);
    assert!(
        prompts
            .iter()
            .any(|frame| frame["session"] == "s-draft" && frame["prompt"] == "hello"),
        "the follow-up prompts the adopted session: {prompts:?}"
    );

    // An untouched workspace draft still refuses /compact without creating a
    // session.
    let draft_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile_key().expect("second draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode");
            tile.input = "/compact".into();
        }
        store.send_from_tile(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the untouched compact note lands", |store| {
        store.tile_by_key(&draft_key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(
                    item.as_ref(),
                    ChatItem::SystemNote { text, .. } if text.contains("Nothing to compact yet")
                )
            })
        })
    });
    assert_eq!(
        harness_requests(&probe.door, "create").len(),
        0,
        "an untouched opencode draft /compact creates no session"
    );
    assert_eq!(probe.door.request_count("run-prompt"), 2);
}

#[gpui::test]
fn dsh_draft_opens_its_catalog_with_a_created_session_and_runs_compact(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-draft-dsh");
    probe.door.set_harness_response(
        "create",
        json!({"session": "s-dsh", "session_id": "s-dsh", "title": "New chat"}),
    );
    probe.door.set_harness_response(
        "commands",
        json!({"commands": [{"name": "review", "description": "Review"}]}),
    );
    probe
        .door
        .set_harness_response("skills", json!({"skills": []}));
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile_key().expect("dsh draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("dsh");
        }
        store.refresh_commands(&key, cx);
        key
    });
    let created = wait_requests(&probe, cx, &store, "create", 1);
    assert!(
        created.iter().any(|frame| {
            frame["params"]["harness"] == "dsh"
                && frame["params"]["ownership"] == "runtime"
                && frame["params"]["workspace"] == folder
        }),
        "the dsh draft asks for the session its catalog needs: {created:?}"
    );
    let listed = wait_requests(&probe, cx, &store, "commands", 1);
    assert!(
        listed.iter().any(|frame| {
            frame["params"]["harness"] == "dsh"
                && frame["params"]["session"] == "s-dsh"
                && frame["params"]["workspace"] == folder
        }),
        "the dsh catalog is requested on the created session: {listed:?}"
    );
    probe.wait_until(cx, &store, "the dsh catalog lands", |store| {
        store
            .tile_commands(&key)
            .iter()
            .any(|command| command.name == "review")
    });
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("tile");
        assert_eq!(tile.session_id.as_deref(), Some("s-dsh"));
        let ws = store
            .workspaces
            .iter()
            .find(|ws| ws.folder_path() == folder)
            .expect("workspace");
        assert!(ws.chats.iter().any(|chat| chat.id == "s-dsh"));
    });

    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "/compact".into();
        }
        store.send_from_tile(&key, cx);
    });
    let compacted = wait_requests(&probe, cx, &store, "run_command", 1);
    assert!(
        compacted.iter().any(|frame| {
            frame["params"]["session"] == "s-dsh"
                && frame["params"]["command"] == "compact"
                && frame["params"]["text"] == ""
                && frame["params"]["harness"] == "dsh"
        }),
        "dsh /compact runs through the command route on the adopted session: {compacted:?}"
    );
    assert_eq!(
        probe.door.request_count("run-prompt"),
        0,
        "a dsh draft command never becomes a model prompt"
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("tile");
        assert!(
            !tile.items.iter().any(|item| matches!(
                item.as_ref(),
                ChatItem::UserMessage { text, .. } if text == "/compact"
            )),
            "a dsh command must not appear as a model message"
        );
    });
}

#[gpui::test]
fn status_snapshot_hides_subagent_and_disabled_harness_rows_from_the_sidebar(
    cx: &mut TestAppContext,
) {
    let probe = HomeGuard::new("controls-status-lineage");
    let folder = workspace(&probe);
    let snapshot = json!([{
        "path": folder,
        "name": "work",
        "general": false,
        "connected": true,
        "running": 0,
        "sessions": [
            {
                "id": "s-root", "harness": "opencode", "title": "Parent",
                "ownership": "runtime", "running": false,
            },
            {
                "id": "s-child", "harness": "opencode", "title": "Child",
                "ownership": "runtime", "running": false,
                "parent": "s-root", "origin": "subagent", "updated_ms": 20,
            },
            {
                "id": "s-off", "harness": "dsh", "title": "Disabled",
                "ownership": "runtime", "running": false,
            },
        ],
    }]);
    probe.door.set_workspaces(snapshot.clone());
    let store = probe.attach(cx);
    probe.wait_until(cx, &store, "the status snapshot lands", |store| {
        store
            .workspaces
            .iter()
            .any(|workspace| workspace.folder_path() == folder)
    });
    // Disable dsh, then let another authoritative status snapshot land: the
    // disabled harness row must be filtered and pruned.
    store.update(cx, |store, cx| {
        store
            .set_harness_enabled("dsh", false, cx)
            .expect("opencode keeps the app usable");
    });
    let status = json!({
        "event": "status",
        "data": {
            "workspaces": snapshot,
            "harnesses": [],
        },
    });
    probe.push(cx, &store, status);
    probe.wait_until(cx, &store, "the disabled row is pruned", |store| {
        store.workspaces.iter().any(|workspace| {
            workspace.folder_path() == folder
                && workspace.state.sessions == vec!["s-root".to_string()]
        })
    });
    store.read_with(cx, |store, _| {
        let ws = store
            .workspaces
            .iter()
            .find(|workspace| workspace.folder_path() == folder)
            .expect("workspace");
        assert_eq!(ws.chats.len(), 1);
        assert_eq!(ws.chats[0].id, "s-root");
        assert!(
            store.sessions.iter().all(|chat| chat.id == "s-root"),
            "neither the child nor the disabled harness is a sidebar chat: {:?}",
            store.sessions
        );
        let child = store
            .running_agents
            .iter()
            .find(|row| row.session_id == "s-child")
            .expect("the child is tracked in the parent's Agents tree");
        assert!(child.is_subagent);
        assert_eq!(child.parent_session_id.as_deref(), Some("s-root"));
        assert!(
            !store.ui.harness_by_session.contains_key("s-off"),
            "the disabled harness mapping is pruned too"
        );
    });
}

#[gpui::test]
fn an_auto_allow_ask_raises_no_needs_you_notice(cx: &mut TestAppContext) {
    let probe = HomeGuard::new("controls-auto-allow-alert");
    let folder = workspace(&probe);
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.seed_probe_tile(&folder, "s-ask", "Ask chat", Vec::new(), false, cx)
    });
    // The runtime armed the auto-allow countdown before the ask reached the
    // GUI: the card must appear, but Needs you must not fire.
    probe.push(
        cx,
        &store,
        json!({
            "event": "ask",
            "action": "asked",
            "ask": {
                "id": "perm-auto", "kind": "permission", "harness": "opencode",
                "session": "s-ask", "owner_session": "s-ask",
                "directory": folder, "auto_countdown": 5,
                "request": {"kind": "permission", "action": "bash", "resources": ["ls"]},
            },
        }),
    );
    probe.wait_until(cx, &store, "the auto-allow card lands", |store| {
        store.tile_by_key(&key).is_some_and(|tile| {
            tile.items.iter().any(|item| {
                matches!(
                    item.as_ref(),
                    ChatItem::Permission(permission)
                        if permission.id == "perm-auto" && permission.auto_countdown == Some(5)
                )
            })
        })
    });
    store.read_with(cx, |store, _| {
        assert!(
            store.notices.list().is_empty(),
            "an auto-answered ask must not raise Needs you: {:?}",
            store.notices.list()
        );
    });
    // A manual ask does raise the notice: the filter is the countdown, not a
    // blanket silence.
    probe.push(
        cx,
        &store,
        json!({
            "event": "ask",
            "action": "asked",
            "ask": {
                "id": "perm-manual", "kind": "permission", "harness": "opencode",
                "session": "s-ask", "owner_session": "s-ask",
                "directory": folder, "auto_countdown": null,
                "request": {"kind": "permission", "action": "bash", "resources": ["pwd"]},
            },
        }),
    );
    probe.wait_until(cx, &store, "the manual ask notice lands", |store| {
        !store.notices.list().is_empty()
    });
}
