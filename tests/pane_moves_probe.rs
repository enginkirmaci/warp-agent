//! The real window's pane row: the sidebar and each mounted tile's transcript
//! are joined by `warpui_kit_core::pane_nav`, so `←`/`→` and `Tab`/`Shift+Tab`
//! move between them in grid order and stop at the row's ends.
//!
//! The probe drives the real focus handles, not a copy of the key map: it
//! proves the sidebar hands off to the first tile, the transcripts walk in
//! `open_tiles` order, the row does not wrap, a hidden sidebar is not a stop,
//! and the composer keeps its own keys.

mod client_support;
use client_support::runtime::HomeGuard;

const MESSAGES: usize = 80;

use gpui::{Entity, FocusHandle, TestAppContext, VisualTestContext};
use warp_agent::store::ChatItem;
use warp_agent::ui::tile::TileView;
use warp_agent::ui::window::WarpWindow;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn is_focused(cx: &mut VisualTestContext, handle: &FocusHandle) -> bool {
    cx.update(|window, _| handle.is_focused(window))
}

fn step(cx: &mut VisualTestContext, keys: &str) {
    cx.simulate_keystrokes(keys);
    draw(cx);
}

#[gpui::test]
fn pane_moves_walk_the_sidebar_and_the_grid_in_order(cx: &mut TestAppContext) {
    let home = HomeGuard::new("pane-moves");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    let items: Vec<ChatItem> = (0..MESSAGES)
        .map(|key| ChatItem::UserMessage {
            key,
            text: format!(
                "probe message {key}: this transcript is long enough that its rows run \
                 past the bottom of the tile and the offset has somewhere to go."
            ),
            created_ms: 0,
            attachments: Vec::new(),
        })
        .collect();
    let (first, second, third) = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let first = store.seed_probe_tile(&folder, "probe-1", "Probe one", items, false, cx);
        let second = store.seed_probe_tile(&folder, "probe-2", "Probe two", Vec::new(), false, cx);
        let third = store.seed_probe_tile(&folder, "probe-3", "Probe three", Vec::new(), false, cx);
        // the real window renders a tile only once it is the open chat
        store.focus_tile(&first, cx);
        (first, second, third)
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let sidebar = window.read_with(cx, |window, _| window.sidebar_focus_handle());
    let first_view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&first))
        .expect("the first tile renders");
    let second_view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&second))
        .expect("the second tile renders");
    let third_view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&third))
        .expect("the third tile renders");
    let first_focus = first_view.read_with(cx, |tile, _| tile.transcript_focus_handle());
    let second_focus = second_view.read_with(cx, |tile, _| tile.transcript_focus_handle());
    let third_focus = third_view.read_with(cx, |tile, _| tile.transcript_focus_handle());

    // The sidebar is the row's start. `Tab` hands the keys to the first tile
    // in `open_tiles` order, not to whichever tile happens to look nearest.
    cx.update(|window, cx| window.focus(&sidebar, cx));
    draw(cx);
    assert!(is_focused(cx, &sidebar), "the sidebar starts focused");
    step(cx, "tab");
    assert!(
        is_focused(cx, &first_focus),
        "Tab moves from the sidebar to the first tile"
    );
    assert!(!is_focused(cx, &sidebar), "the sidebar gives the keys up");

    // The transcript keeps its scroll keys while its pane moves work.
    let before = scrolled(cx, &first_view);
    step(cx, "home");
    assert_eq!(scrolled(cx, &first_view), 0.0, "Home keeps its scroll job");
    step(cx, "down");
    let after = scrolled(cx, &first_view);
    assert!(
        after > 0.0 && before >= 0.0,
        "Down still scrolls the transcript ({after} from {before})"
    );
    assert!(
        is_focused(cx, &first_focus),
        "scrolling does not hand the keys away"
    );

    // `→`/`Tab` walk the grid in `open_tiles` order: first, second, third.
    step(cx, "right");
    assert!(
        is_focused(cx, &second_focus),
        "Right moves to the second tile"
    );
    step(cx, "tab");
    assert!(is_focused(cx, &third_focus), "Tab moves to the third tile");
    step(cx, "right");
    assert!(
        is_focused(cx, &third_focus),
        "the rightmost pane has no next stop"
    );
    step(cx, "tab");
    assert!(
        is_focused(cx, &third_focus),
        "Tab at the row end is a no-op"
    );

    // `←`/`Shift+Tab` walk back, then land on the sidebar.
    step(cx, "left");
    assert!(
        is_focused(cx, &second_focus),
        "Left moves to the previous tile"
    );
    step(cx, "shift-tab");
    assert!(
        is_focused(cx, &first_focus),
        "Shift+Tab moves to the previous tile"
    );
    step(cx, "left");
    assert!(
        is_focused(cx, &sidebar),
        "Left from the first tile reaches the sidebar"
    );
    step(cx, "left");
    assert!(
        is_focused(cx, &sidebar),
        "the sidebar is the row start: Left goes nowhere"
    );
    step(cx, "shift-tab");
    assert!(
        is_focused(cx, &sidebar),
        "Shift+Tab at the row start is a no-op"
    );

    // A hidden sidebar is not a stop: the first tile becomes the row start,
    // and the rest of the row still walks.
    store.update(cx, |store, cx| store.set_sidebar_visible(false, cx));
    draw(cx);
    cx.update(|window, cx| window.focus(&first_focus, cx));
    draw(cx);
    step(cx, "left");
    assert!(
        is_focused(cx, &first_focus),
        "with no sidebar drawn, the first tile has no left stop"
    );
    step(cx, "tab");
    assert!(
        is_focused(cx, &second_focus),
        "the rest of the row still moves"
    );
    store.update(cx, |store, cx| store.set_sidebar_visible(true, cx));
    draw(cx);

    // The composer and every text field keep their own keys: the transcript's
    // handler is on the transcript, so the focused composer never consults the
    // pane row.
    let composer = first_view.read_with(cx, |tile, cx| tile.composer_focus_for_probe(cx));
    cx.update(|window, cx| window.focus(&composer, cx));
    draw(cx);
    assert!(
        is_focused(cx, &composer),
        "the composer takes the keys from a click"
    );
    for key in ["left", "right", "tab", "shift-tab"] {
        step(cx, key);
        assert!(
            is_focused(cx, &composer),
            "{key} in the focused composer does not move a pane"
        );
        assert!(
            !is_focused(cx, &first_focus) && !is_focused(cx, &sidebar),
            "{key} leaves the transcript and sidebar unfocused"
        );
    }
    step(cx, "?");
    assert!(
        !window.read_with(cx, |window, _| window.shortcuts_open_for_probe()),
        "a focused composer keeps `?` as text instead of opening the sheet"
    );
}

