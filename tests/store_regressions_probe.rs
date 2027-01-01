//! Regression probes for the multi-chat store fixes:
//!
//! - B3: a bound tile sends follow-ups with its session's own workspace (or
//!   its explicit worktree folder), never the ambient selected workspace; a
//!   rejected `run-prompt` rolls back the optimistic bubble and run state and
//!   leaves one error note.
//! - B4: an untouched draft opened with `+` survives runtime status pushes;
//!   only the explicit restore action prunes leftover untouched drafts.
//! - B5: Enter while a chat is running enqueues a real `QueueEntry`, shows it
//!   on the tile, drains in order on idle, supports steer/edit/remove and
//!   keeps a concurrently refused follow-up queued instead of losing it.
//!
//! Everything runs against the fake protocol-4 door and a scratch HOME; no
//! GUI window, harness process or developer profile is touched.

mod client_support;

use client_support::runtime::RuntimeProbe;
use gpui::TestAppContext;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use warp_agent::store::{ChatItem, Store, WorktreeDraft};

fn dir(probe: &RuntimeProbe, name: &str) -> String {
    let folder = probe.home.join(name);
    std::fs::create_dir_all(&folder).expect("workspace folder");
    folder.to_string_lossy().to_string()
}

fn workspace(path: &str, name: &str, sessions: Value) -> Value {
    json!({
        "path": path,
        "name": name,
        "general": false,
        "connected": true,
        "running": 0,
        "sessions": sessions,
    })
}

fn session(id: &str, title: &str) -> Value {
    json!({
        "id": id,
        "harness": "opencode",
        "title": title,
        "running": false,
        "ownership": "runtime",
    })
}

fn status_event(workspaces: Vec<Value>) -> Value {
    json!({
        "event": "status",
        "data": {
            "workspaces": workspaces,
            "harnesses": [{"id": "opencode", "label": "OpenCode", "enabled": true}],
        },
    })
}

fn harness_status(session_id: &str, state: &str) -> Value {
    json!({
        "event": "harness-event",
        "harness": "opencode",
        "session": session_id,
        "type": "session-status",
        "data": {"state": state},
    })
}

fn run_prompts(probe: &RuntimeProbe) -> Vec<Value> {
    probe
        .door
        .requests()
        .into_iter()
        .filter(|frame| frame["cmd"] == "run-prompt")
        .collect()
}

