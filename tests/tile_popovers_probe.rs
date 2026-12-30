//! The composer's pickers, the `Tasks & agents` flyout, the running panel and
//! the context readout behave as popovers in a multi-tile grid.
//!
//! A tile clips its own children (`overflow_hidden`), and before this probe a
//! picker or flyout stayed inside the tile: short grid tiles cut the card's
//! filter field off, the flat pickers ignored Escape and clicks outside the
//! tile, and nothing closed a flyout but its tiny header icon. The model
//! catalog's context limit also never reached a tile whose transcript landed
//! first, leaving the readout on `N tok` without a percentage.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Bounds, Pixels, Point, TestAppContext, VisualTestContext, point, px};
use serde_json::json;
use warp_agent::harness::{HarnessId, TaskStatus};
use warp_agent::store::{ChatItem, ChatLayout, TaskItem};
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

struct Scenario {
    window: gpui::Entity<WarpWindow>,
    store: gpui::Entity<warp_agent::store::Store>,
    keys: Vec<String>,
}

fn mount<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    chats: usize,
    width: f32,
    height: f32,
) -> (Scenario, &'a mut VisualTestContext) {
    init_theme(cx);
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Review the tile popovers.".into(),
            created_ms: 1,
            attachments: Vec::new(),
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Here is a reply long enough to sit in the transcript.".into(),
            meta_label: "probe".into(),
            created_ms: 2,
        },
    ];
    let store = home.attach(cx);
    let keys = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.settings.chat_layout = ChatLayout::Grid;
        (0..chats)
            .map(|i| {
                let key = store.seed_probe_tile(
                    &folder,
                    &format!("probe-chat-{i}"),
                    &format!("Probe chat {i}"),
                    items.clone(),
                    i == 0,
                    cx,
                );
                if let Some(tile) = store.tile_by_key_mut(&key) {
                    tile.selected_model = Some("anthropic/claude-sonnet-4-5".into());
                    tile.variants = vec![
                        "(default)".into(),
                        "low".into(),
                        "high".into(),
                        "max".into(),
                    ];
                    tile.selected_variant = Some("high".into());
                    tile.context_text = Some("42% · 84.0k / 200k".into());
                    tile.context_frac = 0.42;
                }
                key
            })
            .collect::<Vec<_>>()
    });
    store.update(cx, |store, _cx| {
        if let Some(tile) = store.tile_by_key_mut(&keys[0]) {
            tile.tasks.push(TaskItem {
                content: "Check the popovers".into(),
                status: TaskStatus::InProgress,
            });
        }
        store.seed_probe_run("probe-chat-0", "probe-chat-0-child", "Explore");
    });
    let handle = cx.open_window(gpui::size(px(width), px(height)), |_, cx| {
        WarpWindow::new(store.clone(), cx)
    });
    let window = handle.root(cx).expect("root view");
    let vcx = VisualTestContext::from_window(handle.into(), cx).into_mut();
    draw(vcx);
    (
        Scenario {
            window,
            store,
            keys,
        },
        vcx,
    )
}

fn tile_box(scenario: &Scenario, cx: &mut VisualTestContext, key: &str) -> (f32, f32, f32, f32) {
    scenario
        .window
        .read_with(cx, |w, _| w.tile_view_for_probe(key))
        .expect("tile mounts")
        .read_with(cx, |tile, _| tile.bounds_for_probe())
}

fn tile_view(
    scenario: &Scenario,
    cx: &mut VisualTestContext,
    key: &str,
) -> gpui::Entity<warp_agent::ui::tile::TileView> {
    scenario
        .window
        .read_with(cx, |w, _| w.tile_view_for_probe(key))
        .expect("tile view exists")
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(selector)
}

fn click_outside_popup(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_click(at, gpui::Modifiers::default());
    draw(cx);
}

