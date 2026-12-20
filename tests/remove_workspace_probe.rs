//! The sidebar's two-click "Remove workspace": the first click arms the row
//! (Confirm) and keeps the menu mounted; the second removes the workspace and
//! closes the menu instead of leaving it over the changed list.
//!
//! The regression this pins: a menu row stops the mouse-down, so the menu
//! card's own `on_click` never fires for a press on a row. The row therefore
//! has to close the menu itself once its action has run — otherwise the stale
//! menu stays up with the removed workspace's entries.

use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::Store;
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
}

fn selector(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

#[gpui_kit::gpui::test]
fn confirm_removes_the_workspace_and_closes_the_menu(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("remove-workspace");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("scratch");
    let other = home.home.join("other");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    std::fs::create_dir_all(&other).expect("other folder");
    let folder = workspace.to_string_lossy().to_string();
    let other_folder = other.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&other_folder, cx);
        store.add_workspace(&folder, cx);
        store.select_workspace(&folder, cx);
    });
    // the folder vanished (a pruned worktree / deleted checkout) while its
    // workspace entry is still in the list, expanded and selected
    std::fs::remove_dir_all(&workspace).expect("remove scratch folder");

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    let row = cx
        .debug_bounds(selector(format!("workspace-row:{folder}")))
        .expect("workspace row");
    let at = row.center();
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    draw(cx);
    assert!(
        cx.debug_bounds("menu-0").is_some(),
        "the context menu draws its rows"
    );

    let remove = cx.debug_bounds("menu-2").expect("Remove workspace row");
    cx.simulate_click(remove.center(), Modifiers::default());
    draw(cx);
    assert_eq!(
        store.read_with(cx, |store, _| store.menu_armed.clone()),
        Some(format!("remove-workspace:{folder}")),
        "the first click arms the row"
    );
    assert!(
        cx.debug_bounds("menu-2").is_some(),
        "the menu stays mounted for the Confirm click"
    );
    assert!(
        store.read_with(cx, |store, _| store
            .workspaces
            .iter()
            .any(|w| w.folder_path() == folder)),
        "the workspace still exists after arming"
    );

    let confirm = cx.debug_bounds("menu-2").expect("Confirm row");
    cx.simulate_click(confirm.center(), Modifiers::default());
    draw(cx);
    assert!(
        !store.read_with(cx, |store, _| store
            .workspaces
            .iter()
            .any(|w| w.folder_path() == folder)),
        "the second click removes the workspace"
    );
    assert!(
        cx.debug_bounds("menu-0").is_none(),
        "the menu closes after the removal runs"
    );
    let rows = window.read_with(cx, |window, cx| window.sidebar_rows_for_probe(cx));
    assert!(
        !rows.iter().any(|row| row == &format!("workspace:{folder}")),
        "the sidebar drops the row: {rows:?}"
    );
}