fn user_texts(store: &Store, key: &str) -> Vec<String> {
    store
        .tile_by_key(key)
        .map(|tile| {
            tile.items
                .iter()
                .filter_map(|item| match item.as_ref() {
                    ChatItem::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn error_notes(store: &Store, key: &str) -> Vec<String> {
    store
        .tile_by_key(key)
        .map(|tile| {
            tile.items
                .iter()
                .filter_map(|item| match item.as_ref() {
                    ChatItem::SystemNote {
                        text,
                        is_error: true,
                        ..
                    } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// B3: selecting beta (for its `+` draft) must not redirect a follow-up sent
/// from the already-open alpha chat into beta's server. An explicit worktree
/// folder on a bound chat still outranks the session mapping.
#[gpui::test]
fn bound_follow_up_routes_to_its_own_workspace_or_worktree(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b3-routing");
    let alpha = dir(&probe, "alpha");
    let beta = dir(&probe, "beta");
    let worktree = dir(&probe, "alpha-worktree");
    probe.door.set_workspaces(json!([
        workspace(&alpha, "alpha", json!([session("s-alpha", "Alpha chat")])),
        workspace(&beta, "beta", json!([])),
    ]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.select_workspace(&beta, cx);
        assert_eq!(store.selected_workspace.as_deref(), Some(beta.as_str()));
        assert!(!store.is_busy("s-alpha"));
        let tile = store.tile_by_key_mut(&key).expect("bound tile");
        tile.input = "continue alpha".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the alpha follow-up reaches run-prompt", |_| {
        probe.door.request_count("run-prompt") >= 1
    });
    let first = run_prompts(&probe)[0].clone();
    assert_eq!(first["prompt"], "continue alpha");
    assert_eq!(first["session"], "s-alpha");
    assert_eq!(
        first["workspace"], alpha,
        "a bound follow-up must use its session's workspace, not selected beta"
    );

    // Finish the first turn, then give the same bound chat an explicit
    // worktree folder. The folder wins over both the global selection and the
    // session's recorded workspace.
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(cx, &store, "the first turn is idle", |store| {
        !store.is_busy("s-alpha")
    });
    store.update(cx, |store, cx| {
        store.select_workspace(&beta, cx);
        let tile = store.tile_by_key_mut(&key).expect("bound tile");
        tile.worktree = Some(WorktreeDraft {
            enabled: true,
            branch: "wt-branch".into(),
            folder: Some(worktree.clone()),
            ..Default::default()
        });
        tile.input = "worktree follow-up".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(
        cx,
        &store,
        "the worktree follow-up reaches run-prompt",
        |_| probe.door.request_count("run-prompt") >= 2,
    );
    let prompts = run_prompts(&probe);
    let second = prompts.last().expect("second run-prompt");
    assert_eq!(second["prompt"], "worktree follow-up");
    assert_eq!(second["session"], "s-alpha");
    assert_eq!(
        second["workspace"], worktree,
        "an explicit worktree folder on a bound tile is the prompt workspace"
    );
}

/// B3: a refused `run-prompt` must not leave the optimistic user bubble, a
/// stuck Running state or two copies of the same error on screen. The message
/// goes back to the composer so the refusal does not swallow it.
#[gpui::test]
fn rejected_follow_up_rolls_back_bubble_running_state_and_duplicate_error(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b3-rollback");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    probe
        .door
        .fail_command("run-prompt", "invalid: workspace refused by test");
    store.update(cx, |store, cx| {
        let tile = store.tile_by_key_mut(&key).expect("bound tile");
        tile.input = "will be refused".into();
        store.send_from_tile(&key, cx);
    });
    // Before the answer lands the optimistic bubble and Running state exist.
    store.read_with(cx, |store, _| {
        assert_eq!(user_texts(store, &key), vec!["will be refused"]);
        assert!(store.is_busy("s-alpha"));
        assert!(
            store
                .tile_by_key(&key)
                .is_some_and(|tile| tile.input.is_empty())
        );
    });
    probe.wait_until(cx, &store, "the rejected prompt is applied", |store| {
        store
            .last_runtime_error
            .as_deref()
            .is_some_and(|error| error.contains("workspace refused by test"))
    });
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(
            user_texts(store, &key).is_empty(),
            "the rejected optimistic user bubble is retracted"
        );
        assert!(
            !store.is_busy("s-alpha"),
            "a refused prompt cannot leave the tile stuck Running"
        );
        assert_eq!(
            tile.input, "will be refused",
            "the unsent message is back in the composer instead of lost"
        );
        let notes = error_notes(store, &key);
        assert_eq!(
            notes.len(),
            1,
            "one refusal leaves exactly one error note, got {notes:?}"
        );
        assert!(
            notes[0].starts_with("Prompt was not accepted:"),
            "the one note names the rejection: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .all(|note| !note.contains("Warp Agent runtime:")),
            "the rejection must not be announced a second time: {notes:?}"
        );
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);
}

/// B4: an untouched beta draft opened with `+` while an alpha chat is bound
/// stays tiled across runtime status pushes; only an explicit restore action
/// prunes untouched leftover drafts.
#[gpui::test]
fn untouched_draft_survives_status_refreshes_and_prunes_only_on_restore_action(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-b4-drafts");
    let alpha = dir(&probe, "alpha");
    let beta = dir(&probe, "beta");
    probe.door.set_workspaces(json!([
        workspace(&alpha, "alpha", json!([session("s-alpha", "Alpha chat")])),
        workspace(&beta, "beta", json!([])),
    ]));
    let store = probe.attach(cx);
    let (bound_key, draft_key) = store.update(cx, |store, cx| {
        let bound = store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx);
        store.save_state();
        store.new_chat_for_workspace(&beta, cx);
        let draft = store.focused_tile_key().expect("new beta draft is focused");
        (bound, draft)
    });
    store.read_with(cx, |store, _| {
        assert!(store.tile_by_key(&bound_key).is_some());
        let draft = store.tile_by_key(&draft_key).expect("beta draft");
        assert!(draft.is_untouched());
        assert_eq!(draft.session_id, None);
        assert_eq!(
            store.selected_workspace.as_deref(),
            Some(beta.as_str()),
            "the draft belongs to the selected beta workspace"
        );
        assert!(
            store.workspaces.iter().any(|ws| ws.folder_path() == alpha
                && ws.state.open_sessions == vec!["s-alpha".to_string()]),
            "the bound alpha chat is recorded as open for restore"
        );
    });

    // Status pushes are periodic and must never treat the brand-new untouched
    // draft as a leftover artifact of restoring the bound chat.
    for _ in 0..3 {
        probe.push(
            cx,
            &store,
            status_event(vec![
                workspace(&alpha, "alpha", json!([session("s-alpha", "Alpha chat")])),
                workspace(&beta, "beta", json!([])),
            ]),
        );
    }
    store.read_with(cx, |store, _| {
        let draft = store
            .tile_by_key(&draft_key)
            .expect("the untouched beta draft survives runtime status refreshes");
        assert!(draft.is_untouched());
        assert!(store.tile_by_key(&bound_key).is_some());
    });

    // Typing into the draft keeps it alive through another push too.
    store.update(cx, |store, _cx| {
        if let Some(tile) = store.tile_by_key_mut(&draft_key) {
            tile.input = "draft in progress".into();
        }
    });
    probe.push(
        cx,
        &store,
        status_event(vec![
            workspace(&alpha, "alpha", json!([session("s-alpha", "Alpha chat")])),
            workspace(&beta, "beta", json!([])),
        ]),
    );
    store.read_with(cx, |store, _| {
        let draft = store.tile_by_key(&draft_key).expect("typed draft survives");
        assert_eq!(draft.input, "draft in progress");
    });

    // The explicit restore action is the one place untouched drafts are
    // cleaned up. Clear the typed text so this draft is untouched again.
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&draft_key) {
            tile.reset_history();
            tile.input.clear();
        }
        assert!(
            store
                .tile_by_key(&draft_key)
                .is_some_and(|tile| tile.is_untouched())
        );
        store.restore_previous_session(cx);
    });
    store.read_with(cx, |store, _| {
        assert!(
            store.tile_by_key(&draft_key).is_none(),
            "an explicit restore prunes leftover untouched drafts"
        );
        assert!(
            store.tile_by_key(&bound_key).is_some(),
            "the bound chat survives the prune"
        );
    });
}

/// B5: Enter while a chat is running parks a real QueueEntry, shows it on the
/// tile, keeps the queued message out of the optimistic transcript, and sends
/// the entries oldest-first as the session goes idle.
#[gpui::test]
fn sending_while_running_enqueues_and_drains_on_idle(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-queue-drain");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });

    store.update(cx, |store, cx| {
        let tile = store.tile_by_key_mut(&key).expect("bound tile");
        tile.input = "first long prompt".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    store.read_with(cx, |store, _| {
        assert!(store.is_busy("s-alpha"));
        assert!(store.queue.is_empty());
        assert_eq!(user_texts(store, &key), vec!["first long prompt"]);
    });

    // Two Enters while the turn runs: queued, visible on the tile, not sent.
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).expect("bound tile").input = "second while busy".into();
        store.send_from_tile(&key, cx);
        store.tile_by_key_mut(&key).expect("bound tile").input = "third while busy".into();
        store.send_from_tile(&key, cx);
    });
    let (second_key, third_key) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(
            store.queue.len(),
            2,
            "both busy sends became QueueEntry rows"
        );
        assert_eq!(store.queue[0].session_id, "s-alpha");
        assert_eq!(store.queue[0].text, "second while busy");
        assert_eq!(store.queue[1].text, "third while busy");
        assert_eq!(
            tile.queue_rows,
            vec![store.queue[0].key, store.queue[1].key],
            "the tile's queue strip reads the real queue keys in order"
        );
        assert_eq!(
            user_texts(store, &key),
            vec!["first long prompt"],
            "a queued prompt waits in the strip, not as an optimistic transcript bubble"
        );
        assert!(
            tile.input.is_empty(),
            "the composer is ready for the next message"
        );
        (store.queue[0].key, store.queue[1].key)
    });
    assert_eq!(
        probe.door.request_count("run-prompt"),
        1,
        "a send while busy does not race the runtime with a second run-prompt"
    );
    assert_ne!(second_key, third_key);

    // First idle drains the oldest queued entry only.
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(cx, &store, "the second prompt drains on idle", |_| {
        probe.door.request_count("run-prompt") == 2
    });
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[1]["prompt"], "second while busy");
    assert_eq!(prompts[1]["session"], "s-alpha");
    assert_eq!(prompts[1]["workspace"], alpha);
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "third while busy");
        assert_eq!(tile.queue_rows, vec![third_key]);
        assert_eq!(
            user_texts(store, &key),
            vec!["first long prompt", "second while busy"]
        );
        assert!(store.is_busy("s-alpha"));
    });

    // The next idle drains the last one and empties the strip.
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(cx, &store, "the third prompt drains on idle", |_| {
        probe.door.request_count("run-prompt") == 3
    });
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[2]["prompt"], "third while busy");
    assert_eq!(prompts[2]["session"], "s-alpha");
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(
            store.queue.is_empty(),
            "queue={:?} rows={:?} users={:?} errors={:?}",
            store
                .queue
                .iter()
                .map(|entry| (entry.text.clone(), entry.key))
                .collect::<Vec<_>>(),
            tile.queue_rows,
            user_texts(store, &key),
            error_notes(store, &key),
        );
        assert!(tile.queue_rows.is_empty());
        assert_eq!(
            user_texts(store, &key),
            vec!["first long prompt", "second while busy", "third while busy"]
        );
    });
}

/// B5: the designed queue actions work on production entries: Steer moves an
/// entry to the front and cancels the running turn, Edit returns it to the
/// composer, Remove deletes only that entry, and the steered prompt drains
/// first when the cancelled turn goes idle.
#[gpui::test]
fn queued_prompt_supports_steer_edit_and_remove(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-actions");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "first".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    // Bind run-1 to the tile so cancel targets the running turn.
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "second".into();
        store.send_from_tile(&key, cx);
        store.tile_by_key_mut(&key).unwrap().input = "third".into();
        store.send_from_tile(&key, cx);
    });
    let (second_key, third_key) = store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 2);
        (store.queue[0].key, store.queue[1].key)
    });

    // Steer the newer entry: it moves to the front of this chat's queue, the
    // strip reorders with it, and the running run-1 is asked to cancel.
    store.update(cx, |store, cx| store.steer_queued(third_key, cx));
    probe.wait_until(cx, &store, "steer cancels the running turn", |_| {
        probe.door.request_count("cancel") == 1
    });
    let cancel = probe
        .door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "cancel")
        .expect("cancel frame");
    assert_eq!(cancel["run"], "run-1");
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(store.queue.len(), 2);
        assert_eq!(store.queue[0].text, "third");
        assert_eq!(store.queue[1].text, "second");
        assert_eq!(tile.queue_rows, vec![third_key, second_key]);
    });

    // The cancelled turn's idle drains the steered entry first.
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(cx, &store, "the steered prompt drains first", |_| {
        probe.door.request_count("run-prompt") == 2
    });
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[1]["prompt"], "third");
    store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "second");
    });

    // Edit pulls "second" back into the composer and drops it from the queue.
    store.update(cx, |store, cx| store.edit_queued(second_key, cx));
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(store.queue.is_empty());
        assert!(tile.queue_rows.is_empty());
        assert_eq!(tile.input, "second");
    });

    // Remove deletes only the named entry; here it is the only one queued.
    store.update(cx, |store, cx| {
        let tile = store.tile_by_key_mut(&key).unwrap();
        tile.input = "fourth".into();
        store.send_from_tile(&key, cx);
    });
    let fourth_key = store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "fourth");
        store.queue[0].key
    });
    store.update(cx, |store, cx| store.remove_queued(fourth_key, cx));
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(store.queue.is_empty());
        assert!(tile.queue_rows.is_empty());
    });
}

