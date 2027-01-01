//! B7 GUI-state polish regressions:
//!
//! - A completed runtime run is announced as a recovered result at most once
//!   per GUI profile. Results already handled while attached stay silent on
//!   relaunch; a run that completed while the GUI was closed recovers once on
//!   the next launch and never again on a later one or on a same-GUI reconnect.
//! - Each bound chat keeps its own composer model/variant/agent picks across
//!   relaunch, even when another chat changes the app-wide new-draft seeds.
//!   A draft's pick made before its first prompt also survives the bind.
//!
//! Everything runs against the fake protocol-4 door and a scratch HOME; no
//! GUI window, harness process or developer profile is touched.

mod client_support;

use client_support::runtime::RuntimeProbe;
use gpui::TestAppContext;
use serde_json::{Value, json};
use std::time::Duration;
use warp_agent::store::{
    ChatItem, DEFAULT_AGENT_ENTRY, DEFAULT_MODEL_ENTRY, DEFAULT_VARIANT_ENTRY, Store,
};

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

fn read_ui(probe: &RuntimeProbe) -> Value {
    let path = probe.ui_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

/// Seeds the profile's schema-1 `ui.json` with the one GUI workspace the
/// scenario uses (the shape a real GUI profile has after adding a folder).
fn seed_ui(probe: &RuntimeProbe, path: &str, sessions: &[&str]) {
    let doc = json!({
        "schema_version": 1,
        "pins": {},
        "favorites": {},
        "workspaces": [{
            "path": path,
            "sessions": sessions,
            "active_session": null,
            "open_sessions": [],
            "collapsed": false
        }],
        "active_workspace": path
    });
    std::fs::write(probe.ui_path(), serde_json::to_string_pretty(&doc).unwrap())
        .expect("write seeded ui.json");
}

fn handled_runs(ui: &Value) -> Vec<String> {
    ui["handled_runs"]
        .as_array()
        .map(|runs| {
            runs.iter()
                .map(|run| run.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn recovered_note_count(store: &Store, needle: &str) -> usize {
    store
        .open_tiles
        .iter()
        .flat_map(|tile| tile.items.iter())
        .filter(|item| {
            matches!(item.as_ref(), ChatItem::SystemNote { text, .. } if text.contains(needle))
        })
        .count()
}

fn shutdown(cx: &mut TestAppContext, store: gpui::Entity<Store>) {
    store.update(cx, |store, _| store.shutdown());
    drop(store);
}

/// A run that completed while the GUI was attached (and whose answer was
/// streamed into the open chat) must not come back as an italic "Recovered
/// result" note after the GUI is relaunched against the same durable runs.
#[gpui::test]
fn attached_completion_is_not_recovered_again_after_gui_relaunch(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b7-live-dedupe");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-live", "Live chat")])
    )]));
    seed_ui(&probe, &alpha, &["s-live"]);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.select_session("s-live", cx));
    probe.wait_until(cx, &store, "the live chat tile opens", |store| {
        store.tile_for_session("s-live").is_some()
    });

    // The turn completes while this GUI process is attached.
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-live", "state": "completed",
            "session": "s-live", "workspace": alpha, "harness": "opencode",
            "background": false, "result": "live answer", "error": null
        }),
    );
    probe.wait_until(cx, &store, "the terminal run is remembered", |store| {
        store.ui.handled_runs.iter().any(|run| run == "run-live")
    });
    store.read_with(cx, |store, _| {
        assert_eq!(
            recovered_note_count(store, "run-live"),
            0,
            "a live terminal frame is not itself a recovered note"
        );
    });
    assert!(
        handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-live"),
        "handling the live terminal frame wrote the run id into ui.json"
    );

    // The runtime still lists the durable terminal run on the next launch.
    probe.door.add_run(json!({
        "run": "run-live", "state": "completed", "owner": "runtime",
        "session": "s-live", "workspace": alpha, "harness": "opencode",
        "background": false, "result": "live answer", "error": null,
        "created_at": 10, "updated_at": 20
    }));
    let details_before = probe.door.request_count("run");
    shutdown(cx, store);

    let reopened = probe.attach(cx);
    reopened.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(
        cx,
        &reopened,
        "the saved chat restores on relaunch",
        |store| store.tile_for_session("s-live").is_some(),
    );
    let announced_again = probe.pump_until(cx, &reopened, Duration::from_millis(350), |store| {
        recovered_note_count(store, "run-live") > 0
    });
    assert!(
        !announced_again,
        "an already handled completion must not be recovered again on relaunch"
    );
    assert_eq!(
        probe.door.request_count("run"),
        details_before,
        "a seeded handled run does not even fetch its recovered detail"
    );
    assert!(
        handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-live"),
        "relaunch leaves the handled run persisted"
    );
    shutdown(cx, reopened);
}

