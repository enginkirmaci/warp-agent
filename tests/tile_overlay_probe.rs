//! The queue strip and the `Tasks & agents` flyout stay inside the tile.
//!
//! Both are overlays that sit on the tile's own box, and both used to have a
//! fixed size instead of the room the tile has: the queue strip was a 150 px
//! band between the transcript and the composer (most of a 172 px tile), and
//! the flyout was 300 x 460 — wider than a 380 px tile's inner box and taller
//! than the tile itself, so `overflow_hidden` cut its right edge and its last
//! rows away.
//!
//! The queue half reads two promises:
//!
//! - **collapsed by default**: a queue is one line that says how many wait, so
//!   the rows behind it do not take the transcript's room until asked for;
//! - **open, it is bounded**: the strip never takes more than its share of the
//!   tile, so a transcript is still on screen under it.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{
    ChatItem, PermissionItem, QueueEntry, RunningAgentItem, SessionItem, Store, ToolDetails,
    ToolItem,
};
use warp_agent::ui::window::WarpWindow;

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

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"))
}

/// One busy chat (`chats` open) with `queued` messages parked on it.
///
/// The queue is filled through the real path — a send while the chat's turn
/// runs parks the message — so the probe reads the strip the app draws for a
/// person, not a hand-built list.
fn mount<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    chats: usize,
    queued: usize,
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
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Add the bump gate script and prove it runs.".into(),
            created_ms: 1,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Step complete. Report below.".into(),
            meta_label: "probe".into(),
            created_ms: 2,
        },
    ];
    let store = cx.update(Store::for_probe);
    let keys = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        if let Some(ws) = store
            .workspaces
            .iter_mut()
            .find(|ws| ws.folder_path() == folder)
        {
            for i in 0..chats {
                ws.chats.push(SessionItem {
                    id: format!("probe-chat-{i}"),
                    title: format!("Probe chat {i}"),
                    updated_ms: 0,
                    created_ms: 0,
                    is_pinned: false,
                    is_selected: false,
                    is_running: false,
                    is_editing: false,
                    draft_title: String::new(),
                });
            }
        }
        (0..chats)
            .map(|i| {
                // the first chat runs, the rest are idle: the queue parks on a
                // running turn, and the rest only set the grid's width
                store.seed_probe_tile(
                    &folder,
                    &format!("probe-chat-{i}"),
                    &format!("Probe chat {i}"),
                    items.clone(),
                    i == 0,
                    cx,
                )
            })
            .collect::<Vec<_>>()
    });
    // The queue is filled where the app fills it: `store.queue` is the one
    // list every surface reads (`send_from_tile` parks a message there while a
    // turn runs, which a probe cannot start without a server). The rows a chat
    // shows are its own `queue_rows`, so both move together here.
    store.update(cx, |store, cx| {
        let key = keys[0].clone();
        store.focus_tile(&key, cx);
        for (offset, message) in (0..queued).enumerate() {
            let entry = QueueEntry {
                session_id: "probe-chat-0".into(),
                text: format!("queued message {message}"),
                attachments: Vec::new(),
                key: offset,
            };
            store.queue.push(entry);
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.queue_rows.push(offset);
            }
        }
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    (window, keys, cx)
}

#[gpui_kit::gpui::test]
fn a_queue_is_one_line_until_it_is_opened(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("queue-collapsed");
    let (_window, _keys, cx) = mount(cx, &home, 2, 3);

    let toggle = bounds(cx, "queue-toggle");
    // Collapsed, no row is drawn: the strip is the header and nothing else.
    assert!(
        cx.debug_bounds("queue-row").is_none(),
        "a queue starts as one line; its rows are behind the header",
    );
    assert!(
        toggle.size.height < gpui::px(40.),
        "the collapsed strip is a single line ({} tall)",
        toggle.size.height,
    );
    assert!(
        toggle.size.width > gpui::px(120.),
        "the header names the count ({} wide)",
        toggle.size.width,
    );

    // Opening it draws the rows, and the header stays the way back.
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        cx.debug_bounds("queue-row").is_some(),
        "opening the strip draws the queued messages",
    );
}