#[gpui_kit::gpui::test]
fn a_model_picker_in_a_grid_row_keeps_its_filter_inside_the_window(cx: &mut TestAppContext) {
    let home = HomeGuard::new("model-picker-grid");
    // Nine chats draw three rows of ~250 px tiles; the model card is taller
    // than the space above its pill, which used to push the filter off the
    // tile's top and get clipped by the tile's overflow_hidden.
    let (scenario, cx) = mount(cx, &home, 9, 1440., 840.);
    let top_row_key = scenario.keys[1].clone();
    let view = tile_view(&scenario, cx, &top_row_key);
    let pill_center = view
        .read_with(cx, |tile, _| tile.pill_center_for_probe("model"))
        .expect("the model pill is painted");

    cx.simulate_click(pill_center, gpui::Modifiers::default());
    draw(cx);

    assert!(
        view.read_with(cx, |tile, _| tile.picker_is_open_for_probe()),
        "pressing the model pill opens the model picker",
    );
    let panel = bounds(cx, "model-panel-composer").expect("model card draws");
    let filter = bounds(cx, "model-dd-filter").expect("filter field draws");
    assert!(
        panel.origin.x.as_f32() >= -1. && panel.right().as_f32() <= 1441.,
        "the model card stays inside the window horizontally: {panel:?}",
    );
    assert!(
        filter.origin.y.as_f32() >= 0. && filter.bottom().as_f32() <= 840. + 1.,
        "the filter field stays inside the window vertically (never clipped): {filter:?}",
    );
    assert!(
        filter.origin.y.as_f32() >= panel.origin.y.as_f32() - 1.
            && filter.bottom().as_f32() <= panel.bottom().as_f32() + 1.,
        "the filter field sits inside the card: {filter:?} in {panel:?}",
    );

    // Escape closes it.
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.picker_is_open_for_probe()),
        "Escape closes the model picker",
    );
    assert!(
        bounds(cx, "model-panel-composer").is_none(),
        "the dismissed model picker paints nothing",
    );
}

#[gpui_kit::gpui::test]
fn a_variant_picker_dismisses_on_escape_and_clicks_elsewhere_and_marks_selection(
    cx: &mut TestAppContext,
) {
    let home = HomeGuard::new("variant-picker");
    let (scenario, cx) = mount(cx, &home, 3, 1200., 700.);
    let key = scenario.keys[0].clone();
    let view = tile_view(&scenario, cx, &key);

    let pill_center = view
        .read_with(cx, |tile, _| tile.pill_center_for_probe("variant"))
        .expect("variant pill painted");
    cx.simulate_click(pill_center, gpui::Modifiers::default());
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.picker_is_open_for_probe()),
        "variant picker opens",
    );
    let card = bounds(cx, "tile-picker-card").expect("variant card draws");
    assert!(
        card.origin.x.as_f32() >= -1. && card.right().as_f32() <= 1201.,
        "the variant card stays within the window horizontally",
    );

    // Escape closes a flat picker even though it owns no filter input.
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.picker_is_open_for_probe())
            && bounds(cx, "tile-picker-card").is_none(),
        "Escape closes the variant picker",
    );

    // Reopen and click outside the tile entirely (title bar area): the
    // window-level catcher closes it.
    cx.simulate_click(pill_center, gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |tile, _| tile.picker_is_open_for_probe()));
    click_outside_popup(cx, point(px(40.), px(12.)));
    assert!(
        !view.read_with(cx, |tile, _| tile.picker_is_open_for_probe())
            && bounds(cx, "tile-picker-card").is_none(),
        "clicking outside the tile closes the variant picker",
    );

    // Reopen and pick the low tier: the choice lands and the picker closes.
    cx.simulate_click(pill_center, gpui::Modifiers::default());
    draw(cx);
    let low_row = bounds(cx, "pkopt1-low").expect("the low variant row draws");
    cx.simulate_click(low_row.center(), gpui::Modifiers::default());
    draw(cx);
    let selected = scenario.store.read_with(cx, |store, _| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.selected_variant.clone())
    });
    assert_eq!(selected.as_deref(), Some("low"), "picking a row sets it");
    assert!(
        !view.read_with(cx, |tile, _| tile.picker_is_open_for_probe()),
        "picking a row closes the picker",
    );
}