/// A run that completed while no GUI was attached is recovered once on the
/// next launch, survives a same-GUI reconnect without duplication, and stays
/// silent on the following relaunch.
#[gpui::test]
fn closed_gui_completion_recovers_once_then_never_again(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b7-closed-once");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-closed", "Closed chat")])
    )]));
    seed_ui(&probe, &alpha, &["s-closed"]);
    probe.door.add_run(json!({
        "run": "run-closed", "state": "completed", "owner": "runtime",
        "session": "s-closed", "workspace": alpha, "harness": "opencode",
        "background": false, "result": "closed answer", "error": null,
        "created_at": 10, "updated_at": 20
    }));

    // First launch after the run finished while the GUI was away.
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.select_session("s-closed", cx));
    probe.wait_until(cx, &store, "the unseen completion is recovered", |store| {
        recovered_note_count(store, "Recovered result from run run-closed") == 1
    });
    probe.wait_until(
        cx,
        &store,
        "the recovered run is persisted handled",
        |store| store.ui.handled_runs.iter().any(|run| run == "run-closed"),
    );
    store.read_with(cx, |store, _| {
        assert_eq!(
            recovered_note_count(store, "Recovered result from run run-closed: closed answer"),
            1,
            "the unseen result is announced exactly once"
        );
    });
    assert!(
        handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-closed"),
        "consuming the recovered detail wrote the run id into ui.json"
    );
    let details_after_recovery = probe.door.request_count("run");
    assert_eq!(details_after_recovery, 1, "one recovered-detail fetch");

    // Same GUI reconnect: snapshots re-read the durable terminal run, but the
    // in-memory seen set must not fetch it again or duplicate the note.
    let runs_before = probe.door.request_count("runs");
    let status_before = probe.door.request_count("status");
    probe.door.close_connections();
    probe.wait_until(cx, &store, "the reconnect snapshot bundle lands", |_| {
        probe.door.request_count("runs") > runs_before
            && probe.door.request_count("status") > status_before
    });
    probe.wait_until(cx, &store, "the store settles after reconnect", |store| {
        store.probe_runtime_settled()
    });
    let duplicated = probe.pump_until(cx, &store, Duration::from_millis(250), |store| {
        recovered_note_count(store, "run-closed") > 1
    });
    assert!(
        !duplicated,
        "a same-GUI reconnect never duplicates the note"
    );
    assert_eq!(
        probe.door.request_count("run"),
        details_after_recovery,
        "a reconnect does not fetch already recovered detail again"
    );
    shutdown(cx, store);

    // Following relaunch: the handled run stays quiet.
    let reopened = probe.attach(cx);
    reopened.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(
        cx,
        &reopened,
        "the saved chat restores on relaunch",
        |store| store.tile_for_session("s-closed").is_some(),
    );
    let announced_again = probe.pump_until(cx, &reopened, Duration::from_millis(350), |store| {
        recovered_note_count(store, "run-closed") > 0
    });
    assert!(
        !announced_again,
        "a recovered result is not announced again on the next relaunch"
    );
    assert_eq!(
        probe.door.request_count("run"),
        details_after_recovery,
        "the later launch does not refetch the handled detail"
    );
    shutdown(cx, reopened);
}

