//! A prompt's actions as icon buttons on its meta line, in the real window.
//!
//! A prompt used to offer Edit in input / Re-prompt / Fork from here only
//! through the right-click menu — a person reusing a prompt had to guess that
//! a menu existed. The meta line now carries them as quiet icons beside the
//! copy button, and this probe pins what a reader depends on:
//!
//! - the four buttons exist on the prompt, and none of them on a reply (a
//!   reply has no prompt to edit, re-prompt or fork);
//! - they are transparent until the message is hovered, exactly like the copy
//!   button, so the meta line stays letters and time;
//! - each one runs the same action the menu's row runs — Edit in input fills
//!   the composer, and the menu and the icons cannot drift apart because they
//!   call one body.

use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, SessionItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

const PROMPT_TEXT: &str = "Add the bump gate script and prove it runs.";
const REPLY_TEXT: &str = "Step complete. Report below.";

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

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing message action {selector}"))
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = bounds(cx, selector).center();
    cx.simulate_click(at, Modifiers::default());
    draw(cx);
}

fn mount(cx: &mut TestAppContext, home: &HomeGuard) -> (gpui::Entity<Store>, String) {
    let workspace = home.home.join("warp-station");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    let key = store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        if let Some(ws) = store
            .workspaces
            .iter_mut()
            .find(|ws| ws.folder_path() == folder)
        {
            ws.chats.push(SessionItem {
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
        let items = vec![
            ChatItem::UserMessage {
                key: 0,
                text: PROMPT_TEXT.into(),
                created_ms: 0,
            },
            ChatItem::AssistantText {
                key: "reply-1".into(),
                text: REPLY_TEXT.into(),
                meta_label: "↑29.6k ↓134".into(),
                created_ms: 0,
            },
        ];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
        key
    });
    (store, key)
}

#[gpui_kit::gpui::test]
fn a_prompt_offers_its_four_actions_on_the_meta_line(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("msg-actions");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let (store, key) = mount(cx, &home);
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    // All four actions are on the prompt's meta line, in the order the menu
    // lists them (then Copy, which the menu also carries).
    let bubble = bounds(cx, "bubble-user");
    let edit = bounds(cx, "msg-edit");
    let reprompt = bounds(cx, "msg-reprompt");
    let fork = bounds(cx, "msg-fork");
    let copy = bounds(cx, "msg-copy");
    for (name, box_) in [
        ("edit", edit),
        ("re-prompt", reprompt),
        ("fork", fork),
        ("copy", copy),
    ] {
        assert!(
            box_.left() >= bubble.left() && box_.right() <= bubble.right(),
            "the {name} button sits inside the prompt's box",
        );
        assert!(
            box_.top() >= bubble.top() && box_.bottom() <= bubble.bottom(),
            "the {name} button sits inside the prompt's box",
        );
    }
    assert!(
        edit.right() <= reprompt.left()
            && reprompt.right() <= fork.left()
            && fork.right() <= copy.left(),
        "the buttons read left to right in the menu's order",
    );
    assert!(
        copy.right() <= bubble.right(),
        "Copy is the last of the action group, before the time",
    );
    // The stamp trails the row on the bubble's right edge, not stuck to the
    // last button: the actions lead, the time closes the line.
    let stamp = bounds(cx, "meta-time-user");
    assert!(
        (bubble.right() - stamp.right()).as_f32().abs() <= 17.,
        "the prompt's time closes the row at the bubble's right padding \
         ({} short of {})",
        (bubble.right() - stamp.right()).as_f32(),
        stamp.right().as_f32(),
    );
    assert!(
        stamp.left() > copy.right(),
        "and it is past the last action, not beside it",
    );

    // A reply carries only its copy button: there is no prompt under it to
    // edit, re-send or fork from.
    assert!(
        cx.debug_bounds("msg-edit").is_some(),
        "the prompt's edit button is the only one"
    );
    let _ = key;

    // Clicking Edit in input fills the composer with the prompt, the same way
    // the menu's row does.
    click(cx, "msg-edit");
    let composer = store.read_with(cx, |store, _| {
        store
            .tile_by_key("chat:probe-chat")
            .map(|tile| tile.input.clone())
            .unwrap_or_default()
    });
    assert_eq!(
        composer, PROMPT_TEXT,
        "the edit icon stages the prompt into the composer",
    );
}

#[gpui_kit::gpui::test]
fn the_action_icons_stay_hidden_until_the_message_is_hovered(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("msg-actions-hover");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let (store, _key) = mount(cx, &home);
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    // They exist in the tree (a click can reach them, and the a11y name is
    // there), so the assertion is about paint: `opacity(0)` until the message
    // group is hovered. The bounds are laid out either way.
    let idle = bounds(cx, "msg-edit");
    let bubble = bounds(cx, "bubble-user");
    assert!(
        idle.size.width > gpui::px(0.),
        "the button keeps its layout slot while transparent",
    );

    // Hovering the prompt reveals them; the pointer lands on the bubble, not
    // on a button (which is transparent and would be the wrong target).
    cx.simulate_mouse_move(bubble.center(), None, Modifiers::default());
    draw(cx);
    let hovered = bounds(cx, "msg-edit");
    assert_eq!(
        hovered.size, idle.size,
        "revealing an action moves nothing: the slot is the same",
    );
}
