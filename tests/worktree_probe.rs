//! The composer's worktree toggle at the store seam: the toggle is offered only
//! where warp-agent knows the workspace is a repository, and the first send
//! creates the worktree before it creates a session.
//!
//! The git call itself lives in `warpui-kit-worktree` and is tested there
//! against real repositories; here the real GUI-owned worktree worker runs it
//! against real git repositories and reports on the store's runtime outcome
//! lane, exactly as the app does. No event is injected through a legacy lane.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{TestAppContext, px};
use std::path::{Path, PathBuf};
use std::process::Command;
use warp_agent::store::{ChatItem, SessionItem, Store, WorktreeView};

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A real repository. Without a commit the kit refuses to branch, which is the
/// failure the creation probe needs.
fn make_repo(path: &Path, commit: bool) {
    std::fs::create_dir_all(path).expect("repository folder");
    git(path, &["init", "-q"]);
    if commit {
        git(path, &["config", "user.email", "probe@example.invalid"]);
        git(path, &["config", "user.name", "Probe"]);
        std::fs::write(path.join("README.md"), "probe\n").expect("commit file");
        git(path, &["add", "README.md"]);
        git(path, &["commit", "-qm", "init"]);
    }
}

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

fn notes(store: &Store, key: &str) -> Vec<(String, bool)> {
    store
        .tile_by_key(key)
        .map(|tile| {
            tile.items
                .iter()
                .filter_map(|item| match item.as_ref() {
                    ChatItem::SystemNote { text, is_error, .. } => {
                        Some((text.to_string(), *is_error))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn wait_repository(
    home: &HomeGuard,
    cx: &mut TestAppContext,
    store: &gpui::Entity<Store>,
    folder: &str,
) {
    home.wait_until(cx, store, "the repository probe answers", |store| {
        store.is_repository_folder(folder)
    });
}

fn setup_repo(
    cx: &mut TestAppContext,
    name: &str,
    commit: bool,
) -> (HomeGuard, PathBuf, gpui::Entity<Store>) {
    let home = HomeGuard::new(name);
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, commit);
    let store = home.attach(cx);
    let folder = workspace.to_string_lossy().to_string();
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    wait_repository(&home, cx, &store, &folder);
    (home, workspace, store)
}

fn setup(cx: &mut TestAppContext, name: &str) -> (HomeGuard, PathBuf, gpui::Entity<Store>) {
    setup_repo(cx, name, true)
}

#[gpui_kit::gpui::test]
fn the_toggle_is_offered_only_where_the_workspace_is_a_repository(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-toggle");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, true);
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        store.focused_tile.clone().expect("a focused draft")
    });

    // no answer yet: the toggle stays hidden
    let view: WorktreeView = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(!view.visible);

    wait_repository(&home, cx, &store, &folder);
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(view.visible, "a repository workspace offers the toggle");

    // a workspace that is not a repository: the same draft's toggle disappears
    let plain = home.home.join("plain");
    std::fs::create_dir_all(&plain).expect("plain folder");
    let plain_folder = plain.to_string_lossy().to_string();
    store.update(cx, |store, cx| {
        store.add_workspace(&plain_folder, cx);
        store.new_chat(cx);
    });
    home.wait_until(cx, &store, "the plain folder's probe answers", |store| {
        store.repository_known(&plain_folder) && !store.is_repository_folder(&plain_folder)
    });
    let plain_key = store.read_with(cx, |store, _| {
        store.focused_tile.clone().expect("a focused draft")
    });
    let view = store.read_with(cx, |store, _| store.worktree_view(&plain_key));
    assert!(!view.visible, "a plain folder offers no worktree");
}

#[gpui_kit::gpui::test]
fn the_first_send_names_the_branch_after_the_prompt(cx: &mut TestAppContext) {
    let (_home, workspace, store) = setup(cx, "worktree-branch");
    let folder = workspace.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
        key
    });

    // the toggle asks for no name: the branch is generated at send time
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(view.enabled);
    assert_eq!(view.branch, "");
    assert!(
        !view.locked,
        "a draft keeps the choice until the first send"
    );

    // a second click before the send turns it off again
    store.update(cx, |store, cx| store.toggle_worktree(&key, cx));
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(!view.enabled);
    assert_eq!(view.branch, "");
    store.update(cx, |store, cx| store.toggle_worktree(&key, cx));

    // the prompt's first line names the branch, at the moment it is sent
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert_eq!(view.branch, "agent/fix-the-login-retry");
    assert!(view.creating, "the first send creates the worktree");
    let _ = folder;
}

#[gpui_kit::gpui::test]
fn the_first_send_creates_the_worktree_before_the_session(cx: &mut TestAppContext) {
    let (_home, workspace, store) = setup(cx, "worktree-send");
    let folder = workspace.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
        store.send_from_tile(&key, cx);
        key
    });

    let (session, input, pending) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the draft");
        (
            tile.session_id.clone(),
            tile.input.clone(),
            tile.worktree.as_ref().map(|worktree| {
                (
                    worktree.creating,
                    worktree.folder.clone(),
                    worktree.branch.clone(),
                )
            }),
        )
    });
    assert!(session.is_none(), "no session before the worktree exists");
    assert_eq!(
        input, "Fix the login retry",
        "the send stays in the composer"
    );
    let (creating, folder_at, branch) = pending.expect("a worktree on the draft");
    assert!(creating);
    assert!(folder_at.is_none());
    assert_eq!(branch, "agent/fix-the-login-retry");
    let system_notes = store.read_with(cx, |store, _| notes(store, &key));
    assert_eq!(system_notes.len(), 1, "{system_notes:?}");
    assert!(!system_notes[0].1, "a creation note is not an error");

    // a second press while creation is in flight starts nothing new
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    let system_notes = store.read_with(cx, |store, _| notes(store, &key));
    assert_eq!(system_notes.len(), 1, "no second creation note");
    let _ = folder;
}

