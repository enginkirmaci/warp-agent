//! The real window's agents tree: a chat's flyout and the title bar's running
//! panel read one forest, indented by depth, with the status word on every row.

use gpui::TestAppContext;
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
            std::env::temp_dir().join(format!("warp-agent-agents-{name}-{}", std::process::id()));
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

#[gpui::test]
fn the_flyout_and_the_panel_show_the_whole_run_indented(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tree");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.add_workspace(&folder, cx);
            // a two-level run under one chat, the child still working
            store.seed_probe_tile(&folder, "session-root", "Root chat", Vec::new(), true, cx);
            store.seed_probe_run("session-root", "session-child", "Explore");
            store.seed_probe_run("session-child", "session-grandchild", "Build");
        });
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // the chat opens with its flyout, which is where the tree lives
    draw(cx);

    let flyout = window.read_with(cx, |window, cx| window.flyout_agent_rows_for_probe(cx));
    let shown: Vec<(String, usize, String)> = flyout
        .iter()
        .map(|row| (row.0.clone(), row.1, row.2.clone()))
        .collect();
    assert_eq!(
        shown,
        vec![
            ("Explore → Root chat".to_string(), 0, "Running".to_string()),
            ("Build → Explore".to_string(), 1, "Running".to_string()),
        ],
        "the flyout lists the subtree, indented from its own chat"
    );

    // the title bar's panel draws the same tree under the chat
    window.update(cx, |window, _cx| window.open_running_for_probe());
    draw(cx);
    let panel = window.read_with(cx, |window, cx| window.running_rows_for_probe(cx));
    assert_eq!(
        panel,
        vec![
            ("Root chat".to_string(), 0, "Running".to_string()),
            ("Explore → Root chat".to_string(), 1, "Running".to_string()),
            ("Build → Explore".to_string(), 2, "Running".to_string()),
        ],
        "the panel hangs every run under its chat"
    );

    // the chip counts chats, never runs
    let activity = window.read_with(cx, |window, cx| window.activity_for_probe(cx));
    assert_eq!(activity.as_deref(), Some("Root chat"));

    // a chat whose own turn ended but whose run still works stays live
    store.update(cx, |store, _cx| {
        store.seed_probe_run("session-root", "session-child", "Explore");
    });
    let live = store.read_with(cx, |store, _| store.running_chats());
    assert_eq!(live, 1, "the chat under a live run is still one live chat");
}