/// Stop on a busy session that has no mapped durable run — a running
/// subagent, or a turn the GUI attached to without one — interrupts that
/// session through its harness instead of silently doing nothing.
#[gpui::test]
fn stopping_a_busy_session_without_a_run_interrupts_its_harness(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-stop-runless");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-child", "Child chat")])
    )]));
    let store = probe.attach(cx);
    store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-child", "Child chat", Vec::new(), true, cx);
    });
    store.update(cx, |store, cx| store.stop_running("s-child", cx));
    probe.wait_until(cx, &store, "stop interrupts the harness session", |_| {
        probe
            .door
            .requests()
            .iter()
            .any(|frame| frame["cmd"] == "harness" && frame["method"] == "interrupt")
    });
    let requests = probe.door.requests();
    let interrupt = requests
        .iter()
        .find(|frame| frame["cmd"] == "harness" && frame["method"] == "interrupt")
        .expect("interrupt request");
    assert_eq!(interrupt["params"]["harness"], "opencode");
    assert_eq!(interrupt["params"]["session"], "s-child");
    assert_eq!(
        probe.door.request_count("cancel"),
        0,
        "no unrelated durable run is cancelled"
    );
}

/// Stop must not target a mapped run that is already terminal. A late Busy
/// can re-mark the chat running after its only run completed; Stop then has to
/// fall back to the harness interrupt instead of sending `cancel` to a dead run
/// id (which the host answers with `cancelled: false`).
#[gpui::test]
fn stopping_a_busy_session_whose_mapped_run_is_terminal_interrupts_the_harness(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-stop-terminal-run");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-child", "Child chat")])
    )]));
    let store = probe.attach(cx);
    store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-child", "Child chat", Vec::new(), true, cx);
    });
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state",
            "run": "run-done",
            "state": "completed",
            "session": "s-child",
            "workspace": alpha,
            "harness": "opencode",
            "background": false,
            "result": "finished"
        }),
    );
    probe.push(cx, &store, harness_status("s-child", "busy"));
    probe.wait_until(cx, &store, "the late busy re-marks the chat", |store| {
        store.is_busy("s-child")
    });
    store.update(cx, |store, cx| store.stop_running("s-child", cx));
    probe.wait_until(cx, &store, "stop interrupts the harness", |_| {
        probe
            .door
            .requests()
            .iter()
            .any(|frame| frame["cmd"] == "harness" && frame["method"] == "interrupt")
    });
    let interrupt = probe
        .door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "harness" && frame["method"] == "interrupt")
        .expect("interrupt request");
    assert_eq!(interrupt["params"]["session"], "s-child");
    assert_eq!(
        probe.door.request_count("cancel"),
        0,
        "a terminal mapped run is never the cancel target"
    );
}

#[gpui::test]
fn a_successful_harness_interrupt_clears_stuck_running_state_and_turn_timer(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-stop-clears-running");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-child", "Child chat")])
    )]));
    let store = probe.attach(cx);
    store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-child", "Child chat", Vec::new(), true, cx);
    });
    store.update(cx, |store, cx| store.stop_running("s-child", cx));
    probe.wait_until(cx, &store, "harness interrupt sent", |_| {
        probe
            .door
            .requests()
            .iter()
            .any(|frame| frame["cmd"] == "harness" && frame["method"] == "interrupt")
    });
    probe.wait_until(cx, &store, "busy cleared after interrupt reply", |store| {
        !store.is_busy("s-child")
    });

    // The harness interrupt path had no run/session status Idle behind it; a
    // stale busy frame followed by an authoritative not-running status must
    // still be able to settle the chat (no stale turn_start pin either).
    probe.push(cx, &store, harness_status("s-child", "busy"));
    probe.wait_until(cx, &store, "busy again from harness frame", |store| {
        store.is_busy("s-child")
    });
    probe.push(
        cx,
        &store,
        status_event(vec![workspace(
            &alpha,
            "alpha",
            json!([session("s-child", "Child chat")]),
        )]),
    );
    probe.wait_until(cx, &store, "status settles chat after interrupt", |store| {
        !store.is_busy("s-child")
    });
}

#[gpui::test]
fn status_not_running_clears_a_late_busy_when_latest_run_is_terminal(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-status-clears-late-busy");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-child", "Child chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-child", "Child chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "long turn".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "prompt sent", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state",
            "run": "run-done",
            "state": "completed",
            "session": "s-child",
            "workspace": alpha,
            "harness": "opencode",
            "background": false,
            "result": "finished"
        }),
    );
    probe.push(cx, &store, harness_status("s-child", "busy"));
    probe.wait_until(cx, &store, "late busy re-marks running", |store| {
        store.is_busy("s-child")
    });

    probe.push(
        cx,
        &store,
        status_event(vec![workspace(
            &alpha,
            "alpha",
            json!([session("s-child", "Child chat")]),
        )]),
    );
    probe.wait_until(
        cx,
        &store,
        "status with running=false clears stale busy after terminal run",
        |store| !store.is_busy("s-child"),
    );
}

