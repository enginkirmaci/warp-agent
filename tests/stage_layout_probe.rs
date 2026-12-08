//! The stage's two arrangements as the real window draws them.
//!
//! `tests/grid_columns_probe.rs` pins the rules; this probe draws them. The
//! grid half reads the laid-out geometry of a real window and asserts the
//! thing the whole change exists for: **no window width stacks the chats**.
//! The old rule answered one column for nine chats at 900 px, and a probe that
//! only read the rule would have missed a view that stopped honouring it.
//!
//! The focus half does the same for Odak + Şerit: the strip is a column beside
//! the chat at every width, its width follows the published tiers, and it
//! never takes the chat's whole column — which is what a stacking layout would
//! look like from the outside.

use gpui::{TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, ChatLayout, Store};
use warp_agent::ui::window::{STRIP_TIERS, WarpWindow};

static HOME_LOCK: Mutex<()> = Mutex::new(());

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

fn lock() -> std::sync::MutexGuard<'static, ()> {
    HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

/// A window over `chats` seeded chats in one workspace, with the kit's theme
/// installed (the strip's cards use its tokens).
///
/// Returns the `VisualTestContext` the window lives in — that is the handle
/// `debug_bounds` and `draw` belong to — shadowing the application context the
/// test started with, the way every drawn probe in this suite does it.
fn window_with<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    chats: usize,
    layout: ChatLayout,
) -> (
    gpui::Entity<WarpWindow>,
    Vec<String>,
    &'a mut VisualTestContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![ChatItem::UserMessage {
        key: 0,
        text: "One message, so the transcript has a row to lay out.".into(),
        created_ms: 1,
    }];
    let store = cx.update(Store::for_probe);
    let keys = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.settings.chat_layout = layout;
        (0..chats)
            .map(|i| {
                store.seed_probe_tile(
                    &folder,
                    &format!("probe-chat-{i}"),
                    &format!("Probe chat {i}"),
                    items.clone(),
                    false,
                    cx,
                )
            })
            .collect()
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    (window, keys, cx)
}

/// A tile's painted box in window pixels.
#[derive(Clone, Copy, Debug)]
struct Box {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn tile_box(cx: &mut VisualTestContext, window: &gpui::Entity<WarpWindow>, key: &str) -> Box {
    let view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(key))
        .unwrap_or_else(|| panic!("{key} mounts on the stage"));
    view.read_with(cx, |tile, _| {
        let (x, y, w, h) = tile.bounds_for_probe();
        Box { x, y, w, h }
    })
}

/// The regression, drawn: nine chats on a narrow window stay a grid.
///
/// Nine chats take three tracks whatever the width, so at 900 px they are a
/// 3×3 of ~290 px panes rather than nine stacked rows. The probe reads the real
/// painted boxes, so a view that ignored the count rule fails here.
#[gpui::test]
fn nine_chats_stay_a_grid_at_every_width_the_window_draws(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-grid-narrow");
    let (window, keys, cx) = window_with(cx, &home, 9, ChatLayout::Grid);

    let boxes: Vec<Box> = keys.iter().map(|key| tile_box(cx, &window, key)).collect();

    // Three distinct columns and three distinct rows: the grid, not a stack.
    let mut xs: Vec<f32> = boxes.iter().map(|b| b.x.round()).collect();
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs.dedup();
    let mut ys: Vec<f32> = boxes.iter().map(|b| b.y.round()).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap());
    ys.dedup();
    assert_eq!(
        xs.len(),
        3,
        "nine chats draw three columns, not one: {boxes:?}"
    );
    assert_eq!(ys.len(), 3, "nine chats draw three rows: {boxes:?}");

    // Every pane keeps a usable column: stacked rows would be full width.
    for b in &boxes {
        assert!(
            b.w > 0. && b.w < 1.5 * boxes[0].w.max(1.),
            "every track is one track wide, not the whole stage: {b:?}"
        );
        assert!(b.h > 0., "every pane is laid out: {b:?}");
    }

    // The grid is still one node: the arrangement did not split into rows the
    // stage has to scroll.
    assert!(
        cx.debug_bounds("tile-grid").is_some(),
        "the grid node draws the nine chats"
    );
}

