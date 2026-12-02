//! The real window's sidebar filter: it reads workspace names *and* chat
//! titles, keeps a title match out of the cap's reach, and never hides one
//! behind a folded folder.
//!
//! The regression this pins: the filter matched `ws.name` alone, so a
//! workspace with hundreds of chats disappeared entirely when the word typed
//! lived only in a chat title — and the list went empty, though the row was
//! there all along.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{SessionItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// The chats the All list draws per workspace before anything is typed; the
/// probe's fixture is longer than this on purpose, so a match past the cap
/// exists.
const CAP: usize = 20;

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

fn chat(id: &str, title: &str, updated_ms: i64) -> SessionItem {
    SessionItem {
        id: id.into(),
        title: title.into(),
        updated_ms,
        created_ms: updated_ms,
        is_pinned: false,
        is_selected: false,
        is_running: false,
        is_editing: false,
        draft_title: String::new(),
    }
}

/// Opens or folds a workspace the way its own row does, through the store.
fn set_folded(
    cx: &mut gpui::VisualTestContext,
    store: &gpui::Entity<Store>,
    folder: &str,
    folded: bool,
) {
    store.update(cx, |store, cx| {
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == folder)
        {
            workspace.state.collapsed = folded;
        }
        cx.notify();
    });
}

/// Sets the filter through the real window and returns the rows it leaves.
fn filter(
    cx: &mut gpui::VisualTestContext,
    window: &gpui::Entity<WarpWindow>,
    text: &str,
) -> Vec<String> {
    let rows = window.update(cx, |window, cx| {
        window.set_sidebar_filter_for_probe(text, cx)
    });
    draw(cx);
    rows
}

/// Whether the real row for `id` draws its title semibold under the filter.
fn bold(cx: &mut gpui::VisualTestContext, window: &gpui::Entity<WarpWindow>, id: &str) -> bool {
    window.read_with(cx, |window, cx| {
        window.sidebar_title_is_bold_for_probe(id, cx)
    })
}

fn chat_rows(rows: &[String]) -> Vec<&str> {
    rows.iter()
        .filter(|row| row.starts_with("chat:"))
        .map(String::as_str)
        .collect()
}

/// The fixture folder's own chats: `other-chat` belongs to the other folder
/// and is always drawn, so the cap is counted on these alone.
fn suite_chat_rows(rows: &[String]) -> Vec<&str> {
    chat_rows(rows)
        .into_iter()
        .filter(|row| row.starts_with("chat:chat-"))
        .collect()
}

