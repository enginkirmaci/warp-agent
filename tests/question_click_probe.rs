//! The question card's options answer a real mouse press.
//!
//! A person reported that the options in a `question` card could not be
//! clicked: the form drew, the radio rows looked pressable, and nothing
//! happened. The handler is on the row and the store's toggle is correct, so
//! the probe drives the drawn row the way a mouse does and reads the selection
//! back out of the store.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{
    ChatItem, QuestionEntry, QuestionItem, QuestionOptionItem, SessionItem, Store,
};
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
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(selector)
}

fn option(label: &str) -> QuestionOptionItem {
    QuestionOptionItem {
        label: label.into(),
        description: String::new(),
        is_selected: false,
    }
}

/// The form the person's screenshot showed: two questions, four single-choice
/// options each, and a custom-answer field under them.
fn form(session_id: &str) -> ChatItem {
    ChatItem::Question(QuestionItem {
        id: "ask-1".into(),
        session_id: session_id.into(),
        questions: vec![
            QuestionEntry {
                field_id: "kind".into(),
                question: "What kind of question form do you need?".into(),
                header: String::new(),
                multiple: false,
                options: vec![
                    option("Survey / questionnaire template"),
                    option("Exam / quiz question paper format"),
                    option("Question submission form"),
                    option("Interactive HTML web form"),
                ],
                custom_text: String::new(),
                locked: false,
            },
            QuestionEntry {
                field_id: "delivery".into(),
                question: "How should I deliver it?".into(),
                header: String::new(),
                multiple: false,
                options: vec![
                    option("Word document (.docx)"),
                    option("Markdown (.md)"),
                    option("Both .docx and .md"),
                    option("PDF"),
                ],
                custom_text: String::new(),
                locked: false,
            },
        ],
        resolution: None,
    })
}

fn selected(store: &gpui::Entity<Store>, cx: &mut VisualTestContext, qi: usize) -> Vec<bool> {
    store.read_with(cx, |store, _| {
        let tile = store.tile_by_key("chat:probe-chat").expect("the tile");
        let Some(ChatItem::Question(q)) = tile
            .items
            .iter()
            .find(|item| matches!(item.as_ref(), ChatItem::Question(_)))
            .map(std::sync::Arc::as_ref)
        else {
            panic!("the question is in the transcript");
        };
        q.questions[qi]
            .options
            .iter()
            .map(|o| o.is_selected)
            .collect()
    })
}

#[gpui_kit::gpui::test]
fn a_question_option_answers_a_mouse_press(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("question-click");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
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
                text: "give me sample question form".into(),
                created_ms: 1,
            },
            form("probe-chat"),
        ];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // The card is drawn and its rows are there.
    assert!(
        bounds(cx, "question-card").is_some(),
        "the question card draws",
    );
    assert!(
        bounds(cx, "question-option-0-0").is_some(),
        "the first question's first option draws",
    );
    assert_eq!(
        selected(&store, cx, 0),
        vec![false, false, false, false],
        "nothing is picked yet",
    );

    // A real press on the drawn row.
    let row = bounds(cx, "question-option-0-0").expect("the row draws");
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    draw(cx);

    assert_eq!(
        selected(&store, cx, 0),
        vec![true, false, false, false],
        "pressing an option selects it",
    );
}

/// The custom-answer field answers a press and takes the caret.
///
/// The wrapper carries the role and the kit's field owns the focus; a press on
/// the drawn box has to reach the field, or the one way out of a multiple-
/// choice question is dead.
#[gpui_kit::gpui::test]
fn the_custom_answer_field_takes_the_caret(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("question-custom-focus");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let items = vec![form("probe-chat")];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
    });
    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    let field = bounds(cx, "question-field-0").expect("the custom-answer field draws");
    assert!(
        field.size.width.as_f32() > 100.,
        "the field is drawn at a usable width ({})",
        field.size.width,
    );
    // Each field now carries its own id, so the box this press means is the
    // first question's and nothing else.
    let boxed = bounds(cx, "field-ask-1#0").expect("the first box draws");
    cx.simulate_click(boxed.center(), gpui::Modifiers::default());
    draw(cx);
    let field_handle = {
        let tile = window
            .read_with(cx, |window: &WarpWindow, _| {
                window.tile_view_for_probe("chat:probe-chat")
            })
            .expect("the chat mounts");
        tile.read_with(cx, |tile, cx| {
            tile.question_field_focus_for_probe("ask-1", 0, cx)
        })
        .expect("the field exists")
    };
    assert!(
        cx.update(|window, _| field_handle.is_focused(window)),
        "the press gives the caret to the field it landed on",
    );

    // Typing goes into *something*: if the press did not reach the field, the
    // text lands nowhere and the store still holds an empty custom answer.
    cx.simulate_keystrokes("howdy");
    draw(cx);
    // What the *field* holds, read from its own `InputState`: the store and
    // the field can disagree, and which one is empty says whether the press or
    // the subscription is at fault.
    let typed = store.read_with(cx, |store, _| {
        let tile = store.tile_by_key("chat:probe-chat").expect("the tile");
        let Some(ChatItem::Question(q)) = tile
            .items
            .iter()
            .find(|item| matches!(item.as_ref(), ChatItem::Question(_)))
            .map(std::sync::Arc::as_ref)
        else {
            panic!("the question is in the transcript");
        };
        q.questions[0].custom_text.clone()
    });
    let in_field = {
        let tile = window
            .read_with(cx, |window: &WarpWindow, _| {
                window.tile_view_for_probe("chat:probe-chat")
            })
            .expect("the chat mounts");
        let state = tile
            .read_with(cx, |tile, cx| {
                tile.question_field_state_for_probe("ask-1", 0, cx)
            })
            .expect("the field exists");
        state.read_with(cx, |state, _| state.value().to_string())
    };
    assert_eq!(
        in_field, "howdy",
        "the field holds what was typed into it, not only the store",
    );
    assert_eq!(
        typed, "howdy",
        "a press on the custom-answer field takes the caret",
    );
    let _ = window;
    let _ = cx;
}