/// B5 concurrency: if the runtime still answers `already running` when a
/// queued prompt is drained, the message returns to the front of the queue,
/// the optimistic bubble is retracted, the Running state stays truthful, and
/// the next idle sends it successfully.
#[gpui::test]
fn concurrent_busy_rejection_requeues_and_never_loses_the_message(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-busy-requeue");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "first".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    store.update(cx, |store, cx| {
        let tile = store.tile_by_key_mut(&key).unwrap();
        tile.input = "second survives busy".into();
        store.send_from_tile(&key, cx);
    });
    store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(user_texts(store, &key), vec!["first"]);
    });
    // The runtime is still busy when idle tries to drain the queue.
    probe.door.fail_command(
        "run-prompt",
        "unavailable: session s-alpha in harness opencode is already running",
    );
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(
        cx,
        &store,
        "the concurrent busy refusal is applied",
        |store| {
            let tile = store.tile_by_key(&key);
            probe.door.request_count("run-prompt") >= 2
                && store.queue.len() == 1
                && store.queue[0].text == "second survives busy"
                && tile.is_some_and(|tile| tile.queue_rows.len() == 1)
                && !user_texts(store, &key)
                    .iter()
                    .any(|text| text == "second survives busy")
                && store.is_busy("s-alpha")
        },
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(store.queue[0].session_id, "s-alpha");
        assert_eq!(tile.queue_rows, vec![store.queue[0].key]);
        assert!(
            store.is_busy("s-alpha"),
            "the original turn is still running, so Running/Stop stay on"
        );
        assert!(
            error_notes(store, &key).is_empty(),
            "a concurrently busy prompt is kept queued quietly: {:?}",
            error_notes(store, &key)
        );
        assert_eq!(
            user_texts(store, &key),
            vec!["first"],
            "the refused optimistic bubble is retracted before requeueing"
        );
    });
    assert_eq!(
        probe.door.request_count("run-prompt"),
        2,
        "idle attempted the queued prompt once"
    );

    // The runtime finishes the original turn and accepts the queued prompt.
    probe.door.clear_command_failure("run-prompt");
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(
        cx,
        &store,
        "the requeued prompt is sent on the next idle",
        |_| probe.door.request_count("run-prompt") == 3,
    );
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[2]["prompt"], "second survives busy");
    assert_eq!(prompts[2]["session"], "s-alpha");
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(
            store.queue.is_empty(),
            "queue={:?} rows={:?} users={:?} errors={:?} busy={}",
            store
                .queue
                .iter()
                .map(|entry| (entry.text.clone(), entry.key))
                .collect::<Vec<_>>(),
            tile.queue_rows,
            user_texts(store, &key),
            error_notes(store, &key),
            store.is_busy("s-alpha"),
        );
        assert!(tile.queue_rows.is_empty());
        assert_eq!(
            user_texts(store, &key),
            vec!["first", "second survives busy"]
        );
        assert!(
            error_notes(store, &key).is_empty(),
            "a concurrent busy refusal leaves no red error note: {:?}",
            error_notes(store, &key)
        );
        assert!(
            store.last_runtime_error.is_none(),
            "the concurrent busy refusal was handled as a queue, not a runtime failure"
        );
    });
}

/// B5 early race: two quick Enters on a brand-new draft before run-state names
/// its session must not fire a second session-less `run-prompt`. The second
/// text stays in the composer; once run-state binds the session and the first
/// turn is running, Enter again enqueues it and idle drains it on that session.
#[gpui::test]
fn draft_double_enter_before_session_id_keeps_second_message(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-draft-double-enter");
    let alpha = dir(&probe, "alpha");
    probe
        .door
        .set_workspaces(json!([workspace(&alpha, "alpha", json!([]))]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.new_chat_for_workspace(&alpha, cx);
        let key = store.focused_tile_key().expect("draft tile");
        store.tile_by_key_mut(&key).unwrap().input = "first draft prompt".into();
        store.send_from_tile(&key, cx);
        // Second Enter before run-state has named the new session.
        store.tile_by_key_mut(&key).unwrap().input = "second draft prompt".into();
        store.send_from_tile(&key, cx);
        key
    });
    probe.wait_until(
        cx,
        &store,
        "only the first draft prompt reaches run-prompt",
        |_| probe.door.request_count("run-prompt") == 1,
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("draft tile");
        assert_eq!(
            user_texts(store, &key),
            vec!["first draft prompt"],
            "the second Enter did not create a second optimistic send"
        );
        assert_eq!(
            tile.input, "second draft prompt",
            "the second message stays in the composer until the first session is named"
        );
        assert!(store.queue.is_empty());
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);

    // run-state binds the draft's new session and marks it running.
    let run = run_prompts(&probe);
    let run_id = probe
        .door
        .requests()
        .iter()
        .filter(|frame| frame["cmd"] == "run-prompt")
        .count();
    assert_eq!(run.len(), 1);
    assert_eq!(run_id, 1);
    // The run-prompt answer is admitted on the outcome lane; its durable run id
    // must reach the tile before the run-state can bind the draft's session.
    probe.wait_until(
        cx,
        &store,
        "the draft's run-prompt admission is applied",
        |store| store.probe_runtime_tile_run(&key).is_some(),
    );
    let admitted_run = store.read_with(cx, |store, _| {
        store.probe_runtime_tile_run(&key).expect("admitted run")
    });
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": admitted_run, "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-draft",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.wait_until(cx, &store, "run-state binds the draft's session", |store| {
        store
            .tile_by_key(&key)
            .is_some_and(|tile| tile.session_id.as_deref() == Some("s-draft"))
            && store.is_busy("s-draft")
    });
    // Pressing Send now enqueues against the bound, running session.
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("now bound tile");
        assert!(tile.input.is_empty());
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].session_id, "s-draft");
        assert_eq!(store.queue[0].text, "second draft prompt");
        assert_eq!(tile.queue_rows, vec![store.queue[0].key]);
        assert_eq!(user_texts(store, &key), vec!["first draft prompt"]);
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);

    probe.push(cx, &store, harness_status("s-draft", "idle"));
    probe.wait_until(cx, &store, "the queued draft follow-up drains", |_| {
        probe.door.request_count("run-prompt") == 2
    });
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[1]["prompt"], "second draft prompt");
    assert_eq!(prompts[1]["session"], "s-draft");
    assert_eq!(prompts[1]["workspace"], alpha);
}

/// B5 edge: a draft's first prompt is accepted, then its run fails before any
/// run-state names a session. The tile must not stay gated: the optimistic
/// bubble rolls back, the prompt returns to the composer with one error note,
/// and a later Enter sends again. Covers run-state arriving both before and
/// after the delayed `run-prompt` acknowledgement.
#[gpui::test]
fn accepted_draft_run_failing_before_a_session_does_not_brick_the_tile(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-draft-failed-before-session");
    let alpha = dir(&probe, "alpha");
    probe
        .door
        .set_workspaces(json!([workspace(&alpha, "alpha", json!([]))]));
    let store = probe.attach(cx);
    // Keep the acknowledgement in flight while the terminal run-state lands,
    // so the run ends before the reply can remember a session for it.
    probe
        .door
        .delay_command("run-prompt", Duration::from_millis(160));
    let key = store.update(cx, |store, cx| {
        store.new_chat_for_workspace(&alpha, cx);
        let key = store.focused_tile_key().expect("draft tile");
        store.tile_by_key_mut(&key).unwrap().input = "first draft prompt".into();
        store.send_from_tile(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the first draft prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "failed",
            "owner": "runtime", "harness": "opencode", "session": null,
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "error": "provider failed before session create"
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the failed pre-session run rolls back",
        |store| {
            store.tile_by_key(&key).is_some_and(|tile| {
                tile.session_id.is_none()
                    && tile.input == "first draft prompt"
                    && error_notes(store, &key)
                        .iter()
                        .any(|note| note.contains("ended before a chat session was created"))
            })
        },
    );
    store.read_with(cx, |store, _| {
        assert!(!store.is_busy("s-draft"));
        assert!(user_texts(store, &key).is_empty());
        let notes = error_notes(store, &key);
        assert_eq!(notes.len(), 1, "one rollback note, got {notes:?}");
        assert!(notes[0].contains("ended before a chat session was created"));
    });

    // Retry with a normal fast acknowledgement; the gate is gone.
    probe
        .door
        .delay_command("run-prompt", Duration::from_millis(0));
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    probe.wait_until(
        cx,
        &store,
        "the retried draft prompt reaches run-prompt",
        |_| probe.door.request_count("run-prompt") == 2,
    );
    // Let the accepted acknowledgement map run-2 to the tile, then terminate
    // it without ever naming a session: the already-mapped path rolls back too.
    std::thread::sleep(Duration::from_millis(80));
    probe.pump(cx, &store);
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-2", "state": "cancelled",
            "owner": "runtime", "harness": "opencode", "session": null,
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "cancel_requested": true
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the mapped terminal run also rolls back",
        |store| {
            store.tile_by_key(&key).is_some_and(|tile| {
                tile.input == "first draft prompt"
                    && error_notes(store, &key).len() == 2
                    && user_texts(store, &key).is_empty()
            })
        },
    );
    // A third Enter reaches the wire: the tile is not bricked by either order.
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    probe.wait_until(
        cx,
        &store,
        "the draft sends again after both rollbacks",
        |_| probe.door.request_count("run-prompt") == 3,
    );
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[2]["prompt"], "first draft prompt");
    assert_eq!(prompts[2]["session"], Value::Null);
    assert_eq!(prompts[2]["workspace"], alpha);
}

