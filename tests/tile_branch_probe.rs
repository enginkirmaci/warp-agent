//! The tile head names the branch a repository chat runs on.
//!
//! A linked worktree already reads `repo › worktree · branch`; an ordinary
//! workspace in a repository's main checkout now reads `repo · branch` beside
//! the workspace name. The branch comes from the same GUI-owned repository
//! probe and never from a git call on the UI thread.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{TestAppContext, px};
use std::path::Path;
use std::process::Command;
use warp_agent::store::{ChatItem, ChatLayout};
use warp_agent::ui::window::WarpWindow;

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

/// A real repository whose checked-out branch is `branch`.
fn make_repo(path: &Path, branch: &str) {
    std::fs::create_dir_all(path).expect("repository folder");
    git(path, &["init", "-q"]);
    git(path, &["config", "user.email", "probe@example.invalid"]);
    git(path, &["config", "user.name", "Probe"]);
    std::fs::write(path.join("README.md"), "probe\n").expect("commit file");
    git(path, &["add", "README.md"]);
    git(path, &["commit", "-qm", "init"]);
    git(path, &["branch", "-M", branch]);
}

fn init_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
}

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn seed_session(
    cx: &mut TestAppContext,
    store: &gpui::Entity<warp_agent::store::Store>,
    folder: &str,
    session: &str,
    running: bool,
) -> String {
    store.update(cx, |store, cx| {
        store.settings.chat_layout = ChatLayout::Grid;
        store.sidebar_visible = false;
        store.seed_probe_tile(
            folder,
            session,
            "Branch chat",
            vec![ChatItem::UserMessage {
                key: 0,
                text: "Which branch am I on?".into(),
                created_ms: 1,
                attachments: Vec::new(),
            }],
            running,
            cx,
        )
    })
}

#[gpui_kit::gpui::test]
fn a_main_checkout_chat_names_its_repo_and_branch(cx: &mut TestAppContext) {
    let home = HomeGuard::new("tile-branch-main");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, "trunk");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    let key = seed_session(cx, &store, &folder, "branch-chat", false);
    home.wait_until(cx, &store, "the branch lands in the head", |store| {
        store.tile_workspace_branch(&key).as_deref() == Some("trunk")
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    let line = cx
        .debug_bounds("tile-workspace")
        .expect("the head's second line draws");
    let name = cx
        .debug_bounds("tile-workspace-name")
        .expect("the repository name draws");
    let sep = cx
        .debug_bounds("tile-workspace-sep")
        .expect("the branch separator draws");
    let branch = cx
        .debug_bounds("tile-workspace-branch")
        .expect("the checked-out branch draws");
    assert!(
        name.right() <= sep.left() && sep.right() <= branch.left(),
        "the line reads repo · branch: {name:?} / {sep:?} / {branch:?}"
    );
    assert!(
        branch.size.width > px(20.),
        "the branch name stays readable ({branch:?})"
    );
    assert!(
        line.left() <= name.left() && branch.right() <= line.right() + px(0.5),
        "the name and branch stay inside the workspace line ({line:?} / {branch:?})"
    );
    assert!(
        cx.debug_bounds("tile-worktree").is_none(),
        "a main-checkout chat does not draw the worktree identity line"
    );
}

#[gpui_kit::gpui::test]
fn a_draft_in_a_repository_previews_the_main_branch(cx: &mut TestAppContext) {
    let home = HomeGuard::new("tile-branch-draft");
    init_theme(cx);
    let workspace = home.home.join("workspace");
    make_repo(&workspace, "release");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.new_chat(cx);
        store.focused_tile.clone().expect("a focused draft")
    });
    home.wait_until(cx, &store, "the draft's branch lands", |store| {
        store.tile_workspace_branch(&key).as_deref() == Some("release")
    });
}

#[gpui_kit::gpui::test]
fn a_plain_workspace_and_a_worktree_do_not_take_the_branch_line(cx: &mut TestAppContext) {
    let home = HomeGuard::new("tile-branch-exclusions");
    init_theme(cx);
    let plain = home.home.join("plain");
    std::fs::create_dir_all(&plain).expect("plain folder");
    let plain_folder = plain.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| store.add_workspace(&plain_folder, cx));
    let plain_key = seed_session(cx, &store, &plain_folder, "plain-chat", false);
    home.wait_until(cx, &store, "the plain probe answers", |store| {
        store.repository_known(&plain_folder) && !store.is_repository_folder(&plain_folder)
    });
    assert_eq!(
        store.read_with(cx, |store, _| store.tile_workspace_branch(&plain_key)),
        None,
        "a plain folder has no branch beside its name"
    );

    // A repository's linked worktree keeps the dedicated worktree line; the
    // plain branch line must not also appear for it.
    let workspace = home.home.join("repo");
    make_repo(&workspace, "trunk");
    let worktree = warpui_kit_worktree::create(&workspace, "agent/one").expect("worktree");
    let worktree = worktree.path.to_string_lossy().to_string();
    store.update(cx, |store, cx| {
        store.add_workspace(&workspace.to_string_lossy(), cx);
        store.new_chat_in_folder(&worktree, cx);
    });
    let worktree_key = store.read_with(cx, |store, _| {
        store.focused_tile.clone().expect("a draft in the worktree")
    });
    home.wait_until(cx, &store, "the worktree identity lands", |store| {
        store.tile_worktree_identity(&worktree_key).is_some()
    });
    let (identity, branch) = store.read_with(cx, |store, _| {
        (
            store.tile_worktree_identity(&worktree_key),
            store.tile_workspace_branch(&worktree_key),
        )
    });
    assert_eq!(identity.expect("the worktree identity").branch, "agent/one");
    assert_eq!(
        branch, None,
        "the worktree's own branch is not repeated by the plain branch line"
    );
}