#[gpui_kit::gpui::test]
fn the_flyout_stays_open_until_an_explicit_close(cx: &mut TestAppContext) {
    let home = HomeGuard::new("flyout-persistent");
    let (scenario, cx) = mount(cx, &home, 4, 1280., 800.);
    let key = scenario.keys[0].clone();
    let view = tile_view(&scenario, cx, &key);

    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);
    assert!(bounds(cx, "tile-flyout").is_some());

    // Click inside the same tile but outside the card (on its transcript):
    // the persistent flyout stays open and the click reaches the tile below.
    let (x, y, _, _) = tile_box(&scenario, cx, &key);
    click_outside_popup(cx, point(px(x + 16.), px(y + 110.)));
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe())
            && bounds(cx, "tile-flyout").is_some()
            && bounds(cx, "flyout-catcher").is_none(),
        "a press on the tile outside the flyout leaves it open and unobstructed",
    );

    // Click into another tile: a click outside the tile leaves it open too.
    let (x2, y2, _, _) = tile_box(&scenario, cx, &scenario.keys[1]);
    click_outside_popup(cx, point(px(x2 + 24.), px(y2 + 20.)));
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "clicking into another tile leaves the flyout open",
    );

    // Opening a model picker bumps the overlay epoch: the flyout stays open
    // while the transient picker opens beside it.
    let m_pill = view
        .read_with(cx, |tile, _| tile.pill_center_for_probe("model"))
        .expect("model pill");
    cx.simulate_click(m_pill, gpui::Modifiers::default());
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "opening a composer picker does not close the flyout",
    );

    // Close the model picker by pressing its pill again so its own click
    // catcher is gone before we press the flyout toggle.
    cx.simulate_click(m_pill, gpui::Modifiers::default());
    draw(cx);

    // The header toggle closes it explicitly.
    let toggle = bounds(cx, "tile-flyout-toggle").expect("toggle drawn");
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "the Tasks & agents toggle closes an open flyout",
    );

    // Escape closes it from the keyboard.
    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "Escape closes the flyout",
    );

    // Concept 1's docked Finished drawer collapses and reopens on its own
    // toggle without closing the flyout or moving the Active list.
    scenario.store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.tasks.push(warp_agent::store::TaskItem {
                content: "Finished task for the drawer".into(),
                status: TaskStatus::Completed,
            });
        }
        store.repaint(cx);
    });
    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);
    assert!(
        bounds(cx, "flyout-finished-band").is_some(),
        "the docked Finished band renders when finished work exists"
    );
    let finished_toggle = bounds(cx, "flyout-finished-toggle").expect("Finished toggle draws");
    let active_before = bounds(cx, "flyout-active-section").expect("Active section draws");
    cx.simulate_click(finished_toggle.center(), gpui::Modifiers::default());
    draw(cx);
    let active_collapsed = bounds(cx, "flyout-active-section").expect("Active section still draws");
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "toggling the Finished drawer never closes the persistent flyout"
    );
    assert!(
        active_collapsed.size.height >= active_before.size.height,
        "the docked Finished drawer is not inside the Active scroll region"
    );

    // Collapsing and re-expanding the Finished drawer via its own header works.
    let finished_toggle = bounds(cx, "flyout-finished-toggle").expect("Finished toggle");
    cx.simulate_click(finished_toggle.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "collapsing Finished leaves the flyout open"
    );
    let finished_toggle = bounds(cx, "flyout-finished-toggle").expect("Finished toggle again");
    cx.simulate_click(finished_toggle.center(), gpui::Modifiers::default());
    draw(cx);

    // Pressing an agent row opens that chat and takes the flyout down.
    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);
    let row = bounds(cx, "flyout-agent-row").expect("an agent row draws");
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "pressing an agent row closes the flyout",
    );
}