/// B5/C: a turn that ends terminally without any following `session.idle`
/// (dead child, lost SSE idle) still releases the queue: the next queued
/// prompt is sent on the terminal run-state itself.
#[gpui::test]
fn terminal_run_state_drains_the_queue_without_a_following_idle(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b5-terminal-drain");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "first".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    std::thread::sleep(Duration::from_millis(60));
    probe.pump(cx, &store);
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "second after terminal".into();
        store.send_from_tile(&key, cx);
    });
    store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "second after terminal");
        assert_eq!(store.queue[0].session_id, "s-alpha");
        assert!(store.is_busy("s-alpha"));
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);

    // The run fails terminally with no idle event after it.
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "failed",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "error": "child exited"
        }),
    );
    probe.wait_until(cx, &store, "terminal run-state drains the queue", |_| {
        probe.door.request_count("run-prompt") == 2
    });
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[1]["prompt"], "second after terminal");
    assert_eq!(prompts[1]["session"], "s-alpha");
    assert_eq!(prompts[1]["workspace"], alpha);
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(store.queue.is_empty());
        assert!(tile.queue_rows.is_empty());
        assert_eq!(
            user_texts(store, &key),
            vec!["first", "second after terminal"]
        );
        assert!(
            store.is_busy("s-alpha"),
            "the drained prompt is now running"
        );
    });
}

/// B5/D: a plain Stop parks the queue and sends nothing on its terminal/idle
/// completion, while Steer still drains its chosen entry (covered above by
/// `queued_prompt_supports_steer_edit_and_remove`). The next explicit user
/// Enter appends at the back and sends the oldest queued prompt first (FIFO).
#[gpui::test]
fn plain_stop_parks_the_queue_until_the_next_user_send_drains_oldest_first(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-b5-stop-parks");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "first".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    std::thread::sleep(Duration::from_millis(60));
    probe.pump(cx, &store);
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "second parked".into();
        store.send_from_tile(&key, cx);
    });
    let parked_key = store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "second parked");
        store.queue[0].key
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);

    // Plain Stop: cancel the running turn and park the queue.
    store.update(cx, |store, cx| store.abort_tile(&key, cx));
    probe.wait_until(cx, &store, "Stop cancels the running run", |_| {
        probe.door.request_count("cancel") == 1
    });
    // A harness reports its own abort after Stop; that is expected chatter,
    // not a red transcript error and not a retry trigger.
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode",
            "session": "s-alpha", "type": "error",
            "data": {"message": "Aborted", "retryable": false}
        }),
    );
    // Terminal run-state of the stopped turn must not auto-send the queue.
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "cancelled",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "cancel_requested": true
        }),
    );
    // Nor may a later stale idle of that same stopped turn drain it.
    probe.push(cx, &store, harness_status("s-alpha", "idle"));
    probe.wait_until(
        cx,
        &store,
        "the stopped turn settles with its stopped note and parked queue",
        |store| {
            let tile = store.tile_by_key(&key);
            !store.is_busy("s-alpha")
                && store.queue.len() == 1
                && tile.is_some_and(|tile| {
                    tile.items.iter().any(|item| {
                        matches!(
                            item.as_ref(),
                            ChatItem::SystemNote { text, .. } if text.starts_with("stopped in")
                        )
                    })
                })
        },
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(
            !store.is_busy("s-alpha"),
            "the stopped turn is no longer running"
        );
        assert_eq!(probe.door.request_count("run-prompt"), 1);
        assert_eq!(
            store.queue.len(),
            1,
            "plain Stop leaves the queued prompt parked"
        );
        assert_eq!(store.queue[0].text, "second parked");
        assert_eq!(store.queue[0].key, parked_key);
        assert_eq!(tile.queue_rows, vec![parked_key]);
        assert_eq!(
            user_texts(store, &key),
            vec!["first"],
            "the parked prompt is still only a queue row, not a sent bubble"
        );
        let notes: Vec<&str> = tile
            .items
            .iter()
            .filter_map(|item| match item.as_ref() {
                ChatItem::SystemNote { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notes.iter().any(|note| note.starts_with("stopped in")),
            "a terminal frame before idle must not lose the stopped turn note: {notes:?}"
        );
        assert!(
            notes.iter().all(|note| !note.starts_with("done in")),
            "an explicitly stopped turn never reads as done: {notes:?}"
        );
        assert!(
            notes.iter().all(|note| !note.contains("Aborted")),
            "the harness abort error from Stop stays out of the transcript: {notes:?}"
        );
    });

    // Next explicit user Enter: the new prompt joins the back and the oldest
    // queued prompt is what goes on the wire first.
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "third after stop".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(
        cx,
        &store,
        "the oldest parked prompt drains on the next send",
        |_| probe.door.request_count("run-prompt") == 2,
    );
    let prompts = run_prompts(&probe);
    assert_eq!(
        prompts[1]["prompt"], "second parked",
        "FIFO: the older queued prompt goes before the newly typed one"
    );
    assert_eq!(prompts[1]["session"], "s-alpha");
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "third after stop");
        let third_key = store.queue[0].key;
        assert_eq!(tile.queue_rows, vec![third_key]);
        assert_eq!(user_texts(store, &key), vec!["first", "second parked"]);
        assert!(store.is_busy("s-alpha"));
    });

    // When that drained turn completes terminally, the newly queued prompt
    // follows it; the queue is no longer parked after the user's new send.
    std::thread::sleep(Duration::from_millis(80));
    probe.pump(cx, &store);
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-2", "state": "completed",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "result": "ok"
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the newly queued prompt follows on terminal",
        |_| probe.door.request_count("run-prompt") == 3,
    );
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[2]["prompt"], "third after stop");
    assert_eq!(prompts[2]["session"], "s-alpha");
    assert_eq!(prompts[2]["workspace"], alpha);
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(store.queue.is_empty());
        assert!(tile.queue_rows.is_empty());
        assert_eq!(
            user_texts(store, &key),
            vec!["first", "second parked", "third after stop"]
        );
    });

    // The suppression belongs to the stopped turn only: once a new prompt was
    // dispatched, a real harness error is visible again.
    probe.push(
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode",
            "session": "s-alpha", "type": "error",
            "data": {"message": "real failure", "retryable": false}
        }),
    );
    // A push that lands during a snapshot reconcile is buffered and replayed,
    // so wait for the note instead of reading the same frame.
    probe.wait_until(
        cx,
        &store,
        "an actual harness error after the stop still shows",
        |store| {
            store.tile_by_key(&key).is_some_and(|tile| {
                tile.items.iter().any(|item| {
                    matches!(item.as_ref(), ChatItem::SystemNote { text, .. }
                        if text.contains("real failure"))
                })
            })
        },
    );
}