#[gpui_kit::gpui::test]
fn a_created_worktree_becomes_the_chats_workspace(cx: &mut TestAppContext) {
    let (home, workspace, store) = setup(cx, "worktree-created");
    let folder = workspace.to_string_lossy().to_string();
    let worktree_folder = workspace
        .join(".worktrees")
        .join("agent-fix-the-login-retry");
    let expected = worktree_folder.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
        store.send_from_tile(&key, cx);
        key
    });

    // the GUI-owned worker really creates the checkout and its outcome lands
    // on the store's outcome lane
    home.wait_until(cx, &store, "the worktree exists", |store| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .is_some()
    });

    let (tile_folder, creating, installed) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the draft");
        let state = tile.worktree.as_ref().expect("a worktree on the draft");
        (
            state.folder.clone(),
            state.creating,
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == expected),
        )
    });
    assert_eq!(tile_folder.as_deref(), Some(expected.as_str()));
    assert!(!creating);
    assert!(installed, "the worktree is installed as a workspace");

    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(view.enabled, "the chat still shows where it runs");
    assert_eq!(view.branch, "agent/fix-the-login-retry");
    let _ = folder;
}

#[gpui_kit::gpui::test]
fn a_failed_creation_keeps_the_send_in_the_composer(cx: &mut TestAppContext) {
    // a repository with no commit yet: the kit refuses to branch from nothing
    let (home, workspace, store) = setup_repo(cx, "worktree-failed", false);
    let folder = workspace.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
        store.send_from_tile(&key, cx);
        key
    });

    home.wait_until(cx, &store, "the failed creation is reported", |store| {
        notes(store, &key)
            .iter()
            .any(|(text, is_error)| *is_error && text.contains("Could not create the worktree"))
    });

    let (creating, pending_send, input) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the draft");
        let state = tile.worktree.as_ref().expect("a worktree on the draft");
        (state.creating, state.pending_send, tile.input.clone())
    });
    assert!(!creating, "the toggle is usable again");
    assert!(!pending_send, "nothing is parked waiting for a server");
    assert_eq!(input, "Fix the login retry");
    let _ = folder;
}