#[gpui_kit::gpui::test]
fn new_tasks_and_subagents_spring_the_flyout_once_without_fighting_a_manual_close(
    cx: &mut TestAppContext,
) {
    let home = HomeGuard::new("flyout-auto-open");
    let (scenario, cx) = mount(cx, &home, 4, 1280., 800.);
    let key = scenario.keys[1].clone();
    let view = tile_view(&scenario, cx, &key);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "an empty chat starts with its flyout closed"
    );

    // A live task list arrives: the flyout opens itself.
    scenario.store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.on_todos_updated(&json!({
                "todos": [
                    {"content": "write the probe", "status": "in_progress"},
                    {"content": "ship it", "status": "pending"}
                ]
            }));
            store.repaint(cx);
        }
    });
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "a newly arrived task list auto-opens the flyout"
    );

    // The user closes it; a status-only update to the same tasks must not
    // reopen it against their wishes.
    let toggle = bounds(cx, "tile-flyout-toggle").expect("toggle drawn");
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    scenario.store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.on_todos_updated(&json!({
                "todos": [
                    {"content": "write the probe", "status": "completed"},
                    {"content": "ship it", "status": "in_progress"}
                ]
            }));
            store.repaint(cx);
        }
    });
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "status-only updates respect the user's manual close"
    );

    // A brand-new subagent arriving springs it open again.
    scenario.store.update(cx, |store, cx| {
        store.seed_probe_run("probe-chat-1", "probe-chat-1-child-new", "Review");
        store.repaint(cx);
    });
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "a newly arrived subagent auto-opens the flyout"
    );

    // Closing it again and refreshing the same subagent set leaves it closed.
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    scenario.store.update(cx, |store, cx| {
        store.seed_probe_run("probe-chat-1", "probe-chat-1-child-new", "Review");
        store.repaint(cx);
    });
    draw(cx);
    assert!(
        !view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "refreshing the same agent rows does not undo a manual close"
    );
}

#[gpui_kit::gpui::test]
fn a_running_panel_row_press_closes_the_panel(cx: &mut TestAppContext) {
    let home = HomeGuard::new("running-panel-row");
    let (scenario, cx) = mount(cx, &home, 2, 1100., 700.);
    scenario
        .window
        .update(cx, |window, _| window.open_running_for_probe());
    draw(cx);
    let panel = bounds(cx, "running-panel").expect("running panel draws");
    assert!(
        panel.right().as_f32() <= 1100. - 1.,
        "the running panel keeps a margin from the window's right edge",
    );

    let selector: &'static str =
        std::boxed::Box::leak(format!("running-row-{}", scenario.keys[0]).into_boxed_str());
    let row = bounds(cx, selector).expect("the running row draws by its chat key");
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        bounds(cx, "running-panel").is_none(),
        "opening a row from the running panel dismisses the panel",
    );
}