/// `ListState` reports its scrollbar offset as a negative y (how far the
/// content moved up); the probe compares the positive distance scrolled.
fn scrolled(cx: &VisualTestContext, tile: &Entity<TileView>) -> f32 {
    -tile.read_with(cx, |tile, _| {
        tile.transcript_scroll_offset_for_probe().as_f32()
    })
}

/// Shift+Tab in the composer moves focus backward in the tab order instead of
/// cycling the tile's agent.
#[gpui::test]
fn shift_tab_in_composer_moves_focus_prev_without_changing_agent(cx: &mut TestAppContext) {
    let home = HomeGuard::new("composer-shift-tab");
    cx.update(|cx| {
        gpui_kit::init(cx);
        warp_agent::bind_composer_keys(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.agents = vec!["(default build)".into(), "build".into(), "plan".into()];
        let key = store.seed_probe_tile(&folder, "probe-1", "Probe one", Vec::new(), false, cx);
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.selected_agent = Some("build".into());
        }
        store.focus_tile(&key, cx);
        key
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    let tile_view = window
        .read_with(cx, |window, _| window.tile_view_for_probe(&key))
        .expect("the tile renders");
    let composer = tile_view.read_with(cx, |tile, cx| tile.composer_focus_for_probe(cx));
    cx.update(|window, cx| window.focus(&composer, cx));
    draw(cx);
    assert!(is_focused(cx, &composer));

    step(cx, "shift-tab");
    assert!(
        !is_focused(cx, &composer),
        "Shift+Tab in the composer hands focus to the previous tab stop"
    );
    store.read_with(cx, |store, _| {
        assert_eq!(
            store
                .tile_by_key(&key)
                .and_then(|tile| tile.selected_agent.as_deref()),
            Some("build"),
            "Shift+Tab no longer cycles the agent"
        );
    });
}