#[gpui_kit::gpui::test]
fn the_composer_renders_with_the_worktree_toggle(cx: &mut TestAppContext) {
    let (_home, workspace, store) = setup(cx, "worktree-render");
    let folder = workspace.to_string_lossy().to_string();
    store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
    });
    let _ = folder;

    // the real window: the toggle and the branch field live in the composer,
    // so a render that reaches them is the check
    let (_window, cx) =
        cx.add_window_view(|_, cx| warp_agent::ui::window::WarpWindow::new(store.clone(), cx));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));

    // the toggle is its own control on the toggle line, not a child of the
    // MCP button: it shares the plug's row instead of stacking under it
    let row = cx
        .debug_bounds("composer-row")
        .expect("the composer row draws");
    let mcp = cx.debug_bounds("mcp-toggle").expect("the MCP toggle draws");
    let toggle = cx
        .debug_bounds("worktree-toggle")
        .expect("the worktree toggle draws");
    assert!(
        (toggle.center().y - mcp.center().y).abs() <= px(0.5),
        "the worktree toggle sits on the MCP toggle's line: {:?} vs {:?}",
        toggle,
        mcp
    );
    assert!(
        toggle.left() >= mcp.right(),
        "the worktree toggle is beside the plug, never over it: {:?} vs {:?}",
        toggle,
        mcp
    );
    assert!(
        (toggle.size.height - mcp.size.height).abs() <= px(0.5),
        "the two toggles are the same height: {:?} vs {:?}",
        toggle,
        mcp
    );

    // no branch name is shown: it is generated from the prompt at send time
    assert!(
        cx.debug_bounds("worktree-branch").is_none(),
        "the composer asks for no worktree name"
    );
    assert!(
        toggle.top() >= row.top() && toggle.bottom() <= row.bottom(),
        "the worktree toggle stays inside the composer row: {:?} vs {:?}",
        toggle,
        row
    );
}

#[gpui_kit::gpui::test]
fn a_worktree_lists_its_chats_under_its_repository(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-nest");
    init_theme(cx);
    let repo = home.home.join("workspace");
    make_repo(&repo, true);
    let created = warpui_kit_worktree::create(&repo, "agent/one").expect("worktree");
    let worktree = created.path.to_string_lossy().to_string();
    let repo = repo.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&repo, cx));
    home.wait_until(cx, &store, "the repository lists its worktree", |store| {
        store
            .worktrees_of(&repo)
            .iter()
            .any(|entry| entry.folder == worktree)
    });

    store.update(cx, |store, cx| {
        store.add_workspace(&worktree, cx);
        if let Some(item) = store
            .workspaces
            .iter_mut()
            .find(|item| item.folder_path() == worktree)
        {
            item.chats.push(SessionItem {
                id: "worktree-chat".into(),
                title: "A chat in the worktree".into(),
                updated_ms: 1,
                created_ms: 1,
                is_pinned: false,
                is_selected: false,
                is_running: false,
                is_editing: false,
                draft_title: String::new(),
            });
        }
    });

    let (window, cx) =
        cx.add_window_view(|_, cx| warp_agent::ui::window::WarpWindow::new(store.clone(), cx));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    let rows = window.read_with(cx, |window, cx| window.sidebar_rows_for_probe(cx));

    assert!(
        rows.contains(&format!("workspace:{repo}")),
        "the repository keeps its row: {rows:?}"
    );
    assert!(
        !rows.contains(&format!("workspace:{worktree}")),
        "the worktree's own row is hidden: {rows:?}"
    );
    let header = rows
        .iter()
        .position(|row| row == &format!("worktree:{worktree}"))
        .expect("a worktree header");
    let chat = rows
        .iter()
        .position(|row| row == "chat:worktree-chat")
        .expect("the worktree's chat");
    assert!(header < chat, "the header leads its chats: {rows:?}");
    let parent = rows
        .iter()
        .position(|row| row == &format!("workspace:{repo}"))
        .expect("the repository row");
    assert!(
        parent < header,
        "the repository leads its worktrees: {rows:?}"
    );

    // the branch row owns the full list width, so its new-chat `+` sits in
    // the right-hand column with the section label's add button instead of
    // hugging the branch name
    let branch_row = cx
        .debug_bounds("worktree-header")
        .expect("the worktree header draws");
    let add_folder = cx
        .debug_bounds("add-workspace")
        .expect("the Workspaces add button draws");
    let new_chat = cx
        .debug_bounds("worktree-new")
        .expect("the branch's new-chat button draws");
    assert!(
        new_chat.left() > branch_row.center().x,
        "the branch + is in the right column: {new_chat:?} vs {branch_row:?}"
    );
    let branch_name = cx
        .debug_bounds("worktree-branch-name")
        .expect("the branch name draws");
    let chat_title = cx
        .debug_bounds("chat-title")
        .expect("the worktree chat's title draws");
    assert!(
        (branch_name.left() - chat_title.left()).abs() <= px(0.5),
        "the branch name starts on the chat-title line: {branch_name:?} vs {chat_title:?}"
    );
    let tasks_new = cx
        .debug_bounds("tasks-new")
        .expect("the Tasks new-chat button draws");
    assert!(
        (new_chat.right() - add_folder.right()).abs() <= px(0.5),
        "the branch + aligns with the Workspaces +: {new_chat:?} vs {add_folder:?}"
    );
    assert!(
        (tasks_new.right() - add_folder.right()).abs() <= px(0.5),
        "the Tasks + aligns with the Workspaces +: {tasks_new:?} vs {add_folder:?}"
    );
    assert!(
        (tasks_new.size.width - add_folder.size.width).abs() <= px(0.5)
            && (tasks_new.size.height - add_folder.size.height).abs() <= px(0.5),
        "the + buttons share one box: {tasks_new:?} vs {add_folder:?}"
    );
    let _ = home;
}

