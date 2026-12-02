//! The grid's column rule, driven through the real store.
//!
//! The regression this pins: `tile_columns` laid out `ceil(sqrt(n))` columns
//! and ignored the window entirely, so 3 tiles became a 2×2 with one empty
//! cell, and 9 tiles on a 1500 px window became three ~490 px columns — every
//! one of them under `TileDensity::COMPACT_WIDTH`, so the composer dropped to
//! Compact and hid the harness/context detail exactly when the grid was
//! busiest.
//!
//! The rule now is `clamp(floor((grid_width - gap) / (min_track + gap)), 1,
//! ceil(sqrt(n)))`: the sqrt answer stays an upper bound, the width is a hard
//! floor, and `tile_track_width` remains the single place that turns
//! `(width, columns)` into a track. The track assertions below use the real
//! `tile_track_width` and the real `TileDensity::for_width`, so the layout
//! promise ("never Compact by the layout's own doing") is pinned, not copied.
//!
//! Scale is 1.0 throughout: `render_main` multiplies `MIN_TRACK_WIDTH` by the
//! text scale and `TileDensity`'s thresholds by the same factor, so the
//! comparison is scale-free.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::Store;
use warp_agent::ui::tile::TileDensity;
use warp_agent::ui::window::{GRID_GAP, MIN_TRACK_WIDTH, tile_track_width};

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

/// A store holding `tiles` visible chats, the way the store's own tests seed
/// them (`seed_probe_tile`; no workspace is needed just to count tiles).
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

/// The rule at one `(tiles, width)` pair, through the real store.
fn columns(cx: &mut TestAppContext, tiles: usize, width: f32) -> usize {
    let store = store_with(cx, tiles);
    store.read_with(cx, |store, _| {
        store.tile_columns(width, MIN_TRACK_WIDTH, GRID_GAP)
    })
}

/// The count alone: today's answer, and the upper bound the rule keeps.
fn sqrt_columns(tiles: usize) -> usize {
    ((tiles as f64).sqrt().ceil() as usize).max(1)
}

/// A wide window lets the sqrt bound decide: 0 and 1 tiles keep one column,
/// 2..4 make a single row of two, 5..9 two rows of three.
///
/// The width is 1800 px, not the report's 1600: three tracks at the floor need
/// `3 * (572 + 12) + 12 = 1764` px, so *no* 1600 px grid can honestly give
/// three readable columns — 1600 px answering 2 is the fix working, not a
/// missed case (see the narrow test).
#[gpui_kit::gpui::test]
fn grid_wide_width_keeps_the_sqrt_bound(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-wide");

    let cases = [
        (0usize, 1usize),
        (1, 1),
        (2, 2),
        (3, 2),
        (4, 2),
        (5, 3),
        (9, 3),
    ];
    for (tiles, expected) in cases {
        let columns = columns(cx, tiles, 1800.);
        assert_eq!(
            columns, expected,
            "{tiles} tiles at 1800 px take {expected} columns"
        );
        assert_eq!(
            columns,
            sqrt_columns(tiles),
            "the width never adds a column past the sqrt answer at 1800 px"
        );
    }
    // 1600 px is the report's own number: two tracks, because a third would
    // be ~513 px and drop every tile into Compact.
    assert_eq!(columns(cx, 9, 1600.), 2, "9 tiles at 1600 px: two tracks");
}

/// A narrow window gives up columns instead of squeezing tracks: 9 tiles at
/// 900 px fall from sqrt's 3 to 1, and the 1500 px case from the report falls
/// to 2 (the old 3 made every tile ~490 px, i.e. Compact).
#[gpui_kit::gpui::test]
fn grid_narrow_width_collapses_below_the_sqrt_answer(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-narrow");

    assert_eq!(
        columns(cx, 9, 900.),
        1,
        "9 tiles at 900 px: only one track fits the floor"
    );
    assert_eq!(
        columns(cx, 9, 1500.),
        2,
        "9 tiles at 1500 px: two tracks, not the old three ~490 px ones"
    );
    assert_eq!(
        columns(cx, 4, 1181.),
        2,
        "4 tiles at a 1181 px grid keep two columns of ~578 px"
    );
    for (tiles, width) in [(9usize, 900f32), (9, 1500.), (4, 1181.), (5, 700.)] {
        let columns = columns(cx, tiles, width);
        assert!(columns >= 1, "{tiles} tiles at {width} px never drop to 0");
        assert!(
            columns <= sqrt_columns(tiles),
            "{tiles} tiles at {width} px never exceed the sqrt answer"
        );
        if width < 1181. {
            assert!(
                columns < sqrt_columns(tiles),
                "{tiles} tiles at {width} px give up a column before squeezing"
            );
        }
    }
}

/// Degenerate widths answer one column, never zero: the rule is total, so a
/// first frame at 0 px (a window being placed) cannot build a 0-column grid
/// and `div_ceil` cannot divide by zero.
#[gpui_kit::gpui::test]
fn grid_degenerate_widths_answer_one_column(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-degenerate");

    for width in [0., -1., -500., f32::MIN, f32::NAN] {
        assert_eq!(columns(cx, 9, width), 1, "width {width} answers one column");
    }
    // no tiles, or one: the count rule alone already answers 1
    assert_eq!(columns(cx, 0, 1600.), 1);
    assert_eq!(columns(cx, 1, 1600.), 1);
    // a background tile is not drawn, so it is not a column's worth of tile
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
            store.tile_columns(1600., MIN_TRACK_WIDTH, GRID_GAP),
            1,
            "one visible tile beside one background tile is still one column"
        );
    });
}

/// The promise the whole change exists for: every column count the rule
/// returns keeps its real track at or above the floor, and that track's
/// density is `Full`, so the layout itself can never push a tile into
/// Compact. Swept over tile counts and widths, including the narrow ones, and
/// skipping only windows too small to fit one track at all (there the single
/// column is already the widest possible tile).
#[gpui_kit::gpui::test]
fn grid_tracks_never_fall_into_compact(cx: &mut TestAppContext) {
    let _lock = lock();
    let _home = HomeGuard::new("grid-tracks");

    let mut checked = 0;
    for tiles in [2usize, 3, 4, 5, 9, 12] {
        for width in (600..=2400).step_by(50).map(|w| w as f32) {
            if width < MIN_TRACK_WIDTH + 2. * GRID_GAP {
                continue;
            }
            let columns = columns(cx, tiles, width);
            let track = tile_track_width(width, columns);
            assert!(
                track >= MIN_TRACK_WIDTH,
                "{tiles} tiles at {width} px: {columns} columns leave a {track} px track, \
                 under the {} px floor",
                MIN_TRACK_WIDTH
            );
            assert_eq!(
                TileDensity::for_width(track, 1.0),
                TileDensity::Full,
                "{tiles} tiles at {width} px: a {track} px track is Full, not Compact"
            );
            checked += 1;
        }
    }
    assert!(
        checked > 100,
        "the sweep actually covered the grid: {checked}"
    );
}