/// A completion for a chat that is visible in the sidebar but not tiled is
/// queued as a recovered note. Quitting before opening that chat must not mark
/// the run handled: the next launch recovers it again, opening the chat shows
/// the note once and persists it, and the following launch stays silent.
#[gpui::test]
fn closed_visible_note_survives_quit_before_open_then_dedupes_after_delivery(
    cx: &mut TestAppContext,
) {
    let probe = RuntimeProbe::begin("store-b7-closed-visible-delivery");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-queued", "Queued chat")])
    )]));
    // The chat exists and is visible in the sidebar, but was not left tiled.
    seed_ui(&probe, &alpha, &["s-queued"]);
    probe.door.add_run(json!({
        "run": "run-queued", "state": "completed", "owner": "runtime",
        "session": "s-queued", "workspace": alpha, "harness": "opencode",
        "background": false, "result": "queued answer", "error": null,
        "created_at": 10, "updated_at": 20
    }));

    // First launch fetches the unseen completion and queues its note for the
    // closed-but-visible chat; no tile has displayed it yet.
    let store = probe.attach(cx);
    probe.wait_until(
        cx,
        &store,
        "the closed chat's recovered detail is fetched",
        |_| probe.door.request_count("run") == 1,
    );
    // Let the detail worker deliver its outcome to the store. The old bug
    // persisted the run right here, while the note was only queued in memory.
    let _ = probe.pump_until(cx, &store, Duration::from_millis(350), |_| false);
    store.read_with(cx, |store, _| {
        assert!(
            store.tile_for_session("s-queued").is_none(),
            "the chat stayed closed"
        );
        assert_eq!(
            recovered_note_count(store, "run-queued"),
            0,
            "no tile has displayed the queued note yet"
        );
        assert!(
            !store.ui.handled_runs.iter().any(|run| run == "run-queued"),
            "a merely queued note must not durably mark its run handled"
        );
    });
    assert!(
        !handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-queued"),
        "ui.json must not persist a run whose note is only queued"
    );

    // Quit before opening the chat: the queued note is lost with this process,
    // but the run was never handled durably, so the next GUI recovers it.
    shutdown(cx, store);
    assert!(
        !handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-queued"),
        "quitting before delivery leaves the run unhandled in ui.json"
    );

    // Second launch: the detail is fetched again. Opening the chat delivers
    // the queued note once and only then persists the run as handled.
    let reopened = probe.attach(cx);
    reopened.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(
        cx,
        &reopened,
        "the undelivered completion is fetched again",
        |_| probe.door.request_count("run") == 2,
    );
    reopened.update(cx, |store, cx| store.select_session("s-queued", cx));
    probe.wait_until(
        cx,
        &reopened,
        "opening the chat shows the recovered note once",
        |store| {
            store.tile_for_session("s-queued").is_some()
                && recovered_note_count(
                    store,
                    "Recovered result from run run-queued: queued answer",
                ) == 1
        },
    );
    probe.wait_until(
        cx,
        &reopened,
        "delivering the recovered note persists its run",
        |store| store.ui.handled_runs.iter().any(|run| run == "run-queued"),
    );
    reopened.read_with(cx, |store, _| {
        assert_eq!(
            recovered_note_count(store, "run-queued"),
            1,
            "the queued note reached the opened tile exactly once"
        );
    });
    assert!(
        handled_runs(&read_ui(&probe))
            .iter()
            .any(|run| run == "run-queued"),
        "ui.json marks the run handled once the note was delivered"
    );
    let details_after_delivery = probe.door.request_count("run");
    assert_eq!(
        details_after_delivery, 2,
        "the delivery launch fetched the detail once more"
    );
    shutdown(cx, reopened);

    // Third launch: the now-handled run is not fetched or announced again.
    let third = probe.attach(cx);
    third.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(cx, &third, "the saved open chat restores", |store| {
        store.tile_for_session("s-queued").is_some()
    });
    let announced_again = probe.pump_until(cx, &third, Duration::from_millis(350), |store| {
        recovered_note_count(store, "run-queued") > 0
    });
    assert!(
        !announced_again,
        "after delivery the next relaunch neither recovers nor duplicates the note"
    );
    assert_eq!(
        probe.door.request_count("run"),
        details_after_delivery,
        "the handled run detail is not fetched on the following launch"
    );
    shutdown(cx, third);
}

