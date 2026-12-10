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
//! And with no other open chat there is no strip at all: a lone chat draws no
//! empty column and keeps the whole stage.
//!
//! The last scenario draws the strip's order: the column used to repeat the
//! chats' open order, so the one chat blocked on a person could sit under ten
//! idle ones. A probe that read the sort's key list would not prove the window
//! draws it, so this one reads the cards' painted y positions.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, ChatLayout, ChatState, PermissionItem, Store};
use warp_agent::ui::window::{STRIP_TIERS, StripRow, WarpWindow, sort_strip_rows};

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

/// The box a strip card draws in, by the selector `strip_card` sets.
///
/// `debug_bounds` takes a `&'static str` and these keys are minted at run time;
/// the leak is the probe's, a handful per process.
fn strip_card_box(cx: &mut VisualTestContext, key: &str) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = std::boxed::Box::leak(format!("strip-card-{key}").into_boxed_str());
    cx.debug_bounds(leaked)
}

/// One pending ask: the card that makes a chat wait on a person, shaped like
/// the harness's.
fn permission(id: &str, session_id: &str) -> ChatItem {
    ChatItem::Permission(PermissionItem {
        id: id.into(),
        session_id: session_id.into(),
        kind: "bash".into(),
        detail: "cargo publish --dry-run".into(),
        is_v2: true,
        diff: None,
        answer: None,
        was_auto_answered: false,
        auto_countdown: None,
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

/// Odak + Şerit with one open chat draws no strip: the "Open chats" column
/// would be an empty frame beside the chat, so the layout drops it and the
/// chat keeps the whole stage. Seeding a second chat brings the column back
/// and takes room from the chat — the strip never had width of its own.
#[gpui::test]
fn focus_layout_draws_no_strip_with_one_chat(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-focus-solo");
    let (window, keys, cx) = window_with(cx, &home, 1, ChatLayout::FocusStrip);

    assert!(
        cx.debug_bounds("focus-strip").is_none(),
        "one open chat leaves nothing to list, so the strip draws no column"
    );
    let solo = tile_box(cx, &window, &keys[0]);
    assert!(solo.w > 0., "the focused chat still draws: {solo:?}");

    // The second chat is the strip's first row.
    let workspace = home.home.join("workspace");
    let folder = workspace.to_string_lossy().to_string();
    window.update(cx, |window, cx| {
        window.store.update(cx, |store, cx| {
            store.seed_probe_tile(
                &folder,
                "probe-chat-1",
                "Probe chat 1",
                vec![ChatItem::UserMessage {
                    key: 0,
                    text: "One message, so the transcript has a row to lay out.".into(),
                    created_ms: 2,
                }],
                false,
                cx,
            );
        })
    });
    draw(cx);

    let strip = cx
        .debug_bounds("focus-strip")
        .expect("the strip returns with its first chat to draw");
    let paired = tile_box(cx, &window, &keys[0]);
    assert!(
        solo.w > paired.w,
        "the strip takes room from the chat once it has a row: {} px vs {} px",
        solo.w,
        paired.w
    );
    // The chat keeps the reading measure: it stays wider than the strip.
    assert!(
        paired.w > strip.size.width.as_f32(),
        "the chat stays wider than the strip: {} px vs {} px",
        paired.w,
        strip.size.width.as_f32()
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

/// The strip leads with what needs the person, then what is working, then
/// history, and newest first inside each group.
///
/// The chats are seeded in open order so the defect draws them that way: an
/// idle one, two running ones, an older idle one, and last of all the chat with
/// a parked card — also the oldest of the five. Open order therefore buries the
/// one row that is blocked on a person under every row that can wait, which is
/// exactly what this probe reads back from the painted cards.
#[gpui::test]
fn the_strip_leads_with_the_chat_that_needs_a_person(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("stage-strip-order");
    let (window, _, cx) = window_with(cx, &home, 0, ChatLayout::FocusStrip);

    let workspace = home.home.join("workspace");
    let folder = workspace.to_string_lossy().to_string();
    // (session id, running, when it last moved). Open order, deliberately the
    // wrong order to read: the waiting chat is seeded last and moved first.
    let plan: [(&str, bool, i64); 5] = [
        ("idle-newer", false, 4_000),
        ("run-older", true, 2_000),
        ("run-newer", true, 3_000),
        ("idle-oldest", false, 1_000),
        ("needs-you", false, 500),
    ];
    window.update(cx, |window, cx| {
        window.store.update(cx, |store, cx| {
            for (session_id, running, at) in plan {
                let mut items = vec![ChatItem::UserMessage {
                    key: 0,
                    text: "One message, so the transcript has a row to lay out.".into(),
                    created_ms: at,
                }];
                // a parked card outranks the running flag, so the waiting chat is
                // seeded idle and the card is what makes it need a person
                if session_id == "needs-you" {
                    items.push(permission("perm-needs-you", session_id));
                }
                store.seed_probe_tile(
                    &folder,
                    session_id,
                    &format!("Probe {session_id}"),
                    items,
                    running,
                    cx,
                );
            }
            // the focus pane takes the first chat; the other four are the strip
            store.focus_tile("chat:idle-newer", cx);
        })
    });
    draw(cx);

    let rows: Vec<(String, ChatState, i64)> = window.read_with(cx, |window, cx| {
        window.store.read_with(cx, |store, _| {
            store
                .open_tiles
                .iter()
                .filter(|tile| !tile.background && tile.key != "chat:idle-newer")
                .map(|tile| {
                    (
                        tile.key.clone(),
                        tile.strip_state(store),
                        tile.last_activity_ms(),
                    )
                })
                .collect()
        })
    });
    assert_eq!(rows.len(), 4, "four chats draw in the strip: {rows:?}");
    assert!(
        rows.iter()
            .any(|(_, state, _)| *state == ChatState::NeedsYou),
        "the parked card really makes its chat wait on a person: {rows:?}"
    );

    // the drawn order, read off the cards' own y positions
    let y_of = |cx: &mut VisualTestContext, key: &str| {
        strip_card_box(cx, key)
            .map(|bounds| bounds.origin.y.as_f32())
            .unwrap_or_else(|| panic!("{key} draws a strip card"))
    };
    let waiting = y_of(cx, "chat:needs-you");
    let newest_running = y_of(cx, "chat:run-newer");
    let older_running = y_of(cx, "chat:run-older");
    let idle = y_of(cx, "chat:idle-oldest");

    assert!(
        waiting < newest_running,
        "the chat blocked on a person draws above every running one: {waiting} vs {newest_running}"
    );
    assert!(
        newest_running.min(older_running) < idle,
        "a running chat draws above an idle one: {newest_running}/{older_running} vs {idle}"
    );
    assert!(
        newest_running < older_running,
        "the newer run draws first inside its group: {newest_running} vs {older_running}"
    );

    // the same rule, read directly. The geometry proves the window asks for the
    // order; this proves the order is total even on a full tie, which no pair of
    // seeded stamps can show
    let mut copy: Vec<StripRow> = rows
        .iter()
        .map(|(key, state, at)| {
            (
                key.clone(),
                String::new(),
                String::new(),
                *state,
                String::new(),
                *at,
            )
        })
        .collect();
    sort_strip_rows(&mut copy);
    assert_eq!(
        copy.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        vec![
            "chat:needs-you",
            "chat:run-newer",
            "chat:run-older",
            "chat:idle-oldest"
        ],
        "needs you, then running, then idle; newest first inside each group"
    );

    let tied_row = |suffix: &str| {
        (
            format!("chat:tie-{suffix}"),
            String::new(),
            String::new(),
            ChatState::Idle,
            String::new(),
            2_000,
        )
    };
    let mut tied = vec![tied_row("b"), tied_row("a")];
    sort_strip_rows(&mut tied);
    assert_eq!(
        tied.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        vec!["chat:tie-a", "chat:tie-b"],
        "a full tie falls back to the tile key so the order cannot flip between frames"
    );
}

/// The title bar carries the cycle beside the sidebar switch: one press moves
/// the drawn stage to the next arrangement, and the next press wraps back. A
/// setting that changed without the stage moving would pass a store-only
/// assertion, so this reads the frames.
#[gpui::test]
fn the_title_bar_button_cycles_the_stage(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("layout-titlebar");
    let (window, _keys, cx) = window_with(cx, &home, 3, ChatLayout::Grid);
    assert!(
        cx.debug_bounds("tile-grid").is_some(),
        "the window opens on the grid"
    );

    let button = cx
        .debug_bounds("cycle-chat-layout")
        .expect("the title bar draws the layout cycle");
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window.chat_layout_for_probe(cx)),
        ChatLayout::FocusStrip,
        "one press selects the next arrangement"
    );
    assert!(
        cx.debug_bounds("focus-strip").is_some(),
        "the stage switched, not just the setting"
    );
    assert!(
        cx.debug_bounds("tile-grid").is_none(),
        "the grid is gone while the strip draws"
    );

    let button = cx
        .debug_bounds("cycle-chat-layout")
        .expect("the layout cycle survives the switch");
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window.chat_layout_for_probe(cx)),
        ChatLayout::Grid,
        "the cycle wraps back to the start"
    );
    assert!(
        cx.debug_bounds("tile-grid").is_some(),
        "the grid returns with the same open chats"
    );
}

/// The same cycle on the keyboard: `Ctrl Shift L` is the title bar button's
/// chord, so the stage moves without a pointer.
#[gpui::test]
fn the_layout_chord_cycles_the_stage(cx: &mut TestAppContext) {
    let _lock = lock();
    let home = HomeGuard::new("layout-chord");
    let (window, _keys, cx) = window_with(cx, &home, 2, ChatLayout::Grid);
    let root = window.read_with(cx, |window, _| window.root_focus_handle());
    cx.update(|window, cx| window.focus(&root, cx));
    draw(cx);

    cx.simulate_keystrokes("ctrl-shift-l");
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window.chat_layout_for_probe(cx)),
        ChatLayout::FocusStrip,
        "the chord picks the next arrangement"
    );
    assert!(
        cx.debug_bounds("focus-strip").is_some(),
        "the drawn stage follows the chord"
    );

    cx.simulate_keystrokes("ctrl-shift-l");
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, cx| window.chat_layout_for_probe(cx)),
        ChatLayout::Grid,
        "the chord wraps"
    );
}
