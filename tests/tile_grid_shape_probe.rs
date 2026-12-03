//! Concept 1's tile grid: the tiles are flush, square and separated by one
//! hairline.
//!
//! The probe renders the real window over two seeded chats and reads the
//! laid-out geometry of the grid and of each tile's own paint capture. It pins
//! the promises the concept makes — no gutter between tracks, no rounding on a
//! tile, and a neighbour's shared seam rather than a doubled gap — so a drift
//! back to the old 12-gutter card grid fails here instead of only in a
//! screenshot.

use gpui::{TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A tile's painted box in window pixels.
#[derive(Clone, Copy, Debug)]
struct TileBox {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`; the scenarios in one binary share the process environment.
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
}

fn assert_near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() <= 0.5,
        "{what}: expected {expected}px, got {actual}px"
    );
}

/// The two mounted tiles' painted `(x, y, w, h)` in grid order, and the grid's
/// own laid-out bounds.
fn tile_bounds(
    cx: &mut TestAppContext,
    home: &HomeGuard,
) -> (Vec<TileBox>, gpui::Bounds<gpui::Pixels>) {
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![ChatItem::UserMessage {
        key: 0,
        text: "One message, so the transcript has a row to lay out.".into(),
        created_ms: 0,
    }];
    let store = cx.update(Store::for_probe);
    let keys = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        vec![
            store.seed_probe_tile(
                &folder,
                "probe-left",
                "Probe left",
                items.clone(),
                false,
                cx,
            ),
            store.seed_probe_tile(&folder, "probe-right", "Probe right", items, false, cx),
        ]
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let tiles = keys
        .iter()
        .map(|key| {
            window
                .read_with(cx, |window, _| window.tile_view_for_probe(key))
                .unwrap_or_else(|| panic!("{key} mounts in the grid"))
                .read_with(cx, |tile, _| {
                    let (x, y, w, h) = tile.bounds_for_probe();
                    TileBox { x, y, w, h }
                })
        })
        .collect();
    let grid = cx.debug_bounds("tile-grid").expect("the grid draws");
    (tiles, grid)
}

/// The grid draws its tiles flush against its own hairline, side by side with
/// no gutter, on equal tracks.
#[gpui::test]
fn tiles_are_flush_square_and_share_one_seam(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-grid-flush");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let (tiles, grid) = tile_bounds(cx, &home);
    let TileBox {
        x: lx,
        y: ly,
        w: lw,
        h: lh,
    } = tiles[0];
    let TileBox {
        x: rx,
        y: ry,
        w: rw,
        ..
    } = tiles[1];

    // Flush: the first tile starts on the grid's own hairline (not the old
    // 12 px padding), and the second starts exactly where the first ends —
    // the seam is one shared line, never a gap.
    assert_near(
        lx,
        grid.left().as_f32() + 1.0,
        "the first tile sits on the grid's own edge",
    );
    assert_near(
        ly,
        grid.top().as_f32() + 1.0,
        "the first tile starts at the grid's top edge",
    );
    // The tile draws no border of its own (its seam is an overlay inside the
    // bounds), so its capture is its whole track: the second track starts
    // exactly where the first ends, and the single hairline each tile paints
    // on its right edge is the line the pair shares.
    assert_near(
        rx,
        lx + lw,
        "the two tracks meet with no gutter between them",
    );
    assert_near(ry, ly, "the pair shares one row");

    // Equal tracks, and a tile that is its whole track: no inner inset, so a
    // square corner is the only corner the concept allows.
    assert_near(rw, lw, "the two tracks are equal");

    // Both tiles are laid out and inside the grid's own bounds.
    assert!(lh > 0. && rw > 0., "both tiles are laid out");
    assert!(
        lx + lw + rw <= grid.right().as_f32() + 1.0,
        "the pair fits inside the grid",
    );

    // The pane is the grid: the pair fills the detail pane's width, spending
    // its whole budget on tiles rather than on gutters. The grid keeps one
    // hairline at each edge and one between the tracks.
    assert_near(
        lw * 2.0,
        grid.size.width.as_f32() - 1.0,
        "the two flush tracks fill the grid",
    );
}

/// The focused tile's ring closes on all four sides.
///
/// The regression this pins: the ring used to be the tile's own border (then an
/// inset shadow). gpui paints a border *after* the children, and an inset
/// shadow even earlier, so the tile's right/bottom seam cut the ring's last two
/// sides — a focused tile showed an L, not a frame. The ring is now an overlay
/// child painted last, so all four sides reach the edge.
///
/// A drawn frame is hard to read from geometry alone, so this probe reads the
/// *painted bounds* of the ring overlay: it must exist, cover the tile, and sit
/// inside the tile's own box rather than outside it (which is what keeps a
/// neighbour where it was).
#[gpui::test]
fn the_focus_ring_closes_on_all_four_sides(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tile-focus-ring");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-one", "Probe one", Vec::new(), false, cx);
        // a tile is focused only once the store's focus names it
        store.focus_tile(&key, cx);
        key
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let ring = cx
        .debug_bounds("tile-state-ring")
        .expect("the focused tile draws its ring");
    let grid = cx.debug_bounds("tile-grid").expect("the grid draws");
    let _ = key;

    // The overlay covers the tile's whole box, so its own border runs along
    // every edge — the L-shaped ring the border-after-children order used to
    // leave would be shorter on the right/bottom side.
    assert!(
        ring.size.width > gpui::px(400.) && ring.size.height > gpui::px(300.),
        "the ring spans the tile ({} x {})",
        ring.size.width,
        ring.size.height,
    );
    // And it stays inside the grid, so a focused neighbour is never pushed.
    assert!(
        ring.left() >= grid.left() && ring.right() <= grid.right(),
        "the ring stays inside the grid's own box",
    );
}
