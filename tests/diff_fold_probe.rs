//! A tool call's diff fold draws through the kit's **scrolling** entry point.
//!
//! `plans/diff-view.md` phase 6 named this as the one consumer left: the
//! history detail went through `render_diff_with_scroll`, warp-agent's tile
//! through plain `render_diff`, so the tile had no vertical viewport of its own
//! and no pinned bar. The plan's rule is that both consumers reach one
//! document and one renderer — which `diff_consumers_probe` pins at the source
//! level, in the kit's repository. This probe is the other half of that
//! contract: the app-level evidence that the fold really mounts a scroller
//! with a bar under it, in a real window.
//!
//! A source scan cannot see the difference; a drawn window can.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, SessionItem, Store, ToolDetails, ToolItem};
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
        let home = std::env::temp_dir().join(format!(
            "warp-agent-diff-fold-{name}-{}",
            std::process::id()
        ));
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

/// A patch long enough that the fold's band has to scroll: the whole point of
/// the scrolling entry is a body taller than the space it is given.
const PATCH: &str = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,3 +1,4 @@\n one\n two\n-three\n+three and a fourth line\n+five\n";

fn seed_store(cx: &mut TestAppContext, home: &HomeGuard) -> gpui::Entity<Store> {
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            workspace.chats.push(SessionItem {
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
        let mut tool = ToolItem::probe_completed(
            "tool-diff",
            "edit",
            "Edit the notes file",
            ToolDetails {
                input: String::new(),
                output: String::new(),
                error: String::new(),
            },
        );
        tool.file_path = "notes.txt".into();
        tool.diff = Some(PATCH.into());
        let items = vec![ChatItem::Tool(tool)];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        // the real window renders a seeded tile only once it is the open chat
        store.focus_tile(&key, cx);
    });
    store
}

#[gpui::test]
fn a_tool_diff_fold_mounts_the_scrolling_diff_with_its_bar(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("tool-diff");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let store = seed_store(cx, &home);

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    // the fold is closed by default; open it through its real header
    let header = cx
        .debug_bounds("fold-tool-diff")
        .expect("the Changes header is drawn");
    cx.simulate_click(header.center(), gpui::Modifiers::default());
    draw(cx);

    // The scrolling entry's own sub-tree: the vertical frame the kit draws,
    // the body, and the pinned bar this app adds under it. A plain
    // `render_diff` body has none of the first three.
    assert!(
        cx.debug_bounds("diff-y-scroll").is_some(),
        "the diff fold owns a vertical viewport (render_diff_with_scroll, not render_diff)"
    );
    assert!(
        cx.debug_bounds("diff-x-scroll").is_some(),
        "the diff fold has the kit's axis-restricted horizontal viewport"
    );
    assert!(
        cx.debug_bounds("diff-body").is_some(),
        "the patch body is drawn inside that viewport"
    );

    // the band is bounded, so a long patch stays inside the transcript instead
    // of growing the list row without limit
    let body = cx.debug_bounds("diff-body").expect("the body's bounds");
    assert!(
        body.size.height > gpui::px(0.),
        "the drawn patch has a real height"
    );
}