#[gpui_kit::gpui::test]
fn a_worktree_chat_installs_its_missing_repository(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-parent");
    init_theme(cx);
    let repo = home.home.join("repo");
    make_repo(&repo, true);
    let created = warpui_kit_worktree::create(&repo, "agent/one").expect("worktree");
    let worktree = created.path.to_string_lossy().to_string();
    let repo = repo.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&worktree, cx);
    });
    home.wait_until(
        cx,
        &store,
        "the worktree's probe installs its repository",
        |store| {
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == repo)
        },
    );

    let workspaces: Vec<String> = store.read_with(cx, |store, _| {
        store
            .workspaces
            .iter()
            .map(|workspace| workspace.folder_path().to_string())
            .collect()
    });
    assert!(
        workspaces.contains(&repo),
        "the repository is installed so the chat has a home: {workspaces:?}"
    );
    assert!(workspaces.contains(&worktree));
}

#[gpui_kit::gpui::test]
fn a_worktree_offers_no_second_worktree(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-no-second");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, true);
    let created = warpui_kit_worktree::create(&workspace, "agent/one").expect("worktree");
    let worktree = created.path.to_string_lossy().to_string();
    let repo = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&repo, cx));
    home.wait_until(cx, &store, "the repository lists its worktree", |store| {
        store
            .worktrees_of(&repo)
            .iter()
            .any(|entry| entry.folder == worktree)
    });

    let key = store.update(cx, |store, cx| {
        store.add_workspace(&worktree, cx);
        store.new_chat(cx);
        store.focused_tile.clone().expect("a focused draft")
    });

    let view: WorktreeView = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(
        !view.visible,
        "a chat already in a worktree gets no worktree toggle"
    );
    store.update(cx, |store, cx| store.toggle_worktree(&key, cx));
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(!view.enabled);
    let _ = home;
}

#[gpui_kit::gpui::test]
fn the_sidebar_new_chat_button_reaches_a_worktree(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-new-chat");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, true);
    let created = warpui_kit_worktree::create(&workspace, "agent/one").expect("worktree");
    let worktree = created.path.to_string_lossy().to_string();
    let repo = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&repo, cx));
    home.wait_until(cx, &store, "the repository lists its worktree", |store| {
        store
            .worktrees_of(&repo)
            .iter()
            .any(|entry| entry.folder == worktree)
    });

    store.update(cx, |store, cx| {
        // nobody opened the checkout: the button opens it and drafts there
        store.new_chat_in_folder(&worktree, cx);
    });

    let (selected, draft_ws, installed) = store.read_with(cx, |store, _| {
        let key = store.focused_tile.clone().expect("a focused draft");
        (
            store.selected_workspace.clone(),
            store
                .tile_by_key(&key)
                .map(|tile| tile.session_id.is_none())
                .unwrap_or(false),
            store
                .workspaces
                .iter()
                .any(|workspace| workspace.folder_path() == worktree),
        )
    });
    assert_eq!(selected.as_deref(), Some(worktree.as_str()));
    assert!(installed, "the checkout becomes a workspace");
    assert!(draft_ws, "the new chat starts as a draft there");
    let _ = home;
}

