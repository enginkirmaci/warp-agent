//! The composer prompt wand: settings-selected optimizer model, the hidden
//! background run, the write-back into the composer, stale/cancel handling and
//! the editable skill file. Headless: a fake protocol-4 door and a scratch
//! HOME; no live harness, network or real window.

mod client_support;

use client_support::runtime::RuntimeProbe;
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use warp_agent::store::Store;
use warp_agent::ui::window::WarpWindow;
use warp_agent_core::settings::AppSettings;

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

fn settings_with_optimizer() -> Value {
    let mut value = serde_json::to_value(AppSettings::default()).expect("default settings");
    value["harnesses"]["opencode-v2"]["enabled"] = json!(true);
    value["default_harness"] = json!("opencode-v2");
    value["prompt_optimizer"] = json!({
        "enabled": true,
        "harness": "opencode-v2",
        "model": "openkodo/deepseek-v4.1-flash-1214"
    });
    value
}

fn models_for_optimizer() -> Value {
    json!({
        "models": ["openkodo/deepseek-v4.1-flash-1214"],
        "catalog": [{
            "key": "openkodo/deepseek-v4.1-flash-1214",
            "harness": "opencode-v2",
            "variants": ["off", "low", "high"],
            "context_limit": 100000
        }],
        "harnesses": [{"id": "opencode-v2", "label": "opencode v2"}]
    })
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn bounds_of(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(leaked)
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    let bounds =
        bounds_of(cx, selector).unwrap_or_else(|| panic!("{selector} draws a clickable control"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    draw(cx);
}

fn saved_optimizer(probe: &RuntimeProbe) -> Value {
    let text = std::fs::read_to_string(probe.settings_path()).expect("settings.json was written");
    let value: Value = serde_json::from_str(&text).expect("settings.json parses");
    value["prompt_optimizer"].clone()
}

struct PageEnv {
    old: Option<OsString>,
}

impl PageEnv {
    fn on() -> Self {
        let old = std::env::var_os("WARP_AGENT_PAGE");
        unsafe { std::env::set_var("WARP_AGENT_PAGE", "settings-optimizer") };
        Self { old }
    }
}

impl Drop for PageEnv {
    fn drop(&mut self) {
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var("WARP_AGENT_PAGE", value),
                None => std::env::remove_var("WARP_AGENT_PAGE"),
            }
        }
    }
}

fn setup_probe(cx: &mut TestAppContext, name: &str) -> (RuntimeProbe, gpui::Entity<Store>) {
    let probe = RuntimeProbe::begin(name);
    probe.door.set_settings(settings_with_optimizer());
    probe.door.set_models(models_for_optimizer());
    let store = probe.attach(cx);
    (probe, store)
}

#[gpui::test]
fn the_wand_rewrites_through_a_hidden_background_run_and_never_sends(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-run");
    assert!(
        store.read_with(cx, |store, _| store.prompt_optimizer_ready().is_ok()),
        "the settings-selected optimizer model resolves in the catalog"
    );

    let tile_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        store.set_tile_model(&tile_key, Some("openkodo/deepseek-v4.1-flash-1214".into()));
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "fix the failing tests".into();
        }
    });
    store.update(cx, |store, cx| store.optimize_prompt(&tile_key, cx));

    probe.wait_until(cx, &store, "the optimizer run is submitted", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    let request = probe
        .door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt on the wire");
    assert_eq!(request["background"], true);
    assert_eq!(request["workspace"], "general");
    assert_eq!(request["harness"], "opencode-v2");
    assert_eq!(request["model"], "openkodo/deepseek-v4.1-flash-1214");
    assert_eq!(request["variant"], "off");
    let prompt = request["prompt"].as_str().expect("prompt text");
    assert!(prompt.contains("Harness: opencode v2 [opencode-v2]"));
    assert!(prompt.contains("Model: openkodo/deepseek-v4.1-flash-1214"));
    assert!(prompt.contains("Reasoning effort: off"));
    assert!(prompt.contains("fix the failing tests"));
    assert!(prompt.ends_with(
        "The input above is complete — do not use any tools; reply with the final answer text directly."
    ));

    probe.door.add_run(json!({
        "run": "run-1",
        "state": "completed",
        "owner": "runtime",
        "harness": "opencode-v2",
        "workspace": "general",
        "background": true,
        "result": "```\nRewritten prompt for the failing tests\n```",
        "error": null,
        "cancel_requested": false,
        "recovery_attempts": 0
    }));
    probe.wait_until(cx, &store, "the rewrite lands in the composer", |store| {
        store
            .tile_by_key(&tile_key)
            .is_some_and(|tile| tile.input == "Rewritten prompt for the failing tests")
    });
    assert!(
        store.read_with(cx, |store, _| store
            .tile_by_key(&tile_key)
            .is_some_and(|tile| tile.items.is_empty() && tile.session_id.is_none())),
        "a successful rewrite adds no transcript item and binds no session"
    );
}