/// B5/gap1: a dead or disconnected workspace removes its runtime entry, but
/// a queued prompt must not be stranded. User Enter with queued entries joins
/// at the back and dispatches the oldest even with no live runtime, so the
/// run-prompt can wake/respawn the harness.
#[gpui::test]
fn queued_prompt_survives_a_disconnected_workspace_and_user_enter_wakes_it(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-b5-disconnected-queue");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "first".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(cx, &store, "the first prompt is on the wire", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    std::thread::sleep(Duration::from_millis(60));
    probe.pump(cx, &store);
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "second queued offline".into();
        store.send_from_tile(&key, cx);
    });
    store.read_with(cx, |store, _| {
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "second queued offline");
        assert!(store.is_busy("s-alpha"));
    });

    // The child died: host reports the workspace disconnected and the run
    // fails terminally, with no idle following.
    probe.push(
        cx,
        &store,
        status_event(vec![json!({
            "path": alpha,
            "name": "alpha",
            "general": false,
            "connected": false,
            "running": 0,
            "sessions": [session("s-alpha", "Alpha chat")],
        })]),
    );
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "failed",
            "owner": "runtime", "harness": "opencode", "session": "s-alpha",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true, "error": "child exited"
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the dead workspace settles with its queue parked",
        |store| {
            let tile = store.tile_by_key(&key);
            !store.is_busy("s-alpha")
                && !store.has_runtime("s-alpha")
                && store.queue.len() == 1
                && tile.is_some_and(|tile| tile.queue_rows.len() == 1)
        },
    );
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert!(!store.is_busy("s-alpha"));
        assert_eq!(
            store.queue.len(),
            1,
            "the queue survives the dead workspace"
        );
        assert_eq!(store.queue[0].text, "second queued offline");
        assert_eq!(tile.queue_rows, vec![store.queue[0].key]);
    });
    assert_eq!(probe.door.request_count("run-prompt"), 1);
    assert!(
        !store.read_with(cx, |store, _| store.has_runtime("s-alpha")),
        "the workspace's runtime entry is gone while disconnected"
    );

    // Explicit user Enter appends at the back and dispatches the oldest even
    // though has_runtime is false; run-prompt is what wakes the harness.
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(&key).unwrap().input = "third after disconnect".into();
        store.send_from_tile(&key, cx);
    });
    probe.wait_until(
        cx,
        &store,
        "user Enter drains oldest despite disconnected runtime",
        |_| probe.door.request_count("run-prompt") == 2,
    );
    let prompts = run_prompts(&probe);
    assert_eq!(prompts[1]["prompt"], "second queued offline");
    assert_eq!(prompts[1]["session"], "s-alpha");
    assert_eq!(prompts[1]["workspace"], alpha);
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("bound tile");
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0].text, "third after disconnect");
        assert_eq!(tile.queue_rows, vec![store.queue[0].key]);
        assert_eq!(
            user_texts(store, &key),
            vec!["first", "second queued offline"]
        );
        assert!(store.is_busy("s-alpha"));
    });
}

/// The snapshot split: a slow or failing harness catalogue (models/agents) is
/// fetched on its own worker after the fast state bundle, so it can neither
/// delay nor fail the subscribe/status/asks/runs snapshot, and
/// `probe_runtime_settled` turns true when the fast state lands.
#[gpui::test]
fn slow_catalog_does_not_gate_the_fast_snapshot_bundle(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("snapshot-split-slow-catalog");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    probe.door.set_asks(json!({
        "asks": [{
            "id": "perm-split", "kind": "permission", "harness": "opencode",
            "directory": alpha, "session": "s-alpha", "owner_session": "s-alpha",
            "auto_countdown": null,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}
        }],
        "auto_allow": {
            "enabled": false, "instant": false,
            "default_min_seconds": 12, "default_max_seconds": 20,
            "away_min_seconds": 30, "away_max_seconds": 60,
            "workday_start_hour": 8, "lunch_start_hour": 12,
            "lunch_end_hour": 13, "off_hours_start_hour": 18
        }
    }));
    // A cold opencode v1 start (or its interactive login) holds the agents
    // call open, and the model catalogue fails outright. Neither may hold the
    // fast state.
    probe.door.delay_harness("agents", Duration::from_secs(2));
    probe
        .door
        .fail_command("models", "unavailable: catalogue failed");
    probe.door.set_runs(vec![json!({
        "run": "run-live", "state": "running", "session": "s-alpha",
        "workspace": alpha, "harness": "opencode", "background": false,
        "error": null
    })]);

    let started = Instant::now();
    // The whole point: this attach must not wait for the slow catalogue.
    let store = probe.attach_fast(cx);
    let settled_after = started.elapsed();
    assert!(
        settled_after < Duration::from_millis(1500),
        "the fast state settled before the delayed agents answer: {settled_after:?}"
    );
    store.read_with(cx, |store, _| {
        assert!(
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == alpha),
            "the status snapshot landed without waiting for the catalogue"
        );
        assert!(
            store
                .workspaces
                .iter()
                .flat_map(|workspace| workspace.state.sessions.iter())
                .any(|session| session == "s-alpha"),
            "the workspace's session list landed"
        );
        assert!(
            !store.auto_allow,
            "the asks snapshot (auto-allow policy) landed before the catalogue settled"
        );
        assert_eq!(
            store.probe_runtime_run_for("s-alpha").as_deref(),
            Some("run-live"),
            "the runs snapshot landed before the catalogue settled"
        );
    });
    // The catalogue worker was started by the fast bundle's own outcome.
    probe.wait_until(
        cx,
        &store,
        "the independent catalogue worker asks for models and agents",
        |_| {
            probe.door.request_count("models") >= 1
                && harness_method_count(&probe.door, "agents") >= 1
        },
    );

    // Once the delayed answer lands the presets still apply, and the models
    // failure is the one named error (not a wall of snapshot failures).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        probe.pump(cx, &store);
        let loaded = store.read_with(cx, |store, _| {
            store.agents.iter().any(|agent| agent == "build")
        });
        if loaded {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the delayed agent presets apply after the fast state"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    store.read_with(cx, |store, _| {
        let errors: Vec<&str> = store.last_runtime_error.as_deref().into_iter().collect();
        assert!(
            errors.iter().all(|error| error.contains("models failed")),
            "only the failing catalogue is reported, never the fast state: {errors:?}"
        );
        assert!(
            !store
                .open_tiles
                .iter()
                .any(|tile| tile.items.iter().any(|item| matches!(
                    item.as_ref(),
                    ChatItem::SystemNote { text, is_error: true, .. }
                        if text.contains("status failed")
                            || text.contains("asks failed")
                            || text.contains("runs failed")
                ))),
            "no fast-state failure was announced"
        );
    });
    store.update(cx, |store, _| store.shutdown());
}

fn harness_method_count(door: &client_support::FakeDoor, method: &str) -> usize {
    door.requests()
        .iter()
        .filter(|frame| frame["cmd"] == "harness" && frame["method"] == method)
        .count()
}

fn attach_alpha(
    cx: &mut TestAppContext,
    name: &str,
) -> (RuntimeProbe, gpui::Entity<Store>, String, String) {
    let probe = RuntimeProbe::begin(name);
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-alpha", "Alpha chat")])
    )]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-alpha", "Alpha chat", Vec::new(), false, cx)
    });
    (probe, store, alpha, key)
}

fn send(cx: &mut TestAppContext, store: &gpui::Entity<Store>, key: &str, text: &str) {
    store.update(cx, |store, cx| {
        store.tile_by_key_mut(key).unwrap().input = text.into();
        store.send_from_tile(key, cx);
    });
}

fn run_state(run: &str, state: &str, workspace: &str) -> Value {
    json!({
        "event": "run-state", "run": run, "state": state,
        "owner": "runtime", "harness": "opencode", "session": "s-alpha",
        "workspace": workspace, "background": false, "accepted": true, "sent": true
    })
}

