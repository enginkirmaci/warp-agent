//! The tile's two ladders — width and height — as the real window draws them.
//!
//! `tests/grid_columns_probe.rs` pins the *rules*: the width steps, the column
//! count, the strip tiers. This probe pins the thing those rules exist for and
//! a rule test cannot see: a pane that has run out of room gives up its own
//! chrome instead of its transcript.
//!
//! The regression it pins shipped in the grid. A 172 px tile — twelve chats in
//! two rows of a 960 px window — drew a 52 px head, a 116 px composer and a
//! 150 px queue band into 172 px, so the transcript got four pixels and the
//! send button's bottom fell seven pixels outside the tile's own box. No width
//! ladder could see it: that pane is 380 px wide, which is merely `Tight`.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, ChatLayout, QueueEntry, SessionItem, Store};
use warp_agent::ui::tile::{TileDensity, TileRoom};
use warp_agent::ui::window::{WarpWindow, tile_drawn_height};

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

/// `debug_bounds` addresses a selector as a `&'static str` (the frame keeps
/// them by reference), so every call site here names one literally.
fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(selector)
}

/// `chats` open chats in one workspace, `queued` messages parked on the first
/// chat, mounted and drawn. Returns the window, its keys and the context.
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
        store.settings.chat_layout = ChatLayout::Grid;
        // Every chat is open at once: `open_tiles` is what the grid counts,
        // and `seed_probe_tile` files each new one behind the last. The list
        // the sidebar is built from is a separate one.
        let _ = &store.open_tiles;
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
                store.seed_probe_tile(
                    &folder,
                    &format!("probe-chat-{i}"),
                    &format!("Probe chat {i}"),
                    items.clone(),
                    false,
                    cx,
                )
            })
            .collect::<Vec<_>>()
    });
    // The queue is filled where the app fills it: `store.queue` is the one list
    // every surface reads, and a chat shows the rows its own `queue_rows` names.
    store.update(cx, |store, cx| {
        let key = keys[0].clone();
        store.focus_tile(&key, cx);
        for (offset, message) in (0..queued).enumerate() {
            store.queue.push(QueueEntry {
                session_id: "probe-chat-0".into(),
                text: format!("queued message {message}"),
                attachments: Vec::new(),
                key: offset,
            });
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.queue_rows.push(offset);
            }
        }
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    (window, keys, cx)
}

/// The room the head of a drawn tile reports it drew at.
///
/// The head publishes it as a selector rather than the probe re-deriving the
/// ladder, so the two cannot disagree about which pane this is.
fn drawn_room(cx: &mut VisualTestContext) -> TileRoom {
    if bounds(cx, "tile-room-Tall").is_some() {
        TileRoom::Tall
    } else if bounds(cx, "tile-room-Short").is_some() {
        TileRoom::Short
    } else if bounds(cx, "tile-room-Thin").is_some() {
        TileRoom::Thin
    } else {
        panic!("no tile published the room it drew at");
    }
}

#[gpui_kit::gpui::test]
fn the_height_ladder_steps_down_with_the_pane(cx: &mut TestAppContext) {
    let _ = cx;
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _home = HomeGuard::new("room-ladder");

    // A tall pane keeps the whole head; a short one folds the workspace line
    // away; a thin one is a monitor and says so.
    assert_eq!(TileRoom::for_height(600., 1.0), TileRoom::Tall);
    assert_eq!(TileRoom::for_height(240., 1.0), TileRoom::Tall);
    assert_eq!(TileRoom::for_height(239., 1.0), TileRoom::Short);
    assert_eq!(TileRoom::for_height(150., 1.0), TileRoom::Short);
    assert_eq!(TileRoom::for_height(149., 1.0), TileRoom::Thin);
    assert_eq!(TileRoom::for_height(20., 1.0), TileRoom::Thin);

    // the published steps and the function agree, so a new step cannot land in
    // one place and not the other
    for (threshold, expected) in TileRoom::STEPS {
        assert_eq!(
            TileRoom::for_height(threshold - 1., 1.0),
            expected,
            "the step at {threshold} px is {expected:?}"
        );
    }
    // larger text needs the same room in fewer lines: the same height steps
    // down sooner
    assert_eq!(TileRoom::for_height(260., 1.25), TileRoom::Short);

    // The ladder only ever goes down: a shorter pane never gets more chrome.
    let mut previous = TileRoom::Tall;
    for height in [900f32, 400., 300., 240., 200., 150., 100.] {
        let room = TileRoom::for_height(height, 1.0);
        assert!(
            room.head_height() <= previous.head_height(),
            "a shorter pane never gets a taller head ({height} px: {room:?})",
        );
        assert!(
            room.composer().1 <= previous.composer().1,
            "a shorter pane never gets more composer air ({height} px: {room:?})",
        );
        previous = room;
    }
}

#[gpui_kit::gpui::test]
fn the_height_ladder_is_the_panes_own_box(cx: &mut TestAppContext) {
    let _ = cx;
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Twelve chats in the widest track count the grid ever draws: three rows,
    // so the pane is a third of the stage. That is the box the defect shipped
    // in, and its width was never the problem.
    let stage = 1034.;
    let columns = 4;
    let height = tile_drawn_height(stage, 12, columns);
    assert!(
        (height - 344.).abs() < 2.,
        "twelve chats draw a 344 px pane, got {height}",
    );
    assert_eq!(
        TileRoom::for_height(height, 1.0),
        TileRoom::Tall,
        "a 344 px pane still has its full head",
    );

    // Twenty-four chats: six rows, so the same width at half the height.
    let half = tile_drawn_height(stage, 24, columns);
    assert!(
        (half - 172.).abs() < 2.,
        "twenty-four chats draw a 172 px pane, got {half}",
    );
    assert_eq!(
        TileRoom::for_height(half, 1.0),
        TileRoom::Short,
        "a 172 px pane is a short pane, whatever its width says",
    );
    // 1519 px over four tracks is a 380 px pane, which is merely `Tight`: the
    // width ladder has no word for a pane that ran out of height.
    assert_eq!(
        TileDensity::for_width(380., 1.0),
        TileDensity::Tight,
        "the defect's pane was Tight by width, never Narrow",
    );

    // The rows are the chat count's, so a single row is always the stage.
    assert!((tile_drawn_height(stage, 2, columns) - (stage - 1.)).abs() < 2.);
    assert!((tile_drawn_height(stage, 1, 1) - (stage - 1.)).abs() < 2.);
}