#[gpui::test]
fn a_draft_edit_and_a_cancel_discard_the_rewrite(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-stale");
    let tile_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "first draft".into();
        }
    });
    store.update(cx, |store, cx| store.optimize_prompt(&tile_key, cx));
    probe.wait_until(cx, &store, "the first optimizer run", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "edited while optimizing".into();
        }
    });
    probe.door.add_run(json!({
        "run": "run-1",
        "state": "completed",
        "owner": "runtime",
        "harness": "opencode-v2",
        "workspace": "general",
        "background": true,
        "result": "stale rewrite",
        "error": null,
        "cancel_requested": false,
        "recovery_attempts": 0
    }));
    probe.wait_until(cx, &store, "the stale rewrite is discarded", |store| {
        store.tile_by_key(&tile_key).is_some_and(|tile| {
            tile.input == "edited while optimizing"
                && tile.items.iter().any(|item| {
                    matches!(
                        item.as_ref(),
                        warp_agent::store::ChatItem::SystemNote { text, .. }
                            if text.contains("draft changed")
                    )
                })
        })
    });

    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "cancel this one".into();
        }
    });
    store.update(cx, |store, cx| store.optimize_prompt(&tile_key, cx));
    probe.wait_until(cx, &store, "the second optimizer run", |_| {
        probe.door.request_count("run-prompt") == 2
    });
    store.update(cx, |store, cx| store.cancel_prompt_optimize(&tile_key, cx));
    probe.wait_until(cx, &store, "the optimizer run is cancelled", |_| {
        probe.door.request_count("cancel") == 1
    });
    assert!(store.read_with(cx, |store, _| {
        !store.prompt_optimizing(&tile_key)
            && store
                .tile_by_key(&tile_key)
                .is_some_and(|tile| tile.input == "cancel this one")
    }));
}

#[gpui::test]
fn the_skill_file_is_editable_resettable_and_read_on_the_next_run(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-skill");
    let skill_file = probe
        .agent_dir()
        .join("assistant")
        .join("prompt-optimizer.md");
    probe.wait_until(cx, &store, "the skill state loads", |store| {
        store
            .prompt_template_loaded()
            .is_some_and(|loaded| loaded.content.contains("You are the prompt optimizer"))
    });
    store.update(cx, |store, _| {
        store.prompt_template_write("CUSTOM SKILL\n{draft}".into())
    });
    probe.wait_until(cx, &store, "the skill write settles", |store| {
        store
            .prompt_template_loaded()
            .is_some_and(|loaded| loaded.content == "CUSTOM SKILL\n{draft}" && loaded.customized)
    });
    assert!(skill_file.is_file(), "the skill file is written");
    store.update(cx, |store, _| store.prompt_template_reset());
    probe.wait_until(cx, &store, "the skill reset settles", |store| {
        store.prompt_template_loaded().is_some_and(|loaded| {
            loaded.content.contains("You are the prompt optimizer") && !loaded.customized
        })
    });

    // A custom skill is what the next run actually reads.
    store.update(cx, |store, _| {
        store.prompt_template_write("CUSTOM SKILL\n{draft}".into())
    });
    probe.wait_until(cx, &store, "the custom skill is written", |store| {
        store
            .prompt_template_loaded()
            .is_some_and(|loaded| loaded.content == "CUSTOM SKILL\n{draft}")
    });
    let tile_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "hello".into();
        }
    });
    store.update(cx, |store, cx| store.optimize_prompt(&tile_key, cx));
    probe.wait_until(cx, &store, "the custom skill run is submitted", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    let request = probe
        .door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt on the wire");
    let prompt = request["prompt"].as_str().expect("prompt text");
    assert!(prompt.starts_with("CUSTOM SKILL\nhello"));
}

