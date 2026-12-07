//! The title bar is the window's one drag region, and the search on it is the
//! sidebar's filter moved up to where the family puts it.
//!
//! Two defects this pins, both found by using the window:
//!
//! * Only the flexible strip between the brand and the chip answered a drag,
//!   so the left half of the bar moved the window while the right half (the
//!   chip, the toggle, the cluster's gutter) did nothing. The bar now carries
//!   `WindowControlArea::Drag` as a whole, exactly as the sibling apps do, and
//!   every control on it occludes the region and stops the press so it stays
//!   a control.
//! * The filter field sat in the sidebar under the list's summary, while every
//!   other app in the family puts its search on the title bar, over the list
//!   it narrows. It now draws there, between the brand column and the window
//!   controls, and the field is the one that narrows the tree.

use gpui::{MouseButton, TestAppContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::Store;
use warp_agent::ui::window::WarpWindow;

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

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn bounds(cx: &mut gpui::VisualTestContext, selector: &'static str) -> gpui::Bounds<gpui::Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"))
}

/// A window over one folder and one chat: the bar draws its normal shape
/// (brand, links, search, toggle, cluster) around whatever the test asserts.
fn seeded_window<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
) -> (gpui::Entity<WarpWindow>, &'a mut gpui::VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let store = cx.update(Store::for_probe);
    let folder = workspace.to_string_lossy().to_string();
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    store.update(cx, |store, _cx| {
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            workspace.chats.push(warp_agent::store::SessionItem {
                id: "probe-chat".into(),
                title: "Probe chat".into(),
                updated_ms: 0,
                created_ms: 0,
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    (window, cx)
}

#[gpui::test]
fn the_whole_bar_drags_not_only_the_middle_of_it(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("titlebar-drag");
    let (window, cx) = seeded_window(cx, &home);

    let bar = bounds(cx, "titlebar");
    let left = bounds(cx, "titlebar-left");
    let right = bounds(cx, "titlebar-right");
    let field = bounds(cx, "sidebar-filter");
    let toggle = bounds(cx, "toggle-sidebar");

    // the two flexible columns and the field's place between them: the field
    // is the middle of the bar, and the left column is what puts it there
    assert!(
        left.origin.x >= bar.origin.x && left.right() <= field.left(),
        "the brand column ends where the search begins: {left:?} {field:?}"
    );
    assert!(
        right.origin.x >= field.right() && right.right() <= bar.right(),
        "the right column starts where the search ends: {right:?} {field:?}"
    );
    let bar_centre = bar.center().x;
    let field_centre = field.center().x;
    assert!(
        (bar_centre - field_centre).abs() < gpui::px(1.),
        "the search sits on the window's centre line: bar {bar_centre:?}, \
         field {field_centre:?}"
    );

    // Every gutter of the bar arms a move, not only the strip that used to
    // answer it: the padding left of the brand, the strip above and below the
    // field (the field is 32 high in a 46-high bar), and the space beside the
    // cluster.
    let gutters = [
        (
            "left inset",
            bar.origin.x + gpui::px(4.),
            bar.origin.y + bar.size.height / 2.,
        ),
        (
            "between the field and the chip",
            field.right() + gpui::px(4.),
            bar.center().y,
        ),
        (
            "under the field",
            field.center().x,
            bar.bottom() - gpui::px(4.),
        ),
        (
            "right of the toggle, left of the cluster",
            toggle.right() + gpui::px(4.),
            bar.center().y,
        ),
    ];
    for (name, x, y) in gutters {
        let at = gpui::point(x, y);
        cx.simulate_mouse_down(at, MouseButton::Left, gpui::Modifiers::default());
        draw(cx);
        assert!(
            window.read_with(cx, |window, _| window.titlebar_should_move_for_probe()),
            "{name} ({at:?}) is part of the bar's drag region"
        );
        cx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::default());
        draw(cx);
        assert!(
            !window.read_with(cx, |window, _| window.titlebar_should_move_for_probe()),
            "the release disarms the move at {name}"
        );
    }

    // A control island keeps its own press: pressing the field or a control
    // beside it must not arm a move, or the bar would eat the click that
    // focuses the text. The window buttons are the kit's own `occlude`d
    // controls, so they are not pressed here — a click on one would run the
    // platform verb the headless window does not implement.
    for (name, control) in [
        ("the search field", field.center()),
        ("the sidebar toggle", toggle.center()),
    ] {
        cx.simulate_mouse_down(control, MouseButton::Left, gpui::Modifiers::default());
        draw(cx);
        assert!(
            !window.read_with(cx, |window, _| window.titlebar_should_move_for_probe()),
            "{name} is a control, not a drag handle"
        );
        cx.simulate_mouse_up(control, MouseButton::Left, gpui::Modifiers::default());
        draw(cx);
    }
}

#[gpui::test]
fn the_filter_is_the_title_bar_field_and_still_narrows_the_tree(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("titlebar-filter");
    let (window, cx) = seeded_window(cx, &home);

    // The field is on the bar and the list starts under the bar, so the two
    // cannot both claim it: the list is the pane the bar sits above.
    let bar = bounds(cx, "titlebar");
    let field = bounds(cx, "sidebar-filter");
    let list = bounds(cx, "agent-list");
    assert!(
        field.top() >= bar.top() && field.bottom() <= bar.bottom(),
        "the search is inside the title bar: bar {bar:?}, field {field:?}"
    );
    assert!(
        !list.intersects(&field),
        "the search is not in the list pane: list {list:?}, field {field:?}"
    );

    // It is the sidebar's filter: typing in it narrows the tree, which is the
    // one behaviour the moved field had to keep.
    let filter = window
        .read_with(cx, |window, cx| window.sidebar_filter_focus_for_probe(cx))
        .expect("the title bar's search is built");

    // A click into the field focuses it: the bar under it is the drag region,
    // so the field has to win that press itself.
    let root = window.read_with(cx, |window, _| window.root_focus_handle());
    cx.update(|window, cx| window.focus(&root, cx));
    draw(cx);
    cx.simulate_click(field.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(
        cx.update(|window, _| filter.is_focused(window)),
        "a click in the title bar's search focuses it, not the window"
    );

    cx.update(|window, cx| window.focus(&filter, cx));
    draw(cx);
    cx.simulate_keystrokes("probe");
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, _| window.sidebar_filter_for_probe()),
        "probe",
        "the title bar's field writes the sidebar filter"
    );
    let filtered = window.read_with(cx, |window, cx| window.sidebar_rows_for_probe(cx));
    assert_eq!(
        filtered.last().map(String::as_str),
        Some("chat:probe-chat"),
        "the filter typed on the bar keeps the matching chat: {filtered:?}"
    );
    assert_eq!(
        filtered
            .iter()
            .filter(|row| row.starts_with("chat:"))
            .count(),
        1,
        "and drops every chat it does not match: {filtered:?}"
    );

    // `Ctrl K` is the family's chord for this search: it focuses the field
    // and selects the term, so typing replaces it instead of appending.
    cx.update(|window, cx| window.focus(&root, cx));
    draw(cx);
    cx.simulate_keystrokes("ctrl-k");
    draw(cx);
    assert!(
        cx.update(|window, _| filter.is_focused(window)),
        "Ctrl K puts the caret in the title bar's search"
    );
    cx.simulate_keystrokes("chat");
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, _| window.sidebar_filter_for_probe()),
        "chat",
        "the selected term was replaced, not appended to"
    );

    // The field belongs to the list: a hidden tree draws no search, and the
    // chord that opens the search brings the list back rather than focusing a
    // field over nothing.
    cx.update(|window, cx| window.focus(&root, cx));
    draw(cx);
    cx.simulate_keystrokes("ctrl-\\");
    draw(cx);
    assert!(
        cx.debug_bounds("titlebar-filter-slot").is_some(),
        "the bar keeps the field's room while the list is hidden"
    );
    assert!(
        cx.debug_bounds("sidebar-filter").is_none(),
        "a hidden list draws no search over it"
    );
    cx.simulate_keystrokes("ctrl-k");
    draw(cx);
    assert!(
        cx.debug_bounds("sidebar-filter").is_some(),
        "Ctrl K brings the list's field back"
    );
    assert!(
        cx.update(|window, _| filter.is_focused(window)),
        "and puts the caret in it"
    );
}
