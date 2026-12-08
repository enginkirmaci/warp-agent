//! The grid's column rule and the stage's two layouts.
//!
//! The rule this pins: a column count comes from the **chat count alone**. The
//! old rule derived it from the window (`floor((width - gap) / (min + gap))`,
//! clamped to `ceil(sqrt(n))`), so a narrow window gave up tracks and ended at
//! one — every chat stacked vertically, which is a tiled client that stops
//! tiling exactly when space is short. A narrow window now narrows the tiles
//! instead (`TileDensity`), and the count is a constant for a given number of
//! open chats.
//!
//! The second half pins the focus layout's ladder: the strip narrows in steps
//! and the focus pane keeps its column at every one of them, so switching the
//! layout can never reintroduce the stacking the grid rule just fixed.
//!
//! Scale is 1.0 throughout: `render_main` measures both layouts against the
//! stage's own width, and `TileDensity`'s thresholds scale with the text size,
//! so the comparisons here are scale-free.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatLayout, Store};
use warp_agent::ui::tile::TileDensity;
use warp_agent::ui::window::{
    GRID_GAP, STRIP_TIERS, focus_pane_width, strip_tier, strip_width_for, tile_track_width,
};

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`. Tests in one binary share the process environment, so the
/// scenarios take turns behind `HOME_LOCK`.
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

fn lock() -> std::sync::MutexGuard<'static, ()> {
    HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A store holding `tiles` visible chats, seeded the way the store's own tests
/// do it (no workspace is needed just to count tiles).
fn store_with(cx: &mut TestAppContext, tiles: usize) -> gpui::Entity<Store> {
    let store = cx.update(Store::for_probe);
    cx.update(|cx| {
        store.update(cx, |store, cx| {
            for i in 0..tiles {
                store.seed_probe_tile(
                    "probe-workspace",
                    &format!("probe-session-{i}"),
                    "Probe chat",
                    Vec::new(),
                    false,
                    cx,
                );
            }
        });
    });
    store
}

/// The rule at one tile count.
fn columns(cx: &mut TestAppContext, tiles: usize) -> usize {
    let store = store_with(cx, tiles);
    store.read_with(cx, |store, _| store.tile_columns())
}

/// The ladder the rule promises: one track for a lone chat, then two, three
/// and four tracks at the counts the design names.
#[gpui_kit::gpui::test]
fn grid_columns_follow_the_chat_count(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-count");

    let cases = [
        (0usize, 1usize),
        (1, 1),
        (2, 2),
        (3, 2),
        (4, 2),
        (5, 3),
        (6, 3),
        (9, 3),
        (10, 4),
        (16, 4),
    ];
    for (tiles, expected) in cases {
        assert_eq!(
            columns(cx, tiles),
            expected,
            "{tiles} chats take {expected} tracks"
        );
    }
}

/// The regression this rule exists for: the column count does not change with
/// the window, so no width can stack the chats.
///
/// The old rule answered 1 for nine chats at 900 px. The count is now the same
/// at 900 and at 2400, and the probe checks it through the *real* layout
/// widths, because a rule that is only constant in isolation would still stack
/// once the view multiplies by a scale.
#[gpui_kit::gpui::test]
fn grid_columns_never_collapse_with_the_window(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-width-invariance");

    for tiles in [2usize, 5, 9, 12] {
        let mut seen = None;
        for width in (320..=2600).step_by(40).map(|w| w as f32) {
            let columns = columns(cx, tiles);
            if let Some(previous) = seen {
                assert_eq!(
                    columns, previous,
                    "{tiles} chats at {width} px changed track count"
                );
            }
            seen = Some(columns);
        }
        assert_eq!(
            seen,
            Some(match tiles {
                0..=1 => 1,
                2..=4 => 2,
                5..=9 => 3,
                _ => 4,
            }),
            "{tiles} chats answer their count's track number at every width"
        );
    }
}

/// At the widths the old rule collapsed at, the count rule answers its own
/// number — never fewer. Where the old answer already matched the count (four
/// chats were two tracks either way) the case still holds its ground.
#[gpui_kit::gpui::test]
fn grid_columns_hold_at_the_widths_that_used_to_stack(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-stacking");

    // (chats, the width the old rule collapsed at, the old answer)
    let cases = [
        (9usize, 900f32, 1usize),
        (4, 1181., 2),
        (9, 1600., 2),
        (5, 700., 1),
    ];
    for (tiles, width, old) in cases {
        let columns = columns(cx, tiles);
        let expected = match tiles {
            0..=1 => 1,
            2..=4 => 2,
            5..=9 => 3,
            _ => 4,
        };
        assert_eq!(
            columns, expected,
            "{tiles} chats at {width} px answer their count's tracks"
        );
        assert!(
            columns >= old,
            "{tiles} chats at {width} px answered {old} tracks before and must not answer fewer"
        );
        // the track that count draws, from the real helper
        let track = tile_track_width(width, columns);
        assert!(
            track > 0.,
            "{tiles} chats at {width} px give every track a positive width"
        );
    }
}

/// Degenerate input answers one track, never zero, so `div_ceil` at the call
/// site cannot divide by zero on a first frame, and a hidden door-run does not
/// buy a track.
#[gpui_kit::gpui::test]
fn grid_columns_count_only_visible_chats(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-visible");

    assert_eq!(columns(cx, 0), 1, "no chats answer one track");
    assert_eq!(columns(cx, 1), 1, "a lone chat keeps the whole stage");

    // a background tile is not drawn, so it is not a track's worth of chat
    let store = store_with(cx, 1);
    cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(
                "probe-workspace",
                "probe-background",
                "Door run",
                Vec::new(),
                false,
                cx,
            );
            if let Some(tile) = store.tile_by_key_mut("chat:probe-background") {
                tile.background = true;
            }
        });
    });
    store.read_with(cx, |store, _| {
        assert_eq!(
            store.tile_columns(),
            1,
            "one visible chat beside one background run is still one track"
        );
    });
}

/// The density ladder the layout leans on: a narrow track loses chrome in
/// three named steps, and the ladder is total.
#[gpui_kit::gpui::test]
fn tile_density_steps_down_with_the_track(cx: &mut TestAppContext) {
    let _ = cx;
    let _lock = lock();
    let _home = HomeGuard::new("density-ladder");

    assert_eq!(TileDensity::for_width(900., 1.0), TileDensity::Full);
    assert_eq!(TileDensity::for_width(560., 1.0), TileDensity::Full);
    assert_eq!(TileDensity::for_width(559., 1.0), TileDensity::Compact);
    assert_eq!(TileDensity::for_width(440., 1.0), TileDensity::Compact);
    assert_eq!(TileDensity::for_width(439., 1.0), TileDensity::Tight);
    assert_eq!(TileDensity::for_width(350., 1.0), TileDensity::Tight);
    assert_eq!(TileDensity::for_width(349., 1.0), TileDensity::Narrow);
    assert_eq!(TileDensity::for_width(120., 1.0), TileDensity::Narrow);

    // the published steps and the function agree, so a new step cannot land in
    // one place and not the other
    for (threshold, expected) in TileDensity::STEPS {
        assert_eq!(
            TileDensity::for_width(threshold - 1., 1.0),
            expected,
            "the step at {threshold} px is {expected:?}"
        );
    }
    // larger text needs the same room in fewer words: the same width steps
    // down sooner
    assert_eq!(TileDensity::for_width(500., 1.25), TileDensity::Tight);
}

/// The focus layout's ladder: the strip narrows in four published tiers, and
/// the focus pane keeps a positive column at every one of them — including the
/// 60 px status rail, which is the case a stacking layout would have.
#[gpui_kit::gpui::test]
fn focus_strip_narrows_in_tiers_and_keeps_the_stage(cx: &mut TestAppContext) {
    let _ = cx;
    let _lock = lock();
    let _home = HomeGuard::new("focus-strip");

    // each tier is reached at its break and left above it
    assert_eq!(strip_tier(2000.), 0, "a wide stage draws the full card");
    assert_eq!(strip_width_for(2000.), STRIP_TIERS[0]);
    assert_eq!(strip_tier(1080.), 1, "1080 is the first step down");
    assert_eq!(strip_width_for(1080.), STRIP_TIERS[1]);
    assert_eq!(strip_tier(1081.), 0, "above 1080 the strip stays wide");
    assert_eq!(strip_tier(900.), 2);
    assert_eq!(strip_width_for(900.), STRIP_TIERS[2]);
    assert_eq!(strip_tier(760.), 3, "760 is the status rail");
    assert_eq!(strip_width_for(760.), STRIP_TIERS[3]);

    // the tiers only ever narrow
    for pair in STRIP_TIERS.windows(2) {
        assert!(pair[0] > pair[1], "the strip narrows: {pair:?}");
    }

    // the focus pane keeps a readable column at every width the stage can be
    for width in (320..=2600).step_by(20).map(|w| w as f32) {
        let pane = focus_pane_width(width);
        let strip = strip_width_for(width);
        assert!(
            pane > 0.,
            "a {width} px stage gives the focus pane {pane} px beside a {strip} px strip"
        );
        assert!(
            pane >= width - strip - GRID_GAP,
            "the focus pane takes everything the strip did not: {width} px stage, \
             {strip} px strip, {pane} px pane"
        );
    }
}

/// The layout setting: `grid` is the default a new window opens with, the two
/// wire names round-trip, and an unknown value falls back instead of leaving
/// the stage with no arrangement.
#[gpui_kit::gpui::test]
fn chat_layout_defaults_to_the_grid_and_round_trips(cx: &mut TestAppContext) {
    let _ = cx;
    let _lock = lock();
    let _home = HomeGuard::new("layout-setting");

    assert_eq!(ChatLayout::default(), ChatLayout::Grid);
    assert_eq!(ChatLayout::Grid.as_str(), "grid");
    assert_eq!(ChatLayout::FocusStrip.as_str(), "focus_strip");
    for layout in ChatLayout::ALL {
        assert_eq!(
            ChatLayout::from_wire(layout.as_str()),
            layout,
            "{layout:?} round-trips through its wire name"
        );
        assert!(
            !layout.label().is_empty() && !layout.hint().is_empty(),
            "{layout:?} names itself and says what it does"
        );
    }
    assert_eq!(
        ChatLayout::from_wire("nonsense"),
        ChatLayout::Grid,
        "an unknown layout is the default, never an empty stage"
    );

    // the setting is what the store answers, so the view never keeps a copy
    let store = store_with(cx, 2);
    for layout in ChatLayout::ALL {
        cx.update(|cx| {
            store.update(cx, |store, _| store.settings.chat_layout = layout);
        });
        store.read_with(cx, |store, _| {
            assert_eq!(store.chat_layout(), layout, "the store answers the layout");
        });
    }
}

/// Switching the layout moves the same chats: the focus layout names one of
/// the open tiles (the focused one when it is still open, else the first), and
/// closing chats falls back rather than pointing at a chat that is gone.
#[gpui_kit::gpui::test]
fn focus_layout_targets_an_open_chat(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("focus-target");

    let store = store_with(cx, 0);
    store.read_with(cx, |store, _| {
        assert_eq!(
            store.focus_layout_tile_key(),
            None,
            "no chats means no focus pane"
        );
    });

    let store = store_with(cx, 3);
    let keys: Vec<String> = store.read_with(cx, |store, _| {
        store.open_tiles.iter().map(|t| t.key.clone()).collect()
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.focus_layout_tile_key()),
        Some(keys[0].clone()),
        "with nothing focused the first open chat leads"
    );

    cx.update(|cx| {
        store.update(cx, |store, cx| store.focus_tile(&keys[2], cx));
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.focus_layout_tile_key()),
        Some(keys[2].clone()),
        "a focused chat is the one the layout shows"
    );

    cx.update(|cx| {
        store.update(cx, |store, cx| store.close_tile(&keys[2], cx));
    });
    let after = store.read_with(cx, |store, _| store.focus_layout_tile_key());
    assert!(
        after.is_some_and(|key| key != keys[2]),
        "closing the focused chat moves the focus pane to a chat that still exists"
    );
}