#[gpui::test]
fn the_prompt_optimizer_settings_page_mounts_the_pickers_and_skill_manager(
    cx: &mut TestAppContext,
) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-settings");
    let page = PageEnv::on();
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    drop(page);
    assert!(
        bounds_of(cx, "settings-row-OptimizerModel").is_some(),
        "the optimizer model row renders"
    );
    assert!(
        bounds_of(cx, "settings-row-OptimizerEffort").is_some(),
        "the fixed effort policy row renders"
    );
    assert!(
        bounds_of(cx, "optimizer-model-dd-toggle").is_some(),
        "the optimizer model picker renders"
    );
    assert!(
        bounds_of(cx, "template-row-prompt-optimizer").is_some(),
        "the shared skill manager row renders"
    );
    assert!(
        bounds_of(cx, "template-edit-prompt-optimizer").is_some(),
        "the skill Edit action renders"
    );
    let edit = bounds_of(cx, "template-edit-prompt-optimizer").expect("Edit bounds");
    cx.simulate_click(edit.center(), gpui::Modifiers::default());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        probe.pump(cx, &store);
        draw(cx);
        if bounds_of(cx, "template-ready-prompt-optimizer").is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the skill editor seeds"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        bounds_of(cx, "template-editor-prompt-optimizer").is_some(),
        "the embedded skill editor opens"
    );
    let _ = probe;
    let _ = window;
}