#[gpui_kit::gpui::test]
fn a_short_grid_keeps_the_send_button_inside_its_tile(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("density-short-grid");
    // Twenty-four chats: six rows of a 1034 px stage, so each pane is 172 px —
    // the box the defect shipped in, where a 52 px head and a 116 px composer
    // left the transcript four pixels and pushed Send outside the tile.
    let (window, keys, cx) = mount(cx, &home, 24, 0);

    let room = drawn_room(cx);
    assert_eq!(
        room,
        TileRoom::Short,
        "twenty-four chats draw a short pane, and the head says so",
    );

    // `send` and `transcript` are one key every mounted tile writes, and the
    // frame keeps the last one drawn. The pane that owns those boxes is
    // therefore the bottom-most tile, not the first.
    let tiles: Vec<(f32, f32, f32, f32)> = keys
        .iter()
        .filter_map(|key| {
            window
                .read_with(cx, |window, _| window.tile_view_for_probe(key))
                .map(|view| view.read_with(cx, |tile, _| tile.bounds_for_probe()))
        })
        .collect();
    let (_, y, _, h) = tiles
        .iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .copied()
        .expect("the grid mounts its chats");
    let send = bounds(cx, "send").expect("the composer draws its send button");
    // The defect: the button's bottom fell outside the tile's own box.
    assert!(
        send.bottom().as_f32() <= y + h + 0.5,
        "the send button stays inside the tile ({} vs {})",
        send.bottom().as_f32(),
        y + h,
    );
    assert!(
        send.top().as_f32() >= y - 0.5,
        "and inside it on the way up too",
    );
    // The point of giving the chrome up: a transcript, not four pixels of one.
    let transcript = bounds(cx, "transcript").expect("the transcript draws");
    // The whole point of giving the chrome up. Before the ladder a 172 px
    // pane spent 52 + 116 and left the transcript four pixels.
    assert!(
        transcript.size.height.as_f32() >= 24.,
        "a short pane still draws a transcript ({} tall)",
        transcript.size.height.as_f32(),
    );
    // One line of head, and none of the workspace line it gave up.
    let head = bounds(cx, "tile-head").expect("the head draws");
    assert!(
        head.size.height.as_f32() < 40.,
        "a short pane draws one line of head ({} tall)",
        head.size.height.as_f32(),
    );
    assert!(
        bounds(cx, "tile-workspace").is_none(),
        "the workspace line is what a short head gives up first",
    );
    assert!(
        bounds(cx, "tile-title").is_some(),
        "the chat's name is the one thing the head keeps",
    );
}

#[gpui_kit::gpui::test]
fn a_tall_grid_keeps_the_whole_head_and_composer(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("density-tall-grid");
    // Two chats: one row, so each pane is the stage's whole height.
    let (_window, _keys, cx) = mount(cx, &home, 2, 0);

    assert_eq!(
        drawn_room(cx),
        TileRoom::Tall,
        "one row of chats draws a tall pane",
    );
    assert!(
        bounds(cx, "tile-workspace").is_some(),
        "a tall head draws both of its lines",
    );
    let head = bounds(cx, "tile-head").expect("the head draws");
    assert!(
        head.size.height.as_f32() > 40.,
        "a tall pane keeps its 52 px head ({} tall)",
        head.size.height.as_f32(),
    );
}

#[gpui_kit::gpui::test]
fn a_thin_pane_gives_the_queue_no_room_at_all(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("density-queue-share");

    // The share is the room's, and a thin pane has none to give: a queue strip
    // between a transcript and a composer that already have no room would be
    // the third thing to pay.
    assert_eq!(TileRoom::Tall.queue_share(), 0.28);
    assert_eq!(TileRoom::Short.queue_share(), 0.18);
    assert_eq!(
        TileRoom::Thin.queue_share(),
        0.,
        "a thin pane gives the queue nothing",
    );
    let mut previous = f32::MAX;
    for room in [TileRoom::Tall, TileRoom::Short, TileRoom::Thin] {
        assert!(
            room.queue_share() <= previous,
            "a shorter pane never gives the queue more ({room:?})",
        );
        previous = room.queue_share();
    }

    // Drawn: a short pane's open queue takes less of the tile than a tall
    // one's, because the share it may take is smaller.
    let (_window, _keys, cx) = mount(cx, &home, 24, 4);
    let toggle = bounds(cx, "queue-toggle").expect("the queue draws its header");
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    let strip = bounds(cx, "queue-strip-host").expect("the opened queue draws");
    let transcript = bounds(cx, "transcript").expect("the transcript draws");
    let tile = bounds(cx, "tile-head").expect("the head draws");
    let share = strip.size.height.as_f32() / (tile.size.height.as_f32() * 12.);
    assert!(
        share <= TileRoom::Short.queue_share() + 0.02,
        "a short pane's open queue takes at most its own share, took {share:.2}",
    );
    assert!(
        transcript.size.height.as_f32() >= 24.,
        "the transcript survives the opened queue ({} tall)",
        transcript.size.height.as_f32(),
    );
}