/// Files that cannot travel on one door line are named when attached, not when
/// the message is sent.
#[gpui::test]
fn files_that_outgrow_one_message_are_skipped_with_a_note(cx: &mut TestAppContext) {
    let (_probe, store, _alpha, key) = attach_alpha(cx, "store-big-paste");
    store.update(cx, |store, cx| {
        store.attach_image(&key, "image/png", vec![0; 3 * 1024 * 1024], cx);
        store.attach_image(&key, "image/png", vec![0; 3 * 1024 * 1024], cx);
        store.attach_file(&key, "a.txt".into(), "text/plain".into(), vec![0; 9], cx);
        let tile = store.tile_by_key_mut(&key).unwrap();
        let names: Vec<_> = tile
            .attachments
            .iter()
            .map(|a| a.file_name.as_str())
            .collect();
        assert_eq!(names, ["paste-1.png", "a.txt"]);
        assert!(tile.items.iter().any(|item| matches!(
            item.as_ref(),
            ChatItem::SystemNote { text, is_error: true, .. } if text.contains("does not fit")
        )));
    });
}

/// The connection drops between the send and its answer. The prompt may be
/// running, so it is asked about by its own key, never offered as unsent.
#[gpui::test]
fn a_prompt_whose_answer_was_lost_is_asked_again_by_its_key(cx: &mut TestAppContext) {
    let (probe, store, _alpha, key) = attach_alpha(cx, "store-lost-answer");
    probe.door.close_on_next("run-prompt");
    send(cx, &store, &key, "only once");
    probe.wait_until(cx, &store, "the prompt is asked about again", |_| {
        run_prompts(&probe).len() == 2
    });
    let prompts = run_prompts(&probe);
    assert!(prompts[0]["idempotency"].is_string());
    assert_eq!(prompts[0]["idempotency"], prompts[1]["idempotency"]);
    assert_eq!(prompts[1]["prompt"], "only once");
    store.read_with(cx, |store, _| {
        assert_eq!(user_texts(store, &key), vec!["only once"]);
        assert!(error_notes(store, &key).is_empty());
        assert_eq!(store.tile_by_key(&key).unwrap().input, "");
    });
}

/// Pushes one frame and gives it time to reach the store.
fn push_landed(
    probe: &RuntimeProbe,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    frame: Value,
) {
    probe.push(cx, store, frame);
    std::thread::sleep(Duration::from_millis(60));
    probe.pump(cx, store);
}

/// A run the next prompt replaced still ends: the chat must not stay on
/// "Working" because that end arrived after the replacement.
#[gpui::test]
fn a_replaced_run_that_ends_late_leaves_the_chat_idle(cx: &mut TestAppContext) {
    let (probe, store, alpha, key) = attach_alpha(cx, "store-superseded");
    send(cx, &store, &key, "first");
    probe.wait_until(cx, &store, "first on the wire", |_| {
        run_prompts(&probe).len() == 1
    });
    std::thread::sleep(Duration::from_millis(60));
    push_landed(&probe, cx, &store, run_state("run-1", "running", &alpha));
    // The idle frame overtakes the run's terminal frame, and the next prompt
    // goes out in between.
    push_landed(&probe, cx, &store, harness_status("s-alpha", "idle"));
    send(cx, &store, &key, "second");
    probe.wait_until(cx, &store, "second on the wire", |_| {
        run_prompts(&probe).len() == 2
    });
    std::thread::sleep(Duration::from_millis(60));
    probe.pump(cx, &store);
    push_landed(&probe, cx, &store, run_state("run-2", "running", &alpha));
    push_landed(&probe, cx, &store, run_state("run-1", "completed", &alpha));
    store.read_with(cx, |store, _| {
        assert!(store.is_busy("s-alpha"), "the second run still works");
    });
    push_landed(&probe, cx, &store, run_state("run-2", "completed", &alpha));
    push_landed(&probe, cx, &store, harness_status("s-alpha", "idle"));
    push_landed(
        &probe,
        cx,
        &store,
        status_event(vec![workspace(
            &alpha,
            "alpha",
            json!([session("s-alpha", "Alpha chat")]),
        )]),
    );
    store.read_with(cx, |store, _| {
        assert!(!store.is_busy("s-alpha"), "nothing runs any more");
    });
}

/// Stop during the pause before an automatic resend is the last word.
#[gpui::test]
fn stop_cancels_a_waiting_resend(cx: &mut TestAppContext) {
    let (probe, store, alpha, key) = attach_alpha(cx, "store-stop-resend");
    send(cx, &store, &key, "flaky");
    probe.wait_until(cx, &store, "the prompt is on the wire", |_| {
        run_prompts(&probe).len() == 1
    });
    std::thread::sleep(Duration::from_millis(60));
    push_landed(&probe, cx, &store, run_state("run-1", "running", &alpha));
    push_landed(
        &probe,
        cx,
        &store,
        json!({
            "event": "harness-event", "harness": "opencode", "session": "s-alpha",
            "type": "error", "data": {"message": "lost", "retryable": true}
        }),
    );
    push_landed(&probe, cx, &store, run_state("run-1", "failed", &alpha));
    store.update(cx, |store, cx| store.stop_running("s-alpha", cx));
    for _ in 0..5 {
        cx.executor().advance_clock(Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(40));
        probe.pump(cx, &store);
    }
    assert_eq!(
        run_prompts(&probe).len(),
        1,
        "a stopped prompt is not resent"
    );
}