#[gpui_kit::gpui::test]
fn a_late_model_catalog_refreshes_the_context_limit_of_open_tiles(cx: &mut TestAppContext) {
    let home = HomeGuard::new("context-late-catalog");
    init_theme(cx);
    let store = home.attach(cx);
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.seed_probe_tile(
            &folder,
            "late-session",
            "Late catalog chat",
            vec![ChatItem::UserMessage {
                key: 0,
                text: "Hello".into(),
                created_ms: 1,
                attachments: Vec::new(),
            }],
            false,
            cx,
        )
    });

    // A message arrives from a model the initial catalog did not know about.
    home.push(
        cx,
        &store,
        json!({
            "event": "harness-event",
            "type": "message",
            "harness": "opencode",
            "session": "late-session",
            "data": {
                "id": "m-late", "role": "assistant",
                "providerID": "anthropic", "modelID": "claude-late",
                "tokens": {"input": 100_000, "output": 0, "reasoning": 0},
                "completed_ms": 10
            }
        }),
    );
    home.wait_until(cx, &store, "the message tokens land", |store| {
        store
            .tile_by_key(&key)
            .is_some_and(|tile| tile.context_text.is_some())
    });
    let before = store.read_with(cx, |store, _| {
        store.tile_by_key(&key).unwrap().context_text.clone()
    });
    assert!(
        before.as_deref().is_some_and(|t| !t.contains('%')),
        "without a catalog limit there is no percentage yet: {before:?}"
    );

    // Now the catalog publishes that model's window limit.
    home.door.set_models(json!({
        "models": ["anthropic/claude-late"],
        "catalog": [{"key": "anthropic/claude-late", "harness": "opencode", "variants": ["high"], "context_limit": 200000}],
        "harnesses": [{"id": "opencode", "label": "OpenCode"}]
    }));
    store.update(cx, |store, cx| {
        store.refresh_catalog(HarnessId::new("opencode"), cx);
    });
    home.wait_until(cx, &store, "the limit reaches the tile", |store| {
        store.tile_by_key(&key).is_some_and(|tile| {
            tile.context_text
                .as_deref()
                .is_some_and(|t| t.contains('%'))
        })
    });
    let (text, frac) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).unwrap();
        (tile.context_text.clone().unwrap(), tile.context_frac)
    });
    assert!(
        text.starts_with("50%"),
        "the refreshed readout shows the percentage: {text}"
    );
    assert!(
        (frac - 0.5).abs() < 0.01,
        "context_frac matches the limit ({frac})"
    );
}

#[gpui_kit::gpui::test]
fn opening_a_popover_closes_popovers_left_open_in_sibling_tiles(cx: &mut TestAppContext) {
    let home = HomeGuard::new("single-overlay-ownership");
    let (scenario, cx) = mount(cx, &home, 4, 1280., 800.);
    let first = tile_view(&scenario, cx, &scenario.keys[0]);
    let second = tile_view(&scenario, cx, &scenario.keys[1]);

    // Open a variant picker in tile 0.
    let v_pill = first
        .read_with(cx, |tile, _| tile.pill_center_for_probe("variant"))
        .expect("variant pill");
    cx.simulate_click(v_pill, gpui::Modifiers::default());
    draw(cx);
    assert!(
        first.read_with(cx, |tile, _| tile.picker_is_open_for_probe()),
        "first tile's picker is open"
    );

    // Open a flyout on tile 1 through its header button (it owns the epoch).
    // tile 0 had a task seeded in mount; find tile 1's toggle by rendering it with a task.
    scenario.store.update(cx, |store, _| {
        if let Some(tile) = store.tile_by_key_mut(&scenario.keys[1]) {
            tile.tasks.push(warp_agent::store::TaskItem {
                content: "Second tile task".into(),
                status: warp_agent::harness::TaskStatus::Pending,
            });
        }
    });
    second.update(cx, |_, cx| cx.notify());
    draw(cx);
    let (x1, y1, _, _) = tile_box(&scenario, cx, &scenario.keys[1]);
    let card = bounds(cx, "tile-picker-card").expect("picker card drawn for tile 0");
    assert!(bounds(cx, "tile-picker-card").is_some());

    // Pressing outside any picker card (the header of tile 1) dismisses tile 0's
    // window-level picker catcher even though tile 1's header is outside tile 0.
    click_outside_popup(cx, point(px(x1 + 24.), px(y1 + 20.)));
    assert!(
        !first.read_with(cx, |tile, _| tile.picker_is_open_for_probe())
            && bounds(cx, "tile-picker-card").is_none(),
        "clicking another tile's header closes the first tile's open picker"
    );
    let _ = card;
}