/// Each bound chat restores its own model/variant/agent. Choosing the defaults
/// on a second chat clears the app-wide new-draft seeds, which must not strip
/// the first chat's `low`/`build` picks when both are reopened.
#[gpui::test]
fn per_session_composer_picks_survive_gui_relaunch(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b7-composer-relaunch");
    let alpha = dir(&probe, "alpha");
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([
            session("s-low", "Low chat"),
            session("s-other", "Other chat")
        ])
    )]));
    seed_ui(&probe, &alpha, &["s-low", "s-other"]);
    let store = probe.attach(cx);
    store.update(cx, |store, cx| store.select_session("s-low", cx));
    probe.wait_until(cx, &store, "the low chat tile opens", |store| {
        store.tile_for_session("s-low").is_some()
    });
    let low_key = store.update(cx, |store, _| {
        let key = store
            .tile_for_session("s-low")
            .expect("low tile")
            .key
            .clone();
        store.set_tile_model(&key, Some("model-a".into()));
        store.set_tile_variant(&key, Some("low".into()));
        store.set_tile_agent(&key, Some("build".into()));
        key
    });
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&low_key).expect("low tile");
        assert_eq!(tile.selected_model.as_deref(), Some("model-a"));
        assert_eq!(tile.selected_variant.as_deref(), Some("low"));
        assert_eq!(tile.selected_agent.as_deref(), Some("build"));
        let saved = store
            .ui
            .composer_by_session
            .get("s-low")
            .expect("low chat saved per-session pick");
        assert_eq!(saved.model.as_deref(), Some("model-a"));
        assert_eq!(saved.variant.as_deref(), Some("low"));
        assert_eq!(saved.agent.as_deref(), Some("build"));
    });

    // A second bound chat goes back to every default; this clears the global
    // new-draft seeds and saves its own row without touching s-low's.
    store.update(cx, |store, cx| store.select_session("s-other", cx));
    probe.wait_until(cx, &store, "the other chat tile opens", |store| {
        store.tile_for_session("s-other").is_some()
    });
    let other_key = store.update(cx, |store, _| {
        let key = store
            .tile_for_session("s-other")
            .expect("other tile")
            .key
            .clone();
        store.set_tile_model(&key, Some(DEFAULT_MODEL_ENTRY.into()));
        store.set_tile_variant(&key, Some(DEFAULT_VARIANT_ENTRY.into()));
        store.set_tile_agent(&key, Some(DEFAULT_AGENT_ENTRY.into()));
        key
    });
    store.read_with(cx, |store, _| {
        assert_eq!(store.ui.model, None, "global model seed cleared");
        assert_eq!(store.ui.variant, None, "global variant seed cleared");
        assert_eq!(store.ui.agent, None, "global agent seed cleared");
        let saved_low = store
            .ui
            .composer_by_session
            .get("s-low")
            .expect("low chat row");
        assert_eq!(saved_low.model.as_deref(), Some("model-a"));
        assert_eq!(saved_low.variant.as_deref(), Some("low"));
        assert_eq!(saved_low.agent.as_deref(), Some("build"));
        let saved_other = store
            .ui
            .composer_by_session
            .get("s-other")
            .expect("other chat row");
        assert_eq!(saved_other.variant.as_deref(), Some(DEFAULT_VARIANT_ENTRY));
    });
    let persisted = read_ui(&probe);
    assert_eq!(
        persisted["composer_by_session"]["s-low"]["variant"], "low",
        "ui.json carries the low pick: {persisted}"
    );
    assert_eq!(
        persisted["composer_by_session"]["s-low"]["agent"], "build",
        "ui.json carries the bound agent: {persisted}"
    );
    assert_eq!(
        persisted["composer_by_session"]["s-other"]["model"],
        DEFAULT_MODEL_ENTRY
    );
    let alpha_entry = persisted["workspaces"]
        .as_array()
        .and_then(|workspaces| {
            workspaces
                .iter()
                .find(|entry| entry["path"] == alpha.as_str())
        })
        .unwrap_or_else(|| panic!("alpha workspace persisted: {persisted}"));
    assert!(
        alpha_entry["open_sessions"].as_array().is_some_and(|open| {
            open.iter().any(|id| id == "s-low") && open.iter().any(|id| id == "s-other")
        }),
        "both chats were left tiled: {persisted}"
    );
    shutdown(cx, store);

    let reopened = probe.attach(cx);
    reopened.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(cx, &reopened, "both saved chats restore", |store| {
        store.tile_for_session("s-low").is_some() && store.tile_for_session("s-other").is_some()
    });
    reopened.read_with(cx, |store, _| {
        let low = store.tile_for_session("s-low").expect("restored low chat");
        assert_eq!(
            low.selected_model.as_deref(),
            Some("model-a"),
            "the low chat keeps its model, not the other chat's default seed"
        );
        assert_eq!(
            low.selected_variant.as_deref(),
            Some("low"),
            "variant low must not reopen as (default) after relaunch"
        );
        assert_eq!(
            low.selected_agent.as_deref(),
            Some("build"),
            "the low chat keeps its agent"
        );
        assert!(
            low.variants.iter().any(|variant| variant == "low"),
            "the restored picker offers low: {:?}",
            low.variants
        );
        let other = store
            .tile_for_session("s-other")
            .expect("restored other chat");
        assert_eq!(
            other.selected_model.as_deref(),
            Some(DEFAULT_MODEL_ENTRY),
            "the other chat keeps its own default pick"
        );
        assert_eq!(
            other.selected_variant.as_deref(),
            Some(DEFAULT_VARIANT_ENTRY),
            "the other chat keeps its own (default) pick"
        );
    });
    let _ = other_key;
    shutdown(cx, reopened);
}