#[gpui::test]
fn the_filter_reaches_a_chat_title_past_the_cap(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("sidebar-filter");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    // Two folders whose names say nothing about the query: `warp-suite` holds
    // the matching chat, `other-folder` holds none.
    let suite = home.home.join("warp-suite");
    let other = home.home.join("other-folder");
    let lonely = home.home.join("lonely-folder");
    std::fs::create_dir_all(&suite).expect("suite folder");
    std::fs::create_dir_all(&other).expect("other folder");
    std::fs::create_dir_all(&lonely).expect("lonely folder");
    let suite_folder = suite.to_string_lossy().to_string();
    let other_folder = other.to_string_lossy().to_string();
    let lonely_folder = lonely.to_string_lossy().to_string();

    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&suite_folder, cx);
        store.add_workspace(&other_folder, cx);
        // a folder with nothing in it at all
        store.add_workspace(&lonely_folder, cx);
        // The store's order is pinned-then-recent, so `index` 0 is the newest.
        // The only "AGENTS" title sits past the cap, at the 25th position.
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == suite_folder)
        {
            for index in 0..30 {
                let title = if index == 24 {
                    "AGENTS: the probe's match".to_string()
                } else {
                    format!("Chat {index}")
                };
                workspace
                    .chats
                    .push(chat(&format!("chat-{index}"), &title, (30 - index) as i64));
            }
            // a folded folder: a title match must still show its chats
            workspace.state.collapsed = true;
        }
        if let Some(workspace) = store
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.folder_path() == other_folder)
        {
            // a live chat whose title answers the same query, for the Running
            // scope, and one that must never join a scoped list by title alone
            let mut running = chat("running-chat", "AGENTS: a live one", 2);
            running.is_running = true;
            workspace.chats.push(running);
            workspace.chats.push(chat("other-chat", "Unrelated", 1));
        }
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    let suite_row = format!("workspace:{suite_folder}");
    let lonely_row = format!("workspace:{lonely_folder}");

    // With no filter the folder is folded: its row shows, its chats do not.
    let folded = filter(cx, &window, "");
    assert!(
        folded.contains(&suite_row),
        "the workspace shows with no filter: {folded:?}"
    );
    assert!(
        !chat_rows(&folded)
            .iter()
            .any(|row| row.starts_with("chat:chat-")),
        "a folded folder draws no chats of its own with no filter: {folded:?}"
    );

    // Opened, the same folder obeys the twenty-chat cap: the empty filter caps.
    set_folded(cx, &store, &suite_folder, false);
    draw(cx);
    let unfiltered = filter(cx, &window, "");
    assert_eq!(
        suite_chat_rows(&unfiltered).len(),
        CAP,
        "the empty filter keeps the twenty-chat cap: {unfiltered:?}"
    );
    assert!(
        !unfiltered.contains(&"chat:chat-24".to_string()),
        "the 25th chat is behind the cap: {unfiltered:?}"
    );
    // fold it again: a title match has to open it by itself
    set_folded(cx, &store, &suite_folder, true);
    draw(cx);

    // Typing a word that lives only in a chat title keeps the workspace and
    // opens it on that chat, cap or no cap.
    let matched = filter(cx, &window, "AGENTS");
    assert!(
        matched.contains(&suite_row),
        "a chat-title match keeps the workspace row: {matched:?}"
    );
    assert!(
        matched.contains(&"chat:chat-24".to_string()),
        "the matching chat row is drawn even though it is past the cap: {matched:?}"
    );
    assert_eq!(
        chat_rows(&matched),
        vec!["chat:running-chat", "chat:chat-24"],
        "a title match shows the matching chats, nothing else: {matched:?}"
    );
    assert!(
        !matched.contains(&lonely_row),
        "a workspace with no match drops out: {matched:?}"
    );

    // The match is case-insensitive, like the name match always was.
    let lowered = filter(cx, &window, "agents");
    assert_eq!(
        lowered, matched,
        "the filter folds case for titles as it does for names"
    );

    // Today's name match still works, and it keeps the folder's own folded
    // state: a folded folder stays folded and shows no chats.
    let named = filter(cx, &window, "warp");
    assert!(
        named.contains(&suite_row),
        "the workspace name match keeps the row: {named:?}"
    );
    assert_eq!(
        chat_rows(&named).len(),
        0,
        "a name match on a folded folder draws no chats, as before: {named:?}"
    );

    // Opened, the folder draws its normal rows: the cap lifts only because the
    // filter is typing, and the rows are the folder's, not just the matches.
    set_folded(cx, &store, &suite_folder, false);
    draw(cx);
    let named_open = filter(cx, &window, "warp");
    assert_eq!(
        suite_chat_rows(&named_open).len(),
        CAP + 10,
        "an open folder under a name match draws its normal rows: {named_open:?}"
    );
    assert!(
        named_open.contains(&"chat:chat-0".to_string()),
        "the normal rows are the folder's own, not the matches: {named_open:?}"
    );

    // A name match on a folder with no chats draws its row and no chat row:
    // the hint names the chats, not the workspaces.
    set_folded(cx, &store, &lonely_folder, false);
    draw(cx);
    let no_chats = filter(cx, &window, "lonely");
    assert!(
        no_chats.contains(&lonely_row),
        "the folder's own row still draws: {no_chats:?}"
    );
    assert!(
        no_chats.contains(&"hint:No matching chats".to_string()),
        "a matched workspace with no chat row says so: {no_chats:?}"
    );

    // A name match does not restyle a title its query never answered.
    assert!(
        !bold(cx, &window, "chat-24"),
        "the row keeps the normal weight under a name match"
    );

    // A matched title draws at the selected row's weight, so the row is
    // findable in a long list; the field's own string is the one that changed.
    let highlighted = filter(cx, &window, "Agents");
    assert!(
        highlighted.contains(&"chat:chat-24".to_string()),
        "the title match draws the row: {highlighted:?}"
    );
    assert!(
        bold(cx, &window, "chat-24"),
        "the matched title takes the selected weight"
    );
    assert!(
        !bold(cx, &window, "chat-0"),
        "a title the filter did not match keeps the normal weight"
    );
    assert_eq!(
        window.read_with(cx, |window, _| window.sidebar_filter_for_probe()),
        "Agents",
        "the probe set the field's own filter string"
    );

    // A filter that matches nothing says so by workspace, not by chat.
    let nothing = filter(cx, &window, "nothing-matches-this");
    assert!(
        nothing.contains(&"hint:No matching workspace".to_string()),
        "an unmatched filter names the workspaces: {nothing:?}"
    );

    // A scoped list still narrows by its scope first: Running keeps the live
    // chat the filter matched, Favorites keeps the starred workspace's chats.
    filter(cx, &window, "");
    window.update(cx, |window, cx| {
        window.click_sidebar_scope_for_probe("running", cx)
    });
    draw(cx);
    let running = filter(cx, &window, "AGENTS");
    assert_eq!(
        window.read_with(cx, |window, _| window.sidebar_scope_for_probe()),
        "running",
        "the probe switched to the Running chip"
    );
    assert!(
        running.contains(&"chat:running-chat".to_string()),
        "a running chat that matches is kept: {running:?}"
    );
    assert!(
        !running.contains(&"chat:chat-24".to_string()),
        "the same title in the All scope is not running: {running:?}"
    );

    // The scope excludes it, so no title match can pull it in: Needs attention
    // has nothing here, and the empty hint says so rather than showing a chat.
    window.update(cx, |window, cx| {
        window.click_sidebar_scope_for_probe("needs-you", cx)
    });
    draw(cx);
    let needing = filter(cx, &window, "AGENTS");
    assert!(
        !needing.iter().any(|row| row.starts_with("chat:")),
        "a scope the chat is not in keeps no row for it: {needing:?}"
    );
    assert!(
        needing.contains(&"hint:Nothing needs attention".to_string()),
        "an empty scope keeps its own hint: {needing:?}"
    );

    window.update(cx, |window, cx| {
        window.click_sidebar_scope_for_probe("all", cx)
    });
    draw(cx);
}