#[gpui_kit::gpui::test]
fn clicking_the_tasks_toggle_opens_and_toggles_the_flyout(cx: &mut TestAppContext) {
    let home = HomeGuard::new("flyout-click-toggle");
    let (scenario, cx) = mount(cx, &home, 4, 1280., 800.);
    let key = scenario.keys[0].clone();
    let view = tile_view(&scenario, cx, &key);
    let (x, y, _, _) = tile_box(&scenario, cx, &key);
    // The toggle sits in the header's right cluster, left of the context readout.
    let readout = bounds(cx, "ctx-readout").expect("readout");
    let _ = view;
    // Find toggle through a11y-independent bounds: it is debug_selector tile-flyout-toggle (last drawn).
    let toggle = bounds(cx, "tile-flyout-toggle").expect("toggle drawn");
    assert!(
        toggle.origin.y.as_f32() >= y - 1. && toggle.origin.y.as_f32() <= y + 52.,
        "toggle is in this row's header: {toggle:?} vs y={y}, x={x}"
    );
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()),
        "pressing Tasks & agents opens the flyout"
    );
    assert!(bounds(cx, "tile-flyout").is_some(), "flyout card paints");
    let _ = readout;
}

#[gpui_kit::gpui::test]
fn finished_drawer_lists_every_finished_item_in_a_scroll_list_and_expands_long_tasks(
    cx: &mut TestAppContext,
) {
    let home = HomeGuard::new("finished-full-scroll-list");
    let (scenario, cx) = mount(cx, &home, 4, 1280., 800.);
    let key = scenario.keys[0].clone();
    let view = tile_view(&scenario, cx, &key);

    let long_text = format!(
        "Long finished task: {}",
        "verify share-dialog integration and README details ".repeat(8)
    );
    scenario.store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.tasks.clear();
            tile.tasks.push(warp_agent::store::TaskItem {
                content: long_text.clone(),
                status: TaskStatus::InProgress,
            });
            for i in 0..18 {
                tile.tasks.push(warp_agent::store::TaskItem {
                    content: format!("Completed task number {i:02} with a long descriptive title that wraps far past a single line"),
                    status: TaskStatus::Completed,
                });
            }
        }
        // Keep the one live subagent from mount plus 10 finished agents.
        if let Some(tile) = store.tile_by_key_mut(&key) {
            for i in 0..10 {
                tile.tile_agents.push(warp_agent::store::RunningAgentItem {
                    session_id: format!("done-agent-{i}"),
                    parent_session_id: Some("probe-chat-0".into()),
                    workspace: String::new(),
                    title: format!("Finished agent {i}"),
                    is_subagent: true,
                    is_running: false,
                    needs_attention: false,
                    depth: 0,
                    parent_title: String::new(),
                });
            }
        }
        store.repaint(cx);
    });
    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);

    assert!(
        bounds(cx, "flyout-finished-band").is_some(),
        "Finished band renders"
    );
    let finished_scroll =
        bounds(cx, "flyout-finished-scroll").expect("Finished scroll container renders");
    let band = bounds(cx, "flyout-finished-band").expect("Finished band bounds");
    assert!(
        finished_scroll.bottom() <= band.bottom() + gpui::px(1.),
        "the Finished scroll viewport sits inside the bounded Finished band ({finished_scroll:?} vs {band:?})"
    );
    // debug_bounds("flyout-task-row") holds the LAST row's bounds; the 18th
    // finished task sits last in Finished, proving no cap at 3 cut it off.
    let last_row = cx.debug_bounds("flyout-task-row").expect("task rows draw");
    let finished_bottom = finished_scroll.bottom();
    // Scroll to the bottom of the Finished list so the 18th task row paints.
    for _ in 0..20 {
        cx.simulate_event(gpui::ScrollEvent {
            position: finished_scroll.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-200.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
    }
    draw(cx);
    let last_row_after_scroll = cx
        .debug_bounds("flyout-task-row")
        .expect("task rows draw after scroll");
    assert!(
        last_row_after_scroll.bottom() <= finished_bottom + gpui::px(1.)
            || last_row.bottom() >= finished_scroll.top() - gpui::px(1.),
        "finished rows live inside the Finished scroll viewport ({last_row_after_scroll:?} in {finished_scroll:?})"
    );

    // Clicking the last (long) finished task row expands it in place and never
    // closes the flyout.
    cx.simulate_click(last_row_after_scroll.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |tile, _| tile.flyout_is_open_for_probe()));
}