#[gpui::test]
fn the_optimizer_switch_hides_the_wand_and_lands_on_disk(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-enabled");
    store.update(cx, |store, cx| {
        store.new_chat(cx);
    });
    let tile_key = store.read_with(cx, |store, _| {
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "hello".into();
        }
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    assert!(
        bounds_of(cx, "prompt-wand").is_some(),
        "the wand shows while the optimizer is enabled"
    );

    click(cx, "rail-settings");
    click(cx, "settings-section-Prompt optimizer");
    assert!(
        bounds_of(cx, "settings-row-Enabled").is_some(),
        "the optimizer master switch renders"
    );
    assert!(
        bounds_of(cx, "switch-Enabled").is_some(),
        "the master switch is clickable"
    );
    click(cx, "switch-Enabled");
    probe.wait_until(cx, &store, "the optimizer switch lands on disk", |_| {
        saved_optimizer(&probe)["enabled"] == json!(false)
    });
    assert!(
        store.read_with(cx, |store, _| !store.settings.prompt_optimizer.enabled),
        "the click writes the live optimizer switch"
    );
    assert!(
        store.read_with(cx, |store, _| store.prompt_optimizer_ready().is_err()),
        "a disabled optimizer cannot start a run"
    );

    click(cx, "rail-chats");
    assert!(
        bounds_of(cx, "prompt-wand").is_none(),
        "the wand is hidden while the optimizer is off"
    );

    click(cx, "rail-settings");
    click(cx, "switch-Enabled");
    probe.wait_until(cx, &store, "the optimizer switch turns back on", |_| {
        saved_optimizer(&probe)["enabled"] == json!(true)
    });
    click(cx, "rail-chats");
    assert!(
        bounds_of(cx, "prompt-wand").is_some(),
        "the wand returns when the optimizer is enabled again"
    );
    let _ = window;
}

#[gpui::test]
fn the_optimizer_harness_and_model_choices_survive_a_reopen(cx: &mut TestAppContext) {
    init_theme(cx);
    let probe = RuntimeProbe::begin("prompt-wand-saved");
    let mut settings = serde_json::to_value(AppSettings::default()).expect("default settings");
    settings["harnesses"]["opencode-v2"]["enabled"] = json!(true);
    settings["prompt_optimizer"] = json!({
        "enabled": true,
        "harness": "opencode",
        "model": null
    });
    probe.door.set_settings(settings);
    probe.door.set_models(json!({
        "models": ["opencode/model-a", "openkodo/deepseek-v4.1-flash-1214"],
        "catalog": [
            {
                "key": "opencode/model-a",
                "harness": "opencode",
                "variants": ["low"],
                "context_limit": 100000
            },
            {
                "key": "openkodo/deepseek-v4.1-flash-1214",
                "harness": "opencode-v2",
                "variants": ["off", "low", "high"],
                "context_limit": 100000
            }
        ],
        "harnesses": [
            {"id": "opencode", "label": "OpenCode"},
            {"id": "opencode-v2", "label": "opencode v2"}
        ]
    }));
    let store = probe.attach(cx);
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    click(cx, "rail-settings");
    click(cx, "settings-section-Prompt optimizer");

    click(cx, "settings-optimizer-harness-opencode-v2");
    probe.wait_until(cx, &store, "the optimizer harness lands on disk", |_| {
        saved_optimizer(&probe)["harness"] == json!("opencode-v2")
    });
    assert_eq!(
        saved_optimizer(&probe)["model"],
        Value::Null,
        "switching the optimizer harness clears the model that belonged to the old one"
    );

    click(cx, "optimizer-model-dd-toggle");
    click(cx, "model-openkodo/deepseek-v4.1-flash-1214");
    probe.wait_until(cx, &store, "the optimizer model lands on disk", |_| {
        saved_optimizer(&probe)["model"] == json!("openkodo/deepseek-v4.1-flash-1214")
    });
    assert!(
        store.read_with(cx, |store, _| store.prompt_optimizer_ready().is_ok()),
        "the saved optimizer model resolves in the catalog"
    );

    click(cx, "rail-chats");
    click(cx, "rail-settings");
    let field = window.read_with(cx, |window, cx| {
        window
            .settings_field_for_probe("optimizer_model", cx)
            .map(|(_, value)| value)
    });
    assert_eq!(
        field.as_deref(),
        Some("openkodo/deepseek-v4.1-flash-1214"),
        "reopening Settings shows the saved optimizer model"
    );
    let _ = window;
}

#[gpui::test]
fn the_wand_floats_over_the_composer_textbox_top_right(cx: &mut TestAppContext) {
    init_theme(cx);
    let (_probe, store) = setup_probe(cx, "prompt-wand-placement");
    store.update(cx, |store, cx| {
        store.new_chat(cx);
    });
    let tile_key = store.read_with(cx, |store, _| {
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "hello".into();
        }
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    let wand = bounds_of(cx, "prompt-wand").expect("the wand renders");
    let field = bounds_of(cx, "composer-field").expect("the composer field renders");
    let well = bounds_of(cx, "composer-well").expect("the composer well renders");
    assert!(
        wand.left() >= well.left()
            && wand.right() <= well.right()
            && wand.top() >= well.top()
            && wand.bottom() <= well.bottom(),
        "the wand floats inside the composer well rather than its own section"
    );
    assert!(
        wand.bottom() > field.top()
            && wand.top() < field.bottom()
            && well.right() - wand.right() <= gpui::px(12.),
        "the wand overlaps the textbox's vertical band at its top-right ({wand:?} vs field {field:?})"
    );
    let _ = window;
}

#[gpui::test]
fn a_fresh_draft_on_an_app_scoped_harness_can_press_the_wand(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-fresh-draft");
    // The real status snapshot reports the app-scoped harnesses ready; they
    // have no per-workspace runtime row, so a fresh draft must read this row.
    probe.push(
        cx,
        &store,
        json!({
            "event": "status",
            "data": {
                "workspaces": [],
                "harnesses": [
                    {"id": "opencode-v2", "state": "ready"}
                ]
            }
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the app-scoped harnesses report ready",
        |store| {
            store
                .harness_server(&warp_agent::harness::HarnessId::new("opencode-v2"))
                .live
        },
    );
    store.update(cx, |store, cx| {
        store.new_chat(cx);
    });
    let tile_key = store.read_with(cx, |store, _| {
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.harness = warp_agent::harness::HarnessId::new("opencode-v2");
            tile.input = "hello".into();
        }
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);
    let (connected, optimizer_ok) = store.read_with(cx, |store, _| {
        (
            store
                .tile_by_key(&tile_key)
                .is_some_and(|tile| store.tile_connected(tile)),
            store.prompt_optimizer_ready().is_ok(),
        )
    });
    assert!(
        connected,
        "the app-scoped harness's ready row connects the draft"
    );
    assert!(optimizer_ok, "the optimizer settings resolve");
    let wand = bounds_of(cx, "prompt-wand").expect("the wand renders");
    cx.simulate_click(wand.center(), gpui::Modifiers::default());
    assert!(
        store.read_with(cx, |store, _| store.prompt_optimizing(&tile_key)),
        "the wand click starts an optimization"
    );
    probe.wait_until(
        cx,
        &store,
        "the wand click submits the optimizer run",
        |_| probe.door.request_count("run-prompt") == 1,
    );
    let _ = window;
}

#[gpui::test]
fn undo_restores_the_original_draft_and_brings_the_wand_back(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-undo");
    probe.push(
        cx,
        &store,
        json!({
            "event": "status",
            "data": {
                "workspaces": [],
                "harnesses": [
                    {"id": "opencode-v2", "state": "ready"}
                ]
            }
        }),
    );
    probe.wait_until(
        cx,
        &store,
        "the app-scoped harnesses report ready",
        |store| {
            store
                .harness_server(&warp_agent::harness::HarnessId::new("opencode-v2"))
                .live
        },
    );
    store.update(cx, |store, cx| {
        store.new_chat(cx);
    });
    let tile_key = store.read_with(cx, |store, _| {
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.harness = warp_agent::harness::HarnessId::new("opencode-v2");
            tile.input = "fix the failing tests".into();
        }
    });
    let store_for_window = store.clone();
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store_for_window, cx));
    draw(cx);

    let wand = bounds_of(cx, "prompt-wand").expect("the wand renders");
    cx.simulate_click(wand.center(), gpui::Modifiers::default());
    probe.wait_until(cx, &store, "the optimizer run is submitted", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    probe.door.add_run(json!({
        "run": "run-1",
        "state": "completed",
        "owner": "runtime",
        "harness": "opencode-v2",
        "workspace": "general",
        "background": true,
        "result": "Rewritten prompt",
        "error": null,
        "cancel_requested": false,
        "recovery_attempts": 0
    }));
    probe.wait_until(cx, &store, "the rewrite lands in the composer", |store| {
        store
            .tile_by_key(&tile_key)
            .is_some_and(|tile| tile.input == "Rewritten prompt")
    });
    draw(cx);
    assert!(
        bounds_of(cx, "prompt-wand-undo").is_some(),
        "undo replaces the wand after a rewrite"
    );
    assert!(
        bounds_of(cx, "prompt-wand").is_none(),
        "the wand is gone while undo is offered"
    );

    let undo = bounds_of(cx, "prompt-wand-undo").expect("undo bounds");
    cx.simulate_click(undo.center(), gpui::Modifiers::default());
    draw(cx);
    assert_eq!(
        store.read_with(cx, |store, _| store
            .tile_by_key(&tile_key)
            .map(|tile| tile.input.clone())),
        Some("fix the failing tests".to_string()),
        "one click restores the original draft"
    );
    assert!(
        bounds_of(cx, "prompt-wand-undo").is_none(),
        "undo goes away after it is used"
    );
    assert!(
        bounds_of(cx, "prompt-wand").is_some(),
        "the wand returns after undo"
    );
    let _ = window;
}

#[gpui::test]
fn the_optimizer_prompt_carries_recent_conversation_context(cx: &mut TestAppContext) {
    init_theme(cx);
    let (probe, store) = setup_probe(cx, "prompt-wand-context");
    let tile_key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile_key().expect("new chat tile")
    });
    store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&tile_key) {
            tile.input = "fix it".into();
            tile.items
                .push(Arc::new(warp_agent::store::ChatItem::UserMessage {
                    key: 1,
                    text: "we use opencode-v2 in this repo".into(),
                    created_ms: 1,
                    attachments: Vec::new(),
                }));
            tile.items
                .push(Arc::new(warp_agent::store::ChatItem::AssistantText {
                    key: "a1".into(),
                    text: "noted".into(),
                    meta_label: String::new(),
                    created_ms: 2,
                }));
        }
    });
    store.update(cx, |store, cx| store.optimize_prompt(&tile_key, cx));
    probe.wait_until(cx, &store, "the optimizer run is submitted", |_| {
        probe.door.request_count("run-prompt") == 1
    });
    let request = probe
        .door
        .requests()
        .into_iter()
        .find(|frame| frame["cmd"] == "run-prompt")
        .expect("run-prompt on the wire");
    let prompt = request["prompt"].as_str().expect("prompt text");
    assert!(prompt.contains("User: we use opencode-v2 in this repo"));
    assert!(prompt.contains("Assistant: noted"));
    assert!(
        !prompt.contains("(no earlier messages in this chat)"),
        "real conversation context replaces the empty-context marker"
    );
}