/// Events lost to a dropped connection or to an overflow are read back from
/// the transcript: the open chat shows what it missed without a reopen.
#[gpui::test]
fn missed_events_are_caught_up_from_the_transcript(cx: &mut TestAppContext) {
    let (probe, store, _alpha, key) = attach_alpha(cx, "store-catch-up");
    let transcript = |answer: &str| {
        vec![
            json!({
                "message": {"id": "m-u", "session": "s-alpha", "role": "user", "created_ms": 4},
                "parts": [{"id": "p-u", "payload": {"kind": "text", "text": "question"}}]
            }),
            json!({
                "message": {"id": "m-a", "session": "s-alpha", "role": "assistant", "created_ms": 5},
                "parts": [{"id": "p-a", "payload": {"kind": "text", "text": answer}}]
            }),
        ]
    };
    let answers = |store: &Store| -> Vec<String> {
        store
            .tile_by_key(&key)
            .unwrap()
            .items
            .iter()
            .filter_map(|item| match item.as_ref() {
                ChatItem::AssistantText { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect()
    };
    probe.door.set_transcript(transcript("the missed"));
    probe.door.close_connections();
    probe.wait_until(cx, &store, "the reattached chat is caught up", |store| {
        answers(store) == ["the missed"]
    });

    let overflow = json!({"event": "subscribe-overflow", "dropped": 7});
    probe.door.set_transcript(transcript("the missed answer"));
    push_landed(&probe, cx, &store, overflow.clone());
    cx.executor().advance_clock(Duration::from_secs(2));
    probe.wait_until(cx, &store, "the overflowed chat is caught up", |store| {
        answers(store) == ["the missed answer"]
    });

    // An older copy of the transcript takes nothing back.
    probe.door.set_transcript(transcript("the missed"));
    push_landed(&probe, cx, &store, overflow);
    cx.executor().advance_clock(Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(150));
    probe.pump(cx, &store);
    store.read_with(cx, |store, _| {
        assert_eq!(answers(store), ["the missed answer"]);
    });
}

fn deletes(probe: &RuntimeProbe) -> Vec<String> {
    probe
        .door
        .requests()
        .iter()
        .filter(|frame| frame["cmd"] == "harness" && frame["method"] == "delete")
        .map(|frame| {
            frame["params"]["session"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// Removing a folder stops and deletes its own chats, never another app's, and
/// the folder stays gone while the host still reports its record.
#[gpui::test]
fn removing_a_folder_deletes_its_chats_and_keeps_it_away(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-remove-folder");
    let (alpha, beta) = (dir(&probe, "alpha"), dir(&probe, "beta"));
    let mut external = session("s-flow", "Flow step");
    external["ownership"] = json!("external");
    let listed = json!([
        workspace(
            &alpha,
            "alpha",
            json!([
                session("s-busy", "Busy"),
                session("s-pin", "Pinned"),
                external
            ])
        ),
        workspace(&beta, "beta", json!([session("s-beta", "Beta")])),
    ]);
    probe.door.set_workspaces(listed.clone());
    let store = probe.attach(cx);
    store.update(cx, |store, cx| {
        store.seed_probe_tile(&alpha, "s-busy", "Busy", Vec::new(), true, cx);
        store.toggle_pin("s-pin", cx);
        store.select_workspace(&alpha, cx);
        store.new_chat(cx);
        assert_eq!(store.workspace_removal(&alpha), (2, 1, 1));
        store.remove_workspace(&alpha, cx);
        assert!(store.open_tiles.is_empty(), "its chats and drafts close");
    });
    probe.wait_until(cx, &store, "both chats are deleted", |_| {
        deletes(&probe).len() == 2
    });
    assert_eq!(deletes(&probe), ["s-busy", "s-pin"]);
    let requests = probe.door.requests();
    let at = |method: &str| {
        requests
            .iter()
            .position(|frame| frame["method"] == method)
            .expect("request")
    };
    assert!(at("interrupt") < at("delete"), "the agent stops first");

    // The host still names the folder, for the other app's session in it.
    let mut again: Vec<Value> = serde_json::from_value(listed).unwrap();
    again[1]["sessions"][0]["title"] = json!("Beta again");
    probe.push(cx, &store, status_event(again));
    probe.wait_until(cx, &store, "the snapshot lands", |store| {
        store
            .workspaces
            .iter()
            .any(|ws| ws.chats.iter().any(|chat| chat.title == "Beta again"))
    });
    store.read_with(cx, |store, _| {
        assert!(store.workspaces.iter().all(|ws| ws.folder_path() != alpha));
    });
    // A new chat another client started there brings it back.
    probe.push(
        cx,
        &store,
        status_event(vec![workspace(
            &alpha,
            "alpha",
            json!([session("s-new", "New")]),
        )]),
    );
    probe.wait_until(cx, &store, "the folder is back", |store| {
        store.workspaces.iter().any(|ws| ws.folder_path() == alpha)
    });
}

/// A chat that could not be deleted is not hidden with its folder.
#[gpui::test]
fn a_failed_delete_brings_the_folder_back(cx: &mut TestAppContext) {
    let (probe, store, alpha, _) = attach_alpha(cx, "store-remove-fails");
    probe.door.fail_harness("delete", "unavailable: no");
    store.update(cx, |store, cx| store.remove_workspace(&alpha, cx));
    store.read_with(cx, |store, _| {
        assert!(store.workspaces.iter().all(|ws| ws.folder_path() != alpha));
    });
    probe.wait_until(cx, &store, "the folder is listed again", |store| {
        store
            .workspaces
            .iter()
            .any(|ws| ws.folder_path() == alpha && ws.state.sessions == ["s-alpha"])
    });
}

/// A draft runs where it was opened, whatever the sidebar shows when it is
/// sent.
#[gpui::test]
fn a_draft_keeps_the_folder_it_was_opened_in(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-draft-folder");
    let (alpha, beta) = (dir(&probe, "alpha"), dir(&probe, "beta"));
    probe.door.set_workspaces(json!([
        workspace(&alpha, "alpha", json!([])),
        workspace(&beta, "beta", json!([])),
    ]));
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.new_chat_for_workspace(&alpha, cx);
        let key = store.focused_tile_key().expect("draft");
        store.select_workspace(&beta, cx);
        assert_eq!(store.tile_ws_key(&key).as_deref(), Some(alpha.as_str()));
        key
    });
    send(cx, &store, &key, "run here");
    probe.wait_until(cx, &store, "the prompt is sent", |_| {
        !run_prompts(&probe).is_empty()
    });
    assert_eq!(run_prompts(&probe)[0]["workspace"], alpha);
}

/// The last launch's chats wait for Restore; every status push and a chat the
/// person opens meanwhile leave the question standing.
#[gpui::test]
fn saved_chats_open_only_when_asked_for(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-restore-asks");
    let alpha = dir(&probe, "alpha");
    let listed = workspace(
        &alpha,
        "alpha",
        json!([session("s-one", "One"), session("s-two", "Two")]),
    );
    probe.door.set_workspaces(json!([listed.clone()]));
    std::fs::create_dir_all(probe.agent_dir()).unwrap();
    std::fs::write(
        probe.ui_path(),
        json!({"schema_version": 1, "workspaces": [{"path": alpha,
            "sessions": ["s-one", "s-two"], "open_sessions": ["s-one", "s-two"]}]})
        .to_string(),
    )
    .unwrap();
    let store = probe.attach(cx);
    probe.push(cx, &store, status_event(vec![listed]));
    store.update(cx, |store, cx| {
        assert!(store.open_tiles.is_empty());
        assert!(store.show_restore_prompt);
        store.select_session("s-one", cx);
    });
    probe.wait_until(cx, &store, "the picked chat opens", |store| {
        store.tile_for_session("s-one").is_some()
    });
    store.update(cx, |store, cx| {
        assert!(store.show_restore_prompt);
        assert_eq!(store.restore_prompt_text, "1 chat was open last time");
        store.restore_previous_session(cx);
    });
    probe.wait_until(cx, &store, "the other one opens", |store| {
        store.tile_for_session("s-two").is_some()
    });
    assert!(!store.read_with(cx, |store, _| store.show_restore_prompt));
}

/// A Flow step's permission that auto-allow leaves alone is reachable, and
/// opening it shows the card.
#[gpui::test]
fn another_apps_waiting_permission_can_be_opened(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-external-ask");
    let alpha = dir(&probe, "alpha");
    let mut external = session("s-flow", "Flow step");
    external["ownership"] = json!("external");
    probe
        .door
        .set_workspaces(json!([workspace(&alpha, "alpha", json!([external]))]));
    let store = probe.attach(cx);
    probe.wait_until(cx, &store, "the folder is listed", |store| {
        store.workspaces.iter().any(|ws| ws.folder_path() == alpha)
    });
    let ask = |id: &str, countdown: Value| {
        json!({"event": "ask", "action": "asked", "ask": {
            "id": id, "kind": "permission", "harness": "opencode", "directory": alpha,
            "session": "s-flow", "owner_session": "s-flow", "auto_countdown": countdown,
            "request": {"kind": "permission", "action": "bash", "resources": ["ls"]}}})
    };
    probe.push(cx, &store, ask("p-auto", json!(9)));
    assert!(store.read_with(cx, |store, _| store.waiting_external_sessions().is_empty()));
    probe.push(cx, &store, ask("p-manual", Value::Null));
    probe.wait_until(cx, &store, "the ask lands", |store| {
        !store.waiting_external_sessions().is_empty()
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.waiting_external_sessions()),
        [("s-flow".to_string(), "Flow step".to_string())]
    );
    store.update(cx, |store, cx| store.open_external_session("s-flow", cx));
    probe.wait_until(cx, &store, "the card is on its tile", |store| {
        store.tile_for_session("s-flow").is_some_and(|tile| {
            tile.items
                .iter()
                .any(|item| matches!(item.as_ref(), ChatItem::Permission(p) if p.id == "p-manual"))
        })
    });
    assert!(store.read_with(cx, |store, _| store.waiting_external_sessions().is_empty()));
}