/// A chat started in a linked worktree (Warp Station's "Chat here") names the
/// repository, that it is a worktree, and its branch in the head; a click
/// copies the worktree's full path.
#[gpui_kit::gpui::test]
fn a_worktree_chat_names_its_repo_and_branch_in_the_head(cx: &mut TestAppContext) {
    let home = HomeGuard::new("worktree-head");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, true);
    let created = warpui_kit_worktree::create(&workspace, "agent/one").expect("worktree");
    let worktree = created.path.to_string_lossy().to_string();
    let store = home.attach(cx);

    store.update(cx, |store, cx| {
        // the door opens the checkout as a workspace before any session exists
        store.new_chat_in_folder(&worktree, cx);
    });
    let key = store.read_with(cx, |store, _| {
        store.focused_tile.clone().expect("a focused draft")
    });
    home.wait_until(cx, &store, "the worktree identity lands", |store| {
        store.tile_worktree_identity(&key).is_some()
    });
    let identity = store
        .read_with(cx, |store, _| store.tile_worktree_identity(&key))
        .expect("the Chat here draft is in a worktree");
    assert_eq!(identity.repo, "workspace");
    assert_eq!(identity.branch, "agent/one");
    assert_eq!(identity.path, worktree);

    let (_window, cx) =
        cx.add_window_view(|_, cx| warp_agent::ui::window::WarpWindow::new(store.clone(), cx));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));

    assert!(
        cx.debug_bounds("tile-workspace").is_some(),
        "the head keeps its second line"
    );
    let line = cx
        .debug_bounds("tile-worktree")
        .expect("the worktree identity draws in the head");
    let repo_box = cx
        .debug_bounds("tile-worktree-repo")
        .expect("the repository name draws");
    let word_box = cx
        .debug_bounds("tile-worktree-word")
        .expect("the worktree word draws");
    let branch_box = cx
        .debug_bounds("tile-worktree-branch")
        .expect("the branch draws");
    assert!(
        repo_box.right() <= word_box.left()
            && word_box.right() <= branch_box.left()
            && line.left() <= repo_box.left()
            && branch_box.right() <= line.right() + px(0.5),
        "the line reads repo › worktree · branch: {line:?} / {repo_box:?} / {word_box:?} / {branch_box:?}"
    );
    assert!(
        branch_box.size.width > px(20.),
        "the branch stays readable ({branch_box:?})"
    );
    assert!(
        cx.debug_bounds("tile-worktree-copied").is_none(),
        "no copied marker before the click"
    );

    cx.simulate_click(line.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert_eq!(
        copied, worktree,
        "the click copies the worktree's full path"
    );
    assert!(
        cx.debug_bounds("tile-worktree-copied").is_some(),
        "the copied state flashes its check"
    );

    // Once the chat has a session, the identity still comes from the
    // session's workspace rather than from the draft's selected folder.
    let session_key = store.update(cx, |store, cx| {
        store.seed_probe_tile(
            &worktree,
            "worktree-session",
            "Worktree chat",
            Vec::new(),
            false,
            cx,
        )
    });
    let session_identity = store
        .read_with(cx, |store, _| store.tile_worktree_identity(&session_key))
        .expect("the session in the worktree keeps its identity");
    assert_eq!(session_identity, identity);
    let _ = home;
}

/// A worktree this app created carries its draft branch before the repository
/// probe answers, so the head has a name to show in that gap too.
#[gpui_kit::gpui::test]
fn a_composer_worktree_names_its_draft_branch_before_the_probe(cx: &mut TestAppContext) {
    let (home, workspace, store) = setup(cx, "worktree-head-draft-branch");
    let repo = workspace.to_string_lossy().to_string();
    let worktree = workspace.join(".worktrees").join("agent-one");
    std::fs::create_dir_all(&worktree).expect("worktree folder");
    let worktree = worktree.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&repo, cx);
        let key = store.seed_probe_tile(
            &worktree,
            "worktree-chat",
            "Worktree chat",
            Vec::new(),
            false,
            cx,
        );
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.worktree = Some(warp_agent::store::WorktreeDraft {
                enabled: true,
                branch: "agent/one".into(),
                folder: Some(worktree.clone()),
                creating: false,
                pending_send: false,
                missing: false,
            });
        }
        key
    });

    let identity = store
        .read_with(cx, |store, _| store.tile_worktree_identity(&key))
        .expect("the draft branch names the worktree before the probe");
    assert_eq!(identity.repo, "workspace");
    assert_eq!(identity.branch, "agent/one");
    assert_eq!(identity.path, worktree);
    let _ = home;
}

