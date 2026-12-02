//! A chat whose tile is closed but whose permission/question card is still
//! parked is still waiting on a person. The sidebar's *Needs attention* count,
//! the row's shield glyph and the `NeedsYou` filter all read
//! `Store::session_waiting`, so it must answer for a parked card exactly as it
//! does for a card drawn in an open tile — and a note with no tile to land in
//! must survive as a banner instead of vanishing.
//!
//! The count is recomputed here exactly as `sidebar_scope_counts` computes it
//! (each sidebar chat row through `session_waiting`), because the chip's own
//! total is private to the window; the a11y dump of the chip is read as a
//! diagnostic where the headless platform builds a tree at all.

use gpui::TestAppContext;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{
    ChatItem, PermissionItem, QuestionEntry, QuestionItem, SessionItem, Store,
};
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
            std::env::temp_dir().join(format!("warp-agent-parked-{name}-{}", std::process::id()));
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

/// The sidebar's *Needs attention* count: the same walk
/// `sidebar_scope_counts` makes — every chat row of every workspace, asked
/// `session_waiting` — so a change here is the chip's number moving.
fn needs_attention_count(store: &gpui::Entity<Store>, cx: &gpui::VisualTestContext) -> usize {
    store.read_with(cx, |store, _| {
        store
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.chats.iter())
            .filter(|chat| store.session_waiting(&chat.id))
            .count()
    })
}

/// One pending permission, shaped like the harness's ask.
fn permission(id: &str, session_id: &str) -> ChatItem {
    ChatItem::Permission(PermissionItem {
        id: id.into(),
        session_id: session_id.into(),
        kind: "bash".into(),
        detail: "rm -rf build".into(),
        is_v2: true,
        diff: None,
        answer: None,
        was_auto_answered: false,
        auto_countdown: None,
    })
}

/// One pending `question` ask: the card is drawn and the turn stays blocked
/// until somebody answers or dismisses it.
fn question(id: &str, session_id: &str) -> ChatItem {
    ChatItem::Question(QuestionItem {
        id: id.into(),
        session_id: session_id.into(),
        questions: vec![QuestionEntry {
            field_id: "scope".into(),
            question: "Which scope?".into(),
            header: "Scope".into(),
            multiple: false,
            options: Vec::new(),
            custom_text: String::new(),
            locked: false,
        }],
        resolution: None,
    })
}

/// Adds the workspace and its one chat row — what `sidebar_scope_counts`
/// walks — then opens the chat's tile with `items`.
fn seed_chat(
    store: &mut Store,
    folder: &str,
    session_id: &str,
    items: Vec<ChatItem>,
    cx: &mut gpui::Context<Store>,
) -> String {
    store.add_workspace(folder, cx);
    let key = store.seed_probe_tile(folder, session_id, "Parked chat", items, false, cx);
    if let Some(workspace) = store.workspace_by_path_mut(folder) {
        // the workspace's session list is what the run rows derive from
        workspace.state.sessions.push(session_id.into());
        workspace.chats.push(SessionItem {
            id: session_id.into(),
            title: "Parked chat".into(),
            updated_ms: 1,
            created_ms: 1,
            is_pinned: false,
            is_selected: false,
            is_running: false,
            is_editing: false,
            draft_title: String::new(),
        });
        workspace.set_expanded(true);
    }
    key
}

#[gpui::test]
fn a_parked_permission_keeps_a_closed_chat_on_needs_attention(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("closed-permission");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            let key = seed_chat(
                store,
                &folder,
                "parked-chat",
                vec![permission("perm-parked", "parked-chat")],
                cx,
            );
            // the asking run is blocked: it is a running chat, which is what
            // gives it a run row for the rail and the title bar to read
            store.seed_probe_run("parked-chat", "parked-chat", "Build");
            key
        })
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);

    // 1. a pending card in an open tile: the chat waits and the count says one
    assert!(
        store.read_with(cx, |store, _| store.session_waiting("parked-chat")),
        "an open tile with a pending permission is waiting"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        1,
        "the Needs attention chip counts the waiting chat once"
    );

    // 2. closing the tile re-parks the card, and the chat still needs a person
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| store.close_tile(&key, cx));
    });
    draw(cx);
    assert!(
        store.read_with(cx, |store, _| store
            .open_tiles
            .iter()
            .all(|tile| tile.session_id.as_deref() != Some("parked-chat"))),
        "the chat's tile is closed"
    );
    assert!(
        store.read_with(cx, |store, _| store.session_waiting("parked-chat")),
        "a closed chat with a parked permission card still needs a person"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        1,
        "the count keeps the closed chat's parked card"
    );
    // the rail already knew: its dot reads the run rows, which derive from the
    // same pending-ask scan
    assert!(
        store.read_with(cx, |store, _| store.has_attention_needed()),
        "the rail's attention dot stays lit for the parked card"
    );

    // 3. answering settles the parked card: the chat stops waiting
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| {
            store.respond_permission("perm-parked", "once", false, cx);
        });
    });
    draw(cx);
    assert!(
        !store.read_with(cx, |store, _| store.session_waiting("parked-chat")),
        "answering the parked permission clears the waiting signal"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        0,
        "the count drains once nothing is pending"
    );
    let _ = window;
}