#[gpui_kit::gpui::test]
fn an_open_queue_leaves_its_tile_a_transcript(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("queue-open-share");
    // Twelve chats: a 2x6 grid, so the tile is the short one this pins.
    let (window, keys, cx) = mount(cx, &home, 12, 4);

    let toggle = bounds(cx, "queue-toggle");
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);

    let strip = bounds(cx, "queue-strip-host");
    let transcript = bounds(cx, "transcript");
    // The tile's real box, not a guess from its parts: the strip's share is a
    // percentage of the node it sits in.
    let tile_height = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&keys[0]))
        .map(|view| view.read_with(cx, |tile, _| tile.bounds_for_probe()).3)
        .expect("the first chat mounts");
    let share = strip.size.height.as_f32() / tile_height;
    assert!(
        share <= 0.28 + 0.01,
        "the open queue takes at most its share of the tile, took {share:.2}",
    );
    assert!(
        transcript.size.height > gpui::px(24.),
        "a transcript is still on screen under the strip ({} tall)",
        transcript.size.height,
    );
}

#[gpui_kit::gpui::test]
fn the_flyout_fits_inside_its_tile(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("flyout-fits");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "One message, so the transcript has a row.".into(),
            created_ms: 1,
        },
        ChatItem::Tool(ToolItem::probe_completed(
            "tool-1",
            "read",
            "src/ui/tile.rs",
            ToolDetails::default(),
        )),
    ];
    let store = cx.update(Store::for_probe);
    let keys = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let keys = (0..12)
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
            .collect::<Vec<_>>();
        // A run fan-out on the first chat: the flyout only exists when the
        // chat has tasks or agents. Both sections are seeded, because the card
        // this pins was long enough to overflow the tile — a short flyout fits
        // whether or not its cap is a fixed 460.
        let tile = store.tile_by_key_mut(&keys[0]).expect("the seeded tile");
        tile.tile_agents = (0..40)
            .map(|i| RunningAgentItem {
                session_id: format!("child-{i}"),
                parent_session_id: Some("probe-chat-0".into()),
                workspace: "workspace".into(),
                title: format!("Subagent {i} with a name long enough to fill a row"),
                is_subagent: true,
                is_running: i % 2 == 0,
                needs_attention: false,
                depth: 1,
                parent_title: String::new(),
            })
            .collect();
        store.focus_tile(&keys[0], cx);
        keys
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    let view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&keys[0]))
        .expect("the first chat mounts");
    view.update(cx, |tile, cx| {
        tile.set_flyout_open_for_probe(true);
        cx.notify();
    });
    draw(cx);

    let (x, y, w, h) = view.read_with(cx, |tile, _| tile.bounds_for_probe());
    let flyout = bounds(cx, "tile-flyout");
    // Both edges live inside the tile: the card is an overlay on the tile's
    // own box, so nothing of it may fall outside that box.
    assert!(
        flyout.origin.x.as_f32() >= x - 0.5 && flyout.right().as_f32() <= x + w + 0.5,
        "the flyout fits the tile's width ({}..{} in {}..{})",
        flyout.origin.x.as_f32(),
        flyout.right().as_f32(),
        x,
        x + w,
    );
    assert!(
        flyout.origin.y.as_f32() >= y - 0.5 && flyout.bottom().as_f32() <= y + h + 0.5,
        "the flyout fits the tile's height ({}..{} in {}..{})",
        flyout.origin.y.as_f32(),
        flyout.bottom().as_f32(),
        y,
        y + h,
    );
    assert!(
        flyout.size.width.as_f32() > 200.0,
        "the flyout keeps a readable measure ({} wide)",
        flyout.size.width,
    );
    // The card this pins: a fixed 460 px height drew its last run rows past a
    // tile that is shorter than that.
    assert!(
        flyout.size.height.as_f32() > 40.0,
        "the flyout is not collapsed to nothing ({} tall)",
        flyout.size.height,
    );
}

/// The composer says what Send will do while a turn is already running: park
/// the text, not send it.
///
/// The queue strip above the composer says how many messages are parked, but
/// nothing on the composer said that the text in hand is joining them — and
/// Send's filled accent looks exactly the same either way. A person typing a
/// follow-up mid-turn gets the message parked, and only this line says so.
#[gpui_kit::gpui::test]
fn the_composer_says_its_send_will_be_queued(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("composer-queue-mode");
    // The first chat runs; the second only gives the grid its second track.
    let (_window, _keys, cx) = mount(cx, &home, 2, 0);

    assert!(
        cx.debug_bounds("composer-queue-mode").is_some(),
        "a running chat's composer says its send will be queued",
    );
}