#[gpui_kit::gpui::test]
fn a_missing_worktree_blocks_the_send_and_offers_a_restore(cx: &mut TestAppContext) {
    let (home, workspace, store) = setup(cx, "worktree-missing");
    let worktree = workspace
        .join(".worktrees")
        .join("agent-keep-this-chat-going");
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Keep this chat going".into();
        }
        store.toggle_worktree(&key, cx);
        store.send_from_tile(&key, cx);
        key
    });
    let expected = worktree.to_string_lossy().to_string();
    home.wait_until(cx, &store, "the worktree exists", |store| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .as_deref()
            == Some(expected.as_str())
    });

    // the checkout disappears underneath the chat
    std::fs::remove_dir_all(&worktree).expect("delete the checkout");
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Keep this chat going".into();
        }
        store.send_from_tile(&key, cx);
    });

    let (session, input, view, system_notes) = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key(&key).expect("the draft");
        (
            tile.session_id.clone(),
            tile.input.clone(),
            store.worktree_view(&key),
            notes(store, &key),
        )
    });
    assert!(
        session.is_none(),
        "nothing was sent from a missing checkout"
    );
    assert_eq!(input, "Keep this chat going", "the composer keeps the text");
    assert!(view.missing, "the row says the checkout is gone");
    assert!(
        system_notes
            .iter()
            .any(|(text, is_error)| *is_error && text.contains("is gone")),
        "the refusal is explained: {system_notes:?}"
    );

    // the same branch at the same path, through the repair path
    store.update(cx, |store, cx| store.recreate_worktree(&key, cx));
    let notes_while_restoring = store.read_with(cx, |store, _| notes(store, &key));
    assert!(
        notes_while_restoring
            .iter()
            .any(|(text, _)| text.contains("Restoring the worktree")),
        "{notes_while_restoring:?}"
    );
    home.wait_until(cx, &store, "the worktree is attached again", |store| {
        !store.worktree_view(&key).missing
            && store
                .tile_by_key(&key)
                .and_then(|tile| tile.worktree.as_ref())
                .and_then(|worktree| worktree.folder.clone())
                .as_deref()
                == Some(expected.as_str())
    });
    assert!(worktree.is_dir(), "the worker re-attached the checkout");
}

#[gpui_kit::gpui::test]
fn the_guard_clears_when_the_folder_comes_back(cx: &mut TestAppContext) {
    let (home, workspace, store) = setup(cx, "worktree-back");
    let worktree = workspace
        .join(".worktrees")
        .join("agent-fix-the-login-retry");
    let expected = worktree.to_string_lossy().to_string();
    let key = store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "Fix the login retry".into();
        }
        store.toggle_worktree(&key, cx);
        store.send_from_tile(&key, cx);
        key
    });
    home.wait_until(cx, &store, "the worktree exists", |store| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .is_some()
    });
    let folder = store.read_with(cx, |store, _| {
        store
            .tile_by_key(&key)
            .and_then(|tile| tile.worktree.as_ref())
            .and_then(|worktree| worktree.folder.clone())
            .expect("a worktree folder")
    });
    assert_eq!(folder, expected);

    std::fs::remove_dir_all(&folder).expect("delete");
    store.update(cx, |store, cx| {
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "one".into();
        }
        store.send_from_tile(&key, cx);
    });
    assert!(store.read_with(cx, |store, _| store.worktree_view(&key).missing));

    // someone restores the folder by hand: the next send clears the alarm
    std::fs::create_dir_all(&folder).expect("restore");
    store.update(cx, |store, cx| store.send_from_tile(&key, cx));
    let view = store.read_with(cx, |store, _| store.worktree_view(&key));
    assert!(!view.missing, "a present checkout clears the guard");
}

#[gpui_kit::gpui::test]
fn the_composer_offers_restore_for_a_missing_checkout(cx: &mut TestAppContext) {
    let (home, workspace, store) = setup(cx, "worktree-restore-ui");
    // the restore finds the repository by walking up to a `.git`
    let worktree = workspace.join(".worktrees").join("agent-ui");
    std::fs::create_dir_all(&worktree).expect("checkout");
    let worktree = worktree.to_string_lossy().to_string();
    store.update(cx, |store, cx| {
        store.new_chat(cx);
        let key = store.focused_tile.clone().expect("a focused draft");
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.input = "ui".into();
            // a chat that already ran in that checkout
            tile.worktree = Some(warp_agent::store::WorktreeDraft {
                enabled: true,
                branch: "agent/ui".into(),
                folder: Some(worktree.clone()),
                creating: false,
                pending_send: false,
                missing: true,
            });
            tile.session_id = Some("probe-session".into());
        }
    });

    let (_window, cx) =
        cx.add_window_view(|_, cx| warp_agent::ui::window::WarpWindow::new(store.clone(), cx));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    assert!(
        cx.debug_bounds("worktree-restore").is_some(),
        "the missing checkout offers the restore"
    );
    let _ = home;
}
