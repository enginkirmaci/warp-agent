//! The transcript's two message bubbles draw on one centred column: the answer
//! takes the whole measure, the prompt the 84% the design gives it, neither is
//! a shrink-wrapped sliver, and the markdown fills the bubble's padded content
//! box instead of the editor's own centered column. The probe renders the real
//! window and reads its laid-out bounds.

use gpui::{TestAppContext, VisualTestContext, px};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, SessionItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// A scratch home so `Store::new` neither reads nor writes the developer's
/// `~/.warp/agent`.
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

#[gpui_kit::gpui::test]
fn user_and_assistant_bubbles_share_their_measure(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("bubble-layout");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let store = cx.update(Store::for_probe);
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Make the prompt bubble match the answer bubble.".into(),
            created_ms: 0,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Both bubbles now share one measure, and the markdown fills \
                   the bubble's padded content box instead of the editor's \
                   centered column."
                .into(),
            meta_label: "probe".into(),
            created_ms: 0,
        },
    ];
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
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        // the real window renders a seeded tile only once it is the open chat
        store.focus_tile(&key, cx);
        key
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let user = cx
        .debug_bounds("bubble-user")
        .expect("the user bubble draws");
    let assistant = cx
        .debug_bounds("bubble-assistant")
        .expect("the assistant bubble draws");
    // The two voices share one measure. What tells them apart is the edge each
    // hugs, not a width: the answer sat 236 px wider than the prompt for no
    // content reason, only because the wider box read as the more important
    // one. A conversation reads as two sides answering each other.
    assert_near(
        assistant.size.width.as_f32(),
        user.size.width.as_f32(),
        "the answer is the prompt's measure",
    );
    // The tile's own transcript width: the two airs are inside the padding.
    let transcript = cx.debug_bounds("transcript").expect("the transcript draws");
    let measure = transcript.size.width.as_f32() - 40.0;
    assert_near(
        user.size.width.as_f32(),
        measure * 0.70,
        "the prompt is 70% of the tile's measure",
    );
    assert_near(
        assistant.size.width.as_f32(),
        measure * 0.70,
        "the answer is the same 70% of the tile's measure as the prompt",
    );
    // Side-anchored **inside the one column**: the answer hugs its left edge,
    // the prompt its right. The column is what both take, so the prompt no
    // longer reaches the tile's own right edge — that would be the second
    // measure this change removed.
    let column = cx
        .debug_bounds("row-column")
        .expect("the row's column draws");
    assert_near(
        (user.right() - column.left()).as_f32(),
        column.size.width.as_f32(),
        "the prompt closes at the column's right edge",
    );
    assert_near(
        (assistant.left() - column.left()).as_f32(),
        0.0,
        "the answer starts at the column's left edge",
    );
    assert_near(
        (column.left() - transcript.left()).as_f32(),
        20.0,
        "the column is the tile's own left air",
    );
    assert!(
        user.size.width > px(300.),
        "the prompt bubble is not a shrink-wrapped sliver, got {}px",
        user.size.width
    );

    // Both markdown surfaces start at the bubble's 16px horizontal padding
    // (concept 1's 14/16 bubble): the editor's own 2em side margin and
    // readable-column centering are gone.
    let user_text = cx.debug_bounds("text-user").expect("the user text draws");
    let assistant_text = cx
        .debug_bounds("text-assistant")
        .expect("the assistant text draws");
    assert_near(
        (user_text.left() - user.left()).as_f32(),
        16.0,
        "the prompt's text starts at the bubble padding",
    );
    assert_near(
        (assistant_text.left() - assistant.left()).as_f32(),
        16.0,
        "the answer's text starts at the bubble padding",
    );
    assert_near(
        user_text.size.width.as_f32(),
        user.size.width.as_f32() - 32.0,
        "the prompt's text fills the padded box",
    );
    assert_near(
        assistant_text.size.width.as_f32(),
        assistant.size.width.as_f32() - 32.0,
        "the answer's text fills the padded box",
    );
}

/// A subagent's reply is a different voice: it works for the parent chat, it
/// does not answer the person.
///
/// All three fills are steps of one ramp — the prompt takes `raised`, a reply
/// to the person `panel`, a subagent's reply the recessed `well` — so the
/// three read as a hierarchy rather than as three unrelated colours. The
/// recessed step needs its border: without one it reads as a hole in a dark
/// palette and as nothing at all in a light one.
#[gpui_kit::gpui::test]
fn a_subagents_reply_takes_the_recessed_fill(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("bubble-subagent-fill");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let store = cx.update(Store::for_probe);
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Fan this out.".into(),
            created_ms: 0,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Two children are working on it.".into(),
            meta_label: "probe".into(),
            created_ms: 0,
        },
    ];
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        // The subagent's own chat, marked the way a live event marks it.
        store.seed_probe_subagent("probe-child", "probe-chat");
        let key = store.seed_probe_tile(
            &folder,
            "probe-child",
            "Child run",
            items.clone(),
            false,
            cx,
        );
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // The mark rides the selector, and it is the *subagent* one: a subagent's
    // reply must not be mistaken for the person's own.
    assert!(
        cx.debug_bounds("bubble-subagent").is_some(),
        "a subagent's reply draws under its own mark",
    );
    assert!(
        cx.debug_bounds("bubble-assistant").is_none(),
        "and not under the person's",
    );

    // Its fill is the recessed step, and that is a different step from the
    // panel a person's reply takes — the whole point of the change. The bubble
    // publishes which step it drew with, because gpui's test context reads
    // painted boxes and not styles: without this the selector alone passed
    // with the wrong colour.
    assert!(
        cx.debug_bounds("fill-subagent").is_some(),
        "a subagent's reply draws with the recessed step",
    );
    assert!(
        cx.debug_bounds("fill-assistant").is_none(),
        "not with the panel a person's reply takes",
    );
    assert_ne!(
        warp_agent::theme::well(),
        warp_agent::theme::panel(),
        "the recessed step is a step of its own",
    );

    // The geometry is untouched: a subagent's words read in the same column.
    let column = cx
        .debug_bounds("row-column")
        .expect("the row's column draws");
    let bubble = cx.debug_bounds("bubble-subagent").expect("the reply draws");
    assert_near(
        bubble.size.width.as_f32(),
        column.size.width.as_f32(),
        "a subagent's reply takes the one column every row takes",
    );
}

/// The other side of the same switch: a person's own reply keeps the panel.
///
/// A test of its own because a tile view is cached against its tile's revision
/// entity, and `add_window_view` borrows the test context for the window's
/// lifetime — a second window needs a second context.
#[gpui_kit::gpui::test]
fn a_persons_reply_keeps_the_panel_fill(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("bubble-person-fill");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let store = cx.update(Store::for_probe);
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "A question.".into(),
            created_ms: 0,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "An answer.".into(),
            meta_label: "probe".into(),
            created_ms: 0,
        },
    ];
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let key = store.seed_probe_tile(&folder, "probe-person", "Chat", items, false, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    assert!(
        cx.debug_bounds("fill-assistant").is_some(),
        "a person's reply draws with the panel",
    );
    assert!(
        cx.debug_bounds("fill-subagent").is_none(),
        "and never with a subagent's recessed step",
    );
}