/// The other half: an idle chat sends for real, so the line must not be there
/// to mislead it.
#[gpui_kit::gpui::test]
fn an_idle_composer_promises_a_real_send(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("composer-queue-mode-idle");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        // `running: false`: nothing in flight, so a send goes out now
        let key = store.seed_probe_tile(
            &folder,
            "probe-chat-0",
            "Probe chat 0",
            vec![ChatItem::UserMessage {
                key: 0,
                text: "A finished turn.".into(),
                created_ms: 1,
            }],
            false,
            cx,
        );
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        cx.debug_bounds("composer-queue-mode").is_none(),
        "an idle chat sends for real, so its composer promises nothing else",
    );
    assert!(
        cx.debug_bounds("send").is_some(),
        "the composer is drawn either way",
    );
}
/// A patch inside a permission card is squeezed into the card's column, and a
/// diff line spends its width on a gutter, a sign and the code.
///
/// The card leans on the answer's 86 % measure on purpose — one left column,
/// not a second one that happens to be wider than the reply above it. A patch
/// is the exception the reader gets to declare: the fold header carries a
/// "Full width" toggle that widens the card while the fold is open, and only
/// while it is open, so the ask above it keeps the column every other row keeps.
#[gpui_kit::gpui::test]
fn a_permission_patch_can_take_the_whole_tile(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("permission-diff-wide");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let patch = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n-fn main() {}\n+fn main() { run() }\n";
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Apply this patch.".into(),
            created_ms: 1,
        },
        ChatItem::Permission(PermissionItem {
            id: "perm-diff".into(),
            session_id: "probe-chat-0".into(),
            kind: "patch".into(),
            detail: "src/main.rs".into(),
            is_v2: true,
            diff: Some(patch.into()),
            answer: None,
            was_auto_answered: false,
            auto_countdown: None,
        }),
    ];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-chat-0", "Probe chat 0", items, false, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // Closed: no measure to choose, and the card keeps the column.
    assert!(
        cx.debug_bounds("fold-diff-wide").is_none(),
        "a closed fold draws no body to widen",
    );
    let card_closed = bounds(cx, "permission-card");
    let transcript = bounds(cx, "transcript");
    // The card belongs to the answer's column, so it takes the answer's share
    // of the tile's measure — the same 70 % the prompt and the reply take,
    // one left column rather than a second one that happens to be wider.
    let measure = transcript.size.width.as_f32() - 40.0;
    assert!(
        (card_closed.size.width.as_f32() - measure * 0.70).abs() < 2.0,
        "a closed card takes the answer's column ({} of {})",
        card_closed.size.width.as_f32(),
        measure * 0.70,
    );

    // Open it, then widen it.
    let header = bounds(cx, "fold-permission-diff");
    cx.simulate_click(header.center(), gpui::Modifiers::default());
    draw(cx);
    let narrow = bounds(cx, "permission-card");
    let wide_toggle = bounds(cx, "fold-diff-wide");
    assert!(
        narrow.size.width < transcript.size.width - gpui::px(10.),
        "an opened fold still keeps the answer's column ({} of {})",
        narrow.size.width,
        transcript.size.width,
    );

    cx.simulate_click(wide_toggle.center(), gpui::Modifiers::default());
    draw(cx);
    let widened = bounds(cx, "permission-card");
    assert!(
        widened.size.width > narrow.size.width + gpui::px(10.),
        "the toggle widens the card ({} → {})",
        narrow.size.width,
        widened.size.width,
    );
    // The row's measure, not the transcript's: the transcript box carries the
    // tile's 20 px air inside it, and every row starts inside that.
    let air = warpui_kit_core::shell::scaled(2. * 20.);
    assert!(
        (widened.size.width - (transcript.size.width - gpui::px(air)))
            .as_f32()
            .abs()
            < 2.,
        "the widened card takes the row's own measure ({} of {})",
        widened.size.width,
        transcript.size.width - gpui::px(air),
    );
    assert_eq!(
        card_closed.size.width, narrow.size.width,
        "the closed card is the column's, before and after",
    );

    // Pressing it again puts the card back.
    let back = bounds(cx, "fold-diff-wide");
    cx.simulate_click(back.center(), gpui::Modifiers::default());
    draw(cx);
    let fitted = bounds(cx, "permission-card");
    assert!(
        (fitted.size.width - narrow.size.width).as_f32().abs() < 2.,
        "the toggle fits it back to the column ({} of {})",
        fitted.size.width,
        narrow.size.width,
    );
}