/// A pick made while the composer is still a draft is saved under the session
/// id the runtime names after the first prompt, so restoring that chat later
/// shows `low` instead of `(default)`.
#[gpui::test]
fn draft_variant_low_survives_first_send_binding_and_relaunch(cx: &mut TestAppContext) {
    let probe = RuntimeProbe::begin("store-b7-draft-bind");
    let alpha = dir(&probe, "alpha");
    probe
        .door
        .set_workspaces(json!([workspace(&alpha, "alpha", json!([]))]));
    seed_ui(&probe, &alpha, &[]);
    let store = probe.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.new_chat_for_workspace(&alpha, cx);
        let key = store.focused_tile_key().expect("draft tile");
        store.set_tile_model(&key, Some("model-a".into()));
        store.set_tile_variant(&key, Some("low".into()));
        store.set_tile_agent(&key, Some("build".into()));
        store.tile_by_key_mut(&key).unwrap().input = "first prompt with low".into();
        store.send_from_tile(&key, cx);
        key
    });
    probe.wait_until(cx, &store, "the draft prompt reaches run-prompt", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    // The fake runtime names the new session on run-state (the draft had no
    // session when its picker choices were made).
    probe.push(
        cx,
        &store,
        json!({
            "event": "run-state", "run": "run-1", "state": "running",
            "owner": "runtime", "harness": "opencode", "session": "s-new",
            "workspace": alpha, "background": false,
            "accepted": true, "sent": true
        }),
    );
    probe.wait_until(cx, &store, "the first prompt binds the session", |store| {
        store
            .tile_by_key(&key)
            .is_some_and(|tile| tile.session_id.as_deref() == Some("s-new"))
    });
    store.read_with(cx, |store, _| {
        let saved = store
            .ui
            .composer_by_session
            .get("s-new")
            .expect("binding the draft saved its picks under the session");
        assert_eq!(saved.model.as_deref(), Some("model-a"));
        assert_eq!(saved.variant.as_deref(), Some("low"));
        assert_eq!(saved.agent.as_deref(), Some("build"));
    });
    assert_eq!(
        read_ui(&probe)["composer_by_session"]["s-new"]["variant"],
        "low",
        "ui.json carries the draft's low pick under the new session id"
    );
    shutdown(cx, store);

    // The runtime now lists the new session; relaunch restores the chat.
    probe.door.set_workspaces(json!([workspace(
        &alpha,
        "alpha",
        json!([session("s-new", "New chat")])
    )]));
    let reopened = probe.attach(cx);
    reopened.update(cx, |store, cx| store.restore_previous_session(cx));
    probe.wait_until(cx, &reopened, "the bound chat restores", |store| {
        store.tile_for_session("s-new").is_some()
    });
    reopened.read_with(cx, |store, _| {
        let tile = store
            .tile_for_session("s-new")
            .expect("restored bound chat");
        assert_eq!(tile.selected_model.as_deref(), Some("model-a"));
        assert_eq!(
            tile.selected_variant.as_deref(),
            Some("low"),
            "a draft's low variant is still low after first send and relaunch"
        );
        assert_eq!(tile.selected_agent.as_deref(), Some("build"));
    });
    shutdown(cx, reopened);
}