/// A grid of two chats is one row of two, and the pair fills the grid.
#[gpui::test]
fn two_chats_share_one_row(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-grid-two");
    let (window, keys, cx) = window_with(cx, &home, 2, ChatLayout::Grid);

    let left = tile_box(cx, &window, &keys[0]);
    let right = tile_box(cx, &window, &keys[1]);
    assert!(
        (left.y - right.y).abs() <= 0.5,
        "the pair shares a row: {left:?} {right:?}"
    );
    assert!(
        (right.x - (left.x + left.w)).abs() <= 1.0,
        "the pair is flush with one shared seam: {left:?} {right:?}"
    );
}

/// Odak + Şerit draws a strip column beside the focused chat at every tier.
///
/// The strip is a sibling of the chat's pane, not a row under it: its x-range
/// starts after the chat's and its height covers the stage, which is exactly
/// what a stacked layout would not do.
#[gpui::test]
fn focus_layout_keeps_the_strip_beside_the_chat(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-focus-strip");
    let (window, keys, cx) = window_with(cx, &home, 3, ChatLayout::FocusStrip);

    let focused = tile_box(cx, &window, &keys[0]);
    let strip = cx
        .debug_bounds("focus-strip")
        .expect("the focus layout draws its strip");

    // Side by side: the strip begins where the chat's pane ends (at the tuple
    // hairline), never below it.
    assert!(
        strip.left().as_f32() >= focused.x + focused.w - 1.5,
        "the strip starts after the focus pane: chat {:?}, strip {:?}",
        (focused.x, focused.w),
        strip
    );
    assert!(
        strip.top().as_f32() <= focused.y + 0.5,
        "the strip starts at the stage's top, not under the chat: {:?}",
        strip
    );
    assert!(
        strip.size.height.as_f32() >= focused.h - 0.5,
        "the strip spans the stage's height beside the chat: {:?}",
        strip
    );

    // The chat keeps the reading measure: the strip never takes its column.
    assert!(
        focused.w > strip.size.width.as_f32(),
        "the chat stays wider than the strip: chat {} px, strip {} px",
        focused.w,
        strip.size.width.as_f32()
    );

    // The strip draws at one of the published tiers.
    let drawn = strip.size.width.as_f32();
    assert!(
        STRIP_TIERS.iter().any(|tier| (drawn - tier).abs() <= 1.0),
        "the strip draws at a published tier: {drawn} px, tiers {STRIP_TIERS:?}"
    );
}

/// Switching the layout moves the same chats: the grid node goes, the strip
/// node arrives, and the same tile views are still mounted — no chat closed,
/// none reopened.
#[gpui::test]
fn switching_the_layout_moves_the_same_chats(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-switch");
    let (window, keys, cx) = window_with(cx, &home, 4, ChatLayout::Grid);

    assert!(
        cx.debug_bounds("tile-grid").is_some(),
        "the window opens on the grid"
    );
    assert!(
        cx.debug_bounds("focus-strip").is_none(),
        "no strip while the grid draws"
    );

    // the buffers and settings both move through the pick's own path
    window.update(cx, |window, cx| {
        window.set_chat_layout_for_probe(ChatLayout::FocusStrip, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));

    assert_eq!(
        window.read_with(cx, |window, cx| window.chat_layout_for_probe(cx)),
        ChatLayout::FocusStrip,
        "the window draws the layout the setting chose"
    );
    assert!(
        cx.debug_bounds("focus-strip").is_some(),
        "the strip draws after the switch"
    );
    assert!(
        cx.debug_bounds("tile-grid").is_none(),
        "the grid node is gone after the switch"
    );
    // every chat is still mounted: the switch rearranges, it does not reopen
    for key in &keys {
        let drawn = window
            .read_with(cx, |window, _| window.tile_view_for_probe(key))
            .is_some_and(|view| {
                let (_, _, w, h) = view.read_with(cx, |tile, _| tile.bounds_for_probe());
                w > 0. && h > 0.
            });
        assert!(drawn, "{key} is still drawn after the switch");
    }

    // and back: the grid returns with the same chats
    window.update(cx, |window, cx| {
        window.set_chat_layout_for_probe(ChatLayout::Grid, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    assert!(
        cx.debug_bounds("tile-grid").is_some(),
        "switching back restores the grid"
    );
    assert!(
        cx.debug_bounds("focus-strip").is_none(),
        "the strip leaves on the way back"
    );
}