#[gpui::test]
fn a_parked_question_counts_the_same_as_a_permission(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("closed-question");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    let key = cx.update(|cx| {
        store.update(cx, |store, cx| {
            seed_chat(
                store,
                &folder,
                "asking-chat",
                vec![question("question-parked", "asking-chat")],
                cx,
            )
        })
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    assert!(
        store.read_with(cx, |store, _| store.session_waiting("asking-chat")),
        "an open question card is an ask"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        1,
        "the count includes the open question"
    );

    // the bug's other half: a question parked by closing the chat
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| store.close_tile(&key, cx));
    });
    draw(cx);
    assert!(
        store.read_with(cx, |store, _| store.session_waiting("asking-chat")),
        "a parked question is still an ask"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        1,
        "the count keeps the parked question"
    );

    // the harness settles a parked ask through the reply event, which resolves
    // the parked copy as well as a drawn one (a tile-only scan would leave the
    // closed chat waiting forever)
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| {
            store.on_net_event(
                warp_agent::store::UiEvent::QuestionReplied {
                    request_id: "question-parked".into(),
                    summary: "answered".into(),
                    result: Ok(()),
                },
                cx,
            );
        });
    });
    draw(cx);
    assert!(
        !store.read_with(cx, |store, _| store.session_waiting("asking-chat")),
        "a resolved question clears the waiting signal, parked or drawn"
    );
    assert_eq!(
        needs_attention_count(&store, cx),
        0,
        "the count drains once the question is settled"
    );
}

#[gpui::test]
fn a_note_with_no_tile_becomes_a_banner_that_is_taken_once(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("banner");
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
        store.update(cx, |store, cx| store.add_workspace(&folder, cx));
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    assert!(
        store.read_with(cx, |store, _| store.open_tiles.is_empty()),
        "the store has no tile to land a note in"
    );

    // a launch-time error has nowhere to go: it must not be dropped. The
    // window is the note's consumer — it takes the parked banner on its next
    // frame — so the assertion reads the surface the person sees, not the
    // store field the window already emptied.
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| {
            store.announce("Folder does not exist: /nope", true, cx);
        });
    });
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, _| window.window_banner_for_probe()),
        Some(("Folder does not exist: /nope".to_string(), true)),
        "the note reaches the window as an error banner"
    );
    // …and it is held for reading, not shown once and forgotten
    draw(cx);
    assert!(
        window
            .read_with(cx, |window, _| window.window_banner_for_probe())
            .is_some(),
        "the strip survives a repaint"
    );

    // with a tile, the note still lands in the transcript and leaves no banner
    // behind. The strip from before is dismissed first: it is held for reading
    // until a person closes it, so it would otherwise still be there.
    window.update(cx, |window, cx| window.dismiss_window_banner_for_probe(cx));
    draw(cx);
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| {
            store.seed_probe_tile(&folder, "note-chat", "Note chat", Vec::new(), false, cx);
            store.announce("A tile note", false, cx);
        });
    });
    draw(cx);
    assert_eq!(
        window.read_with(cx, |window, _| window.window_banner_for_probe()),
        None,
        "a note that reached a tile leaves no banner behind"
    );
    assert!(
        store.read_with(cx, |store, _| {
            store.open_tiles.iter().any(|tile| {
                tile.items.iter().any(|item| {
                    matches!(
                        item.as_ref(),
                        ChatItem::SystemNote {
                            text,
                            is_error: false,
                            ..
                        } if text == "A tile note"
                    )
                })
            })
        }),
        "the targeted note is drawn in the tile"
    );
}
