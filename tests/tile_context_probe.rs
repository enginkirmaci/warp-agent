//! The context readout belongs to the tile head's far right edge.
//!
//! While a chat runs the head grows a state label (and, once the turn records
//! tasks or agents, the `Tasks & agents` toggle). Those must never push the
//! context ring and its numbers off the tile: the readout is the head's last
//! child, pinned against the right padding, and truncates in place when a
//! narrow pane runs out of room.

mod client_support;
use client_support::runtime::HomeGuard;
use gpui::{TestAppContext, VisualTestContext};
use warp_agent::harness::TaskStatus;
use warp_agent::store::{ChatItem, ChatLayout, TaskItem};
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn bounds(
    cx: &mut VisualTestContext,
    selector: &'static str,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    cx.debug_bounds(selector)
}

/// One drawn chat tile with a known context usage readout and optional tasks.
fn mount<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
    width: f32,
    running: bool,
    with_task: bool,
) -> &'a mut VisualTestContext {
    let home = HomeGuard::new(name);
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).ok();
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Report the context readout.".into(),
            created_ms: 1,
            attachments: Vec::new(),
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Reading the tile head.".into(),
            meta_label: "probe".into(),
            created_ms: 2,
        },
    ];
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.settings.chat_layout = ChatLayout::Grid;
        store.sidebar_visible = false;
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, running, cx);
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.context_text = Some("42% · 42.0k / 100k".into());
            tile.context_frac = 0.42;
            if with_task {
                tile.tasks.push(TaskItem {
                    content: "Wire the readout".into(),
                    status: TaskStatus::InProgress,
                });
            }
        }
        store.focus_tile(&key, cx);
    });
    let handle = cx.open_window(gpui::size(gpui::px(width), gpui::px(900.)), |_, cx| {
        WarpWindow::new(store.clone(), cx)
    });
    let _window = handle.root(cx).expect("root view");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx).into_mut();
    draw(&mut vcx);
    vcx
}

fn assert_readout_pinned(cx: &mut VisualTestContext, label: &str) {
    let head = bounds(cx, "tile-head").expect("the head draws");
    let readout = bounds(cx, "ctx-readout").expect("the context readout draws");
    let expected_right = head.right() - gpui::px(20.);
    assert!(
        (readout.right() - expected_right).abs() <= gpui::px(1.),
        "{label}: the readout's right edge stays on the head's right padding ({:?} vs {:?})",
        readout.right(),
        expected_right,
    );
    assert!(
        readout.size.width >= gpui::px(24.),
        "{label}: the readout keeps its ring and readable width ({})",
        readout.size.width,
    );
    if let Some(state) = bounds(cx, "tile-state") {
        assert!(
            readout.origin.x >= state.right() - gpui::px(1.),
            "{label}: the readout sits to the right of the running state ({} vs {})",
            readout.origin.x,
            state.right(),
        );
    }
}

#[gpui_kit::gpui::test]
fn a_running_tile_keeps_its_context_readout_at_the_far_right(cx: &mut TestAppContext) {
    let cx = mount(cx, "tile-context-running", 601., true, false);
    assert_readout_pinned(cx, "running");
    assert!(
        bounds(cx, "tile-state").is_some(),
        "the running word is still drawn beside the readout",
    );
}

#[gpui_kit::gpui::test]
fn an_idle_tile_and_a_running_tile_share_the_readout_edge(cx: &mut TestAppContext) {
    let cx = mount(cx, "tile-context-idle", 601., false, false);
    assert_readout_pinned(cx, "idle");
}

#[gpui_kit::gpui::test]
fn the_tasks_toggle_sits_left_of_the_readout(cx: &mut TestAppContext) {
    let cx = mount(cx, "tile-context-tasks", 601., true, true);
    assert_readout_pinned(cx, "tasks + running");
    let toggle = bounds(cx, "tile-flyout-toggle").expect("the tasks toggle draws");
    let readout = bounds(cx, "ctx-readout").expect("the context readout draws");
    assert!(
        readout.origin.x >= toggle.right() - gpui::px(1.),
        "the readout stays to the right of the tasks toggle ({} vs {})",
        readout.origin.x,
        toggle.right(),
    );
}

#[gpui_kit::gpui::test]
fn a_narrow_running_tile_truncates_the_readout_instead_of_clipping_it(cx: &mut TestAppContext) {
    let cx = mount(cx, "tile-context-narrow", 311., true, false);
    let head = bounds(cx, "tile-head").expect("the head draws");
    let readout = bounds(cx, "ctx-readout").expect("the readout still draws");
    assert!(
        readout.right() <= head.right() - gpui::px(19.),
        "a narrow head never pushes the readout past its right padding ({} vs {})",
        readout.right(),
        head.right(),
    );
    assert!(
        readout.size.width >= gpui::px(24.),
        "the ring and part of the numbers remain visible ({})",
        readout.size.width,
    );
}
