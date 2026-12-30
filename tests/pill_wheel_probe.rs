//! A wheel over the composer's effort, model and agent pills steps their selection.
//!
//! Scrolling forward moves to the next entry of the list, the opposite of the
//! transcript's own scroll direction; scrolling back moves to the previous
//! one. The model pill reads the same ordered catalog the model picker draws,
//! with the server-default row leading it.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;
use warp_agent::harness::HarnessId;
use warp_agent::store::{ChatItem, ChatLayout, DEFAULT_MODEL_ENTRY};
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

/// Scroll one notch over the named pill: positive is a forward tick.
fn wheel(cx: &mut VisualTestContext, selector: &'static str, dy: f32) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} draws"));
    cx.simulate_event(gpui::ScrollEvent {
        position: bounds.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(dy))),
        modifiers: gpui::Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    draw(cx);
}

fn mount<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
) -> (
    HomeGuard,
    gpui::Entity<warp_agent::store::Store>,
    &'a mut VisualTestContext,
) {
    let home = HomeGuard::new(name);
    init_theme(cx);
    home.door.set_models(json!({
        "models": ["p1/model-a", "p2/model-b", "p1/model-c"],
        "catalog": [
            {"key": "p1/model-a", "harness": "opencode", "variants": ["low"], "context_limit": 100000},
            {"key": "p2/model-b", "harness": "opencode", "variants": ["high"], "context_limit": 100000},
            {"key": "p1/model-c", "harness": "opencode", "variants": ["low"], "context_limit": 100000}
        ],
        "harnesses": [{"id": "opencode", "label": "OpenCode"}]
    }));
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    home.wait_until(cx, &store, "the model catalog lands", |store| {
        store.model_keys_for(&HarnessId::new("opencode")).len() == 3
    });
    store.update(cx, |store, cx| {
        store.settings.chat_layout = ChatLayout::Grid;
        store.sidebar_visible = false;
        let key = store.seed_probe_tile(
            &folder,
            "probe-chat",
            "Probe chat",
            vec![ChatItem::UserMessage {
                key: 0,
                text: "Hello".into(),
                created_ms: 1,
                attachments: Vec::new(),
            }],
            false,
            cx,
        );
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.harness = HarnessId::new("opencode");
            tile.selected_model = Some(DEFAULT_MODEL_ENTRY.into());
            tile.variants = vec!["low".into(), "medium".into(), "high".into()];
            tile.selected_variant = Some("medium".into());
        }
        store.focus_tile(&key, cx);
    });
    let handle = cx.open_window(gpui::size(gpui::px(900.), gpui::px(700.)), |_, cx| {
        WarpWindow::new(store.clone(), cx)
    });
    let _window = handle.root(cx).expect("root view");
    let vcx = VisualTestContext::from_window(handle.into(), cx).into_mut();
    draw(vcx);
    (home, store, vcx)
}

#[gpui_kit::gpui::test]
fn the_agent_pill_steps_the_picker_list_with_the_wheel(cx: &mut TestAppContext) {
    let (_home, store, cx) = mount(cx, "pill-wheel-agent");
    store.update(cx, |store, _| {
        store.agents = ["(default build)", "build", "plan", "general"]
            .into_iter()
            .map(str::to_string)
            .collect();
        if let Some(tile) = store.tile_by_key_mut("chat:probe-chat") {
            tile.selected_agent = Some("(default build)".into());
        }
    });
    draw(cx);
    let agent = |cx: &mut TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .tile_by_key("chat:probe-chat")
                .and_then(|tile| tile.selected_agent.clone())
        })
    };
    wheel(cx, "pill-agent", 1.0);
    assert_eq!(agent(cx).as_deref(), Some("build"));
    wheel(cx, "pill-agent", -1.0);
    assert_eq!(agent(cx).as_deref(), Some("(default build)"));
    wheel(cx, "pill-agent", -1.0);
    assert_eq!(agent(cx).as_deref(), Some("general"));
}

fn selected(
    store: &gpui::Entity<warp_agent::store::Store>,
    cx: &mut TestAppContext,
) -> (Option<String>, Option<String>) {
    store.read_with(cx, |store, _| {
        let tile = store
            .tile_by_key("chat:probe-chat")
            .expect("the probe tile");
        (tile.selected_model.clone(), tile.selected_variant.clone())
    })
}

#[gpui_kit::gpui::test]
fn the_effort_pill_steps_against_the_scroll_direction(cx: &mut TestAppContext) {
    let (_home, store, cx) = mount(cx, "pill-wheel-variant");
    let pill = "pill-variant";
    // The seeded effort sits on the middle tier.
    wheel(cx, pill, 1.0);
    assert_eq!(
        selected(&store, cx).1.as_deref(),
        Some("high"),
        "a forward tick moves the effort to the next tier"
    );
    wheel(cx, pill, -1.0);
    assert_eq!(
        selected(&store, cx).1.as_deref(),
        Some("medium"),
        "a backward tick moves the effort to the previous tier"
    );
}

#[gpui_kit::gpui::test]
fn the_model_pill_steps_the_picker_catalog_in_the_same_direction(cx: &mut TestAppContext) {
    let (_home, store, cx) = mount(cx, "pill-wheel-model");
    let pill = "pill-model";
    // Picker order is provider then name: Server default, p1/model-a,
    // p1/model-c, p2/model-b.
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some(DEFAULT_MODEL_ENTRY),
        "a fresh draft starts on the server default"
    );

    wheel(cx, pill, 1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some("p1/model-a"),
        "a forward tick leaves the server default for the first catalog model"
    );
    wheel(cx, pill, 1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some("p1/model-c"),
        "the next forward tick follows the picker's provider-then-name order"
    );
    wheel(cx, pill, -1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some("p1/model-a"),
        "a backward tick returns to the previous model"
    );

    // Wrapping forward from the server default steps to the last model when
    // the wheel goes backward, and past the last model wraps to the default.
    wheel(cx, pill, -1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some(DEFAULT_MODEL_ENTRY),
        "a backward tick from the first model returns to the server default"
    );
    wheel(cx, pill, -1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some("p2/model-b"),
        "a backward tick from the server default wraps to the last model"
    );
    wheel(cx, pill, 1.0);
    assert_eq!(
        selected(&store, cx).0.as_deref(),
        Some(DEFAULT_MODEL_ENTRY),
        "a forward tick past the last model wraps to the server default"
    );
}
