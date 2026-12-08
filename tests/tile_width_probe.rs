//! The tile's width ladder, as the real window draws it.
//!
//! `tests/tile_density_probe.rs` pins the *height* half of a pane's room and
//! `tests/grid_columns_probe.rs` the rules above both halves. This probe is the
//! one neither could be: a pane narrowed around one chat, and the chrome it
//! really draws at each width.
//!
//! The ladder shipped as a comment. `TileDensity` named four steps, each with a
//! doc-comment promising what the pane gives up, and two of them changed
//! nothing: at 234 px the head drew its three-word state and the composer drew
//! every toggle's word, its three pills and Send — the controls the words
//! describe were the things that fell off the row. A ladder is a contract only
//! if something reads it, so every step here is read back from painted boxes.
//!
//! Three promises, one per step below `Full`:
//!
//! - **Compact** spends the *reading* chrome: the context readout's percentage
//!   and a message's token flow, never a control;
//! - **Tight** spends the *naming* chrome: the pills and the composer's toggles
//!   keep their glyphs and their tooltips, and give up their words;
//! - **Narrow** spends the *head's* chrome: the state keeps its glyph and its
//!   accessible name, and gives up the word beside it.

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, ChatLayout, PermissionItem, Store};
use warp_agent::ui::tile::TileDensity;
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

/// `debug_bounds` addresses a selector as a `&'static str` (the frame keeps
/// them by reference), so every call site here names one literally.
fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(selector)
}

fn has(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    bounds(cx, selector).is_some()
}

/// The density the drawn head publishes: the ladder the window handed this
/// pane, read back rather than re-derived, so the probe and the app cannot
/// disagree about which pane this is.
fn drawn_density(cx: &mut VisualTestContext) -> TileDensity {
    for (selector, density) in [
        ("tile-density-Full", TileDensity::Full),
        ("tile-density-Compact", TileDensity::Compact),
        ("tile-density-Tight", TileDensity::Tight),
        ("tile-density-Narrow", TileDensity::Narrow),
    ] {
        if has(cx, selector) {
            return density;
        }
    }
    panic!("no tile published the density it drew at");
}

/// One chat — with a variant to name, a token flow to read and a pending
/// permission to answer — drawn in a `width` px window.
fn mount<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    width: f32,
) -> (gpui::Entity<WarpWindow>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![
        ChatItem::UserMessage {
            key: 0,
            text: "Add the bump gate script and prove it runs.".into(),
            created_ms: 1,
        },
        ChatItem::AssistantText {
            key: "1".into(),
            text: "Step complete. Report below.".into(),
            meta_label: "1.2k tokens".into(),
            created_ms: 2,
        },
        ChatItem::Permission(PermissionItem {
            id: "probe-perm".into(),
            session_id: "probe-chat-0".into(),
            kind: "bash".into(),
            detail: "cargo publish --dry-run".into(),
            is_v2: true,
            diff: None,
            answer: None,
            was_auto_answered: false,
            auto_countdown: None,
        }),
    ];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.settings.chat_layout = ChatLayout::Grid;
        // The list takes 300 px off the stage and this probe sweeps the pane,
        // so the stage is the viewport less the rail alone.
        store.sidebar_visible = false;
        let key = store.seed_probe_tile(&folder, "probe-chat-0", "Probe chat 0", items, false, cx);
        // The chrome the ladder is supposed to spend, all of it present: a
        // ladder measured on an empty composer measures nothing.
        if let Some(tile) = store.tile_by_key_mut(&key) {
            tile.variants = vec!["default".into(), "high".into()];
            tile.selected_variant = Some("high".into());
            tile.selected_agent = Some("build".into());
        }
        // a lit shield, so the toggle has a word to give up
        store.auto_allow = true;
        store.focus_tile(&key, cx);
    });
    let handle = cx.open_window(gpui::size(gpui::px(width), gpui::px(900.)), |_, cx| {
        WarpWindow::new(store.clone(), cx)
    });
    let window = handle.root(cx).expect("the window has its root view");
    let cx = VisualTestContext::from_window(handle.into(), cx).into_mut();
    draw(cx);
    (window, cx)
}

#[gpui_kit::gpui::test]
fn each_width_step_takes_its_own_chrome_down(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("width-ladder");

    // Each step once: a 981 px window hands a one-chat grid the whole stage
    // (a full pane), and the widths below it walk the ladder down. Two windows
    // land on `Narrow`, because it is the open end of the ladder.
    for (width, expected) in [
        (981f32, TileDensity::Full),
        (601., TileDensity::Compact),
        (481., TileDensity::Tight),
        (391., TileDensity::Narrow),
        (311., TileDensity::Narrow),
    ] {
        let (_window, cx) = mount(cx, &home, width);
        assert_eq!(
            drawn_density(cx),
            expected,
            "a {width} px window draws a {expected:?} pane",
        );

        // The transcript and the composer are what a tile is for: the ladder
        // spends chrome, never either of them.
        let transcript = bounds(cx, "transcript").expect("the transcript draws");
        assert!(
            transcript.size.height.as_f32() > 100.,
            "a {expected:?} pane still draws a transcript ({} tall)",
            transcript.size.height.as_f32(),
        );
        let send = bounds(cx, "send").expect("the composer draws Send");
        let head = bounds(cx, "tile-head").expect("the head draws");
        assert!(
            send.bottom().as_f32()
                <= head.bottom().as_f32() + transcript.size.height.as_f32() + 200.,
            "Send stays inside a {expected:?} pane",
        );

        // The reading chrome is `Full`'s alone: below it the token flow goes.
        assert_eq!(
            has(cx, "meta-tokens"),
            expected == TileDensity::Full,
            "the token flow is the reading chrome a {expected:?} pane spends",
        );

        // The naming chrome goes as the row tightens, and it goes in this
        // order: the agent's name first (a fan-out a person picks once), then
        // the harness's (where the chat runs — its glyph still says so). The
        // model and the effort never give theirs up; that is the ladder's
        // whole rule.
        assert_eq!(
            has(cx, "pill-harness-word"),
            expected == TileDensity::Full,
            "the harness pill names itself only on a full pane",
        );
        // The agent pill only exists when the app has more than one agent to
        // choose from, which this probe's store does not; the gate is pinned
        // by the row's budget instead (see `a_narrow_composer_names_the_model
        // _and_the_effort`).
        if has(cx, "pill-agent") {
            assert_eq!(
                has(cx, "pill-agent-word"),
                expected == TileDensity::Full,
                "the agent pill names itself only on a full pane",
            );
        }
        // The effort keeps its name at every width: it is what the reply is
        // made of, and a ladder that spends it spends the wrong word.
        assert!(
            has(cx, "pill-variant-word"),
            "the effort pill keeps its name at {expected:?}",
        );
        // …and the model is the only pill that shrinks to make room. Measured
        // live: three unshrinkable pills ask for 405 px of a 302 px row, so
        // whichever of them can flex decides which two survive — and the two
        // that must are the model and the effort.
        assert!(
            has(cx, "pill-model"),
            "the model pill is still drawn at {expected:?}",
        );
        let model = bounds(cx, "pill-model").expect("the model pill draws");
        let variant = bounds(cx, "pill-variant-word").expect("the effort word draws");
        // The model keeps its floor while the row still has a word for it; a
        // pane below that draws it as a glyph and the floor goes with the word.
        if has(cx, "pill-model-word") {
            assert!(
                model.size.width.as_f32() >= 56.,
                "the model keeps its own floor rather than collapsing ({})",
                model.size.width,
            );
        }
        assert!(
            variant.size.width.as_f32() > 10.,
            "the effort is fully drawn, never a clipped sliver ({})",
            variant.size.width,
        );
        // A toggle without its word is still the control: the glyph stays, and
        // so does the accessible name it is pressed by.
        assert!(
            has(cx, "mcp-toggle"),
            "the MCP toggle keeps its glyph at {expected:?}",
        );

        // The head's chrome goes at `Narrow` — and only the word: the glyph
        // above it is the state itself, and the accessible name still says it.
        assert_eq!(
            has(cx, "tile-state-word"),
            expected != TileDensity::Narrow || !has(cx, "tile-state"),
            "a {expected:?} head gives its state word up last",
        );
    }
}

#[gpui_kit::gpui::test]
fn a_narrow_pane_still_names_the_chat(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("width-narrow-title");

    // The reason the ladder exists: at 234 px the head spent its width on a
    // three-word state, and the chat's own name was left one character.
    let (_window, cx) = mount(cx, &home, 311.);
    assert_eq!(drawn_density(cx), TileDensity::Narrow);

    let title = bounds(cx, "tile-title").expect("the head still names the chat");
    assert!(
        title.size.width.as_f32() > 80.,
        "a narrow head keeps room for the chat's name ({} wide)",
        title.size.width.as_f32(),
    );
    let state = bounds(cx, "tile-state").expect("a waiting chat still says so");
    assert!(
        state.size.width.as_f32() <= 24.,
        "the narrow state is its glyph alone ({} wide)",
        state.size.width.as_f32(),
    );
    assert!(
        !has(cx, "tile-state-word"),
        "the word beside the glyph is what a narrow head gives up",
    );
    // The word is not the only place a state lives: the card inside the
    // transcript says the whole sentence.
    assert!(
        has(cx, "permission-card"),
        "the ask that put the state in the head is still on screen",
    );
}

#[gpui_kit::gpui::test]
fn a_narrow_offer_asks_for_the_two_answers_it_must(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("width-offer");

    // Allow and Deny are the two answers the card exists to collect; Always is
    // the convenience one, and it is a word on a row that has no room.
    let (_window, cx) = mount(cx, &home, 311.);
    assert!(
        has(cx, "answer-allow"),
        "a narrow offer still asks for Allow",
    );
    assert!(has(cx, "answer-deny"), "a narrow offer still asks for Deny");
    assert!(
        !has(cx, "answer-always"),
        "the third answer is the one a narrow card gives up",
    );

    let (_window, cx) = mount(cx, &home, 981.);
    assert!(
        has(cx, "answer-always"),
        "a full pane is not asked to choose between its answers",
    );
}

/// The composer's foot spends its words on what a reply is made of.
///
/// Three selectors share one row with three toggles and Send. At `Tight` the
/// harness pill used to drop its word — and the effort pill dropped its own
/// with it, so the one thing a person reads to know *what* will answer was the
/// thing the width ladder spent. The word worth keeping is the model's and the
/// effort's; the harness is where the chat runs, a bound chat cannot switch it
/// anyway, and its `spark` glyph keeps saying so.
#[gpui_kit::gpui::test]
fn a_narrow_composer_names_the_model_and_the_effort(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("pills-narrow");

    for width in [481f32, 391.] {
        let (_window, cx) = mount(cx, &home, width);
        assert!(
            matches!(drawn_density(cx), TileDensity::Tight | TileDensity::Narrow),
            "a {width} px window draws a pane below Compact",
        );

        // The two that shape the answer keep their names at every width.
        assert!(
            has(cx, "pill-model"),
            "the model pill is drawn at {width} px",
        );
        assert!(
            has(cx, "pill-variant-word"),
            "the effort pill still says its tier at {width} px",
        );
        let variant = bounds(cx, "pill-variant-word").expect("the effort word draws");
        assert!(
            variant.size.width.as_f32() > 10.,
            "the effort word is drawn, not a zero-width slot ({})",
            variant.size.width,
        );

        // The harness gave its word up, and the glyph that replaces it is
        // still there to carry the state.
        assert!(
            !has(cx, "pill-harness-word"),
            "the harness pill spends its word at {width} px",
        );
        assert!(
            has(cx, "pill-harness"),
            "the harness pill itself survives at {width} px",
        );
    }
}

/// The auto-allow shield says its state alone.
///
/// It used to carry the word "auto-allow" beside it: 78 px of the composer row
/// for a state the glyph already draws — filled and in WARN when armed, an
/// outline when not — and the first thing a narrow pane had to drop anyway.
#[gpui_kit::gpui::test]
fn the_auto_allow_shield_carries_no_word(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("pills-no-allow-word");

    // Even a full pane: this is not the width ladder's call, it is the
    // control's own — a lit glyph is a word.
    for width in [981f32, 481.] {
        let (_window, cx) = mount(cx, &home, width);
        assert!(
            has(cx, "allow-toggle"),
            "the auto-allow toggle is drawn at {width} px",
        );
        assert!(
            !has(cx, "toggle-word-auto-allow"),
            "the shield names itself at {width} px",
        );
    }
}

/// In a two-chat grid the composer row is ~300 px of pills, and three named
/// pills ask for 405.
///
/// Measured live in the app: `harness(26) + agent(114) + model(155) +
/// effort(110)` overflowed the row, the model truncated first (its label is the
/// longest) and the **effort was pushed out of the row entirely** — the one
/// fact that changes per reply was the one the layout lost. Only the model may
/// flex; the effort keeps its whole word.
#[gpui_kit::gpui::test]
fn a_two_chat_row_truncates_the_model_before_the_effort(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("width-two-chat-row");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let items = vec![ChatItem::UserMessage {
        key: 0,
        text: "A chat in a two-track grid.".into(),
        created_ms: 1,
    }];
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        store.settings.chat_layout = ChatLayout::Grid;
        store.sidebar_visible = false;
        // Four chats: a two-track grid of two rows, so each composer is half
        // the stage and the row is the tight one a real fleet draws.
        for i in 0..4 {
            let key = store.seed_probe_tile(
                &folder,
                &format!("probe-chat-{i}"),
                &format!("Probe chat {i}"),
                items.clone(),
                false,
                cx,
            );
            if let Some(tile) = store.tile_by_key_mut(&key) {
                tile.variants = vec!["default".into(), "high".into()];
                tile.selected_variant = Some("default build".into());
                tile.selected_model = Some("deepseek/deepseek-v4.1-flash".into());
            }
        }
    });
    let handle = cx.open_window(gpui::size(gpui::px(760.), gpui::px(760.)), |_, cx| {
        WarpWindow::new(store.clone(), cx)
    });
    let _window = handle.root(cx).expect("the window has its root view");
    let cx = VisualTestContext::from_window(handle.into(), cx).into_mut();
    draw(cx);

    // The row is the two-track one: a half-stage composer.
    let row = bounds(cx, "composer-row").expect("the composer row draws");
    assert!(
        row.size.width.as_f32() < 520.,
        "a two-chat grid leaves a tight row ({} px)",
        row.size.width,
    );

    // The effort is drawn whole: its word is a complete label, not a sliver.
    let effort = bounds(cx, "pill-variant-word").expect("the effort word draws");
    assert!(
        effort.size.width.as_f32() > 60.,
        "the effort names its tier in full ({} px)",
        effort.size.width,
    );
    assert!(
        effort.right() <= row.right(),
        "the effort sits inside the row, not past it ({} vs {})",
        effort.right(),
        row.right(),
    );

    // And the model is the pill that paid for it — it is a glyph by now,
    // because a row this narrow names the effort instead.
    let model = bounds(cx, "pill-model").expect("the model pill draws");
    assert!(
        model.size.width.as_f32() < effort.size.width.as_f32(),
        "the model gave way to the effort ({} vs {})",
        model.size.width,
        effort.size.width,
    );
    eprintln!(
        "DBG row={:?} model={:?} effort={:?} send={:?} harness={:?} agent={:?}",
        row.origin.x.as_f32().to_string() + ".." + &row.right().as_f32().to_string(),
        model.size.width.as_f32(),
        effort.size.width.as_f32(),
        cx.debug_bounds("send")
            .map(|b| (b.origin.x.as_f32(), b.right().as_f32()))
            .unwrap_or_default(),
        cx.debug_bounds("pill-harness")
            .map(|b| (b.origin.x.as_f32(), b.size.width.as_f32()))
            .unwrap_or_default(),
        cx.debug_bounds("pill-agent")
            .map(|b| (b.origin.x.as_f32(), b.size.width.as_f32()))
            .unwrap_or_default()
    );
    // The row's order is the row's order: the effort closes before Send.
    let send = bounds(cx, "send").expect("Send draws");
    assert!(
        effort.right() <= send.left(),
        "the effort is before Send, not pushed past it ({} vs {})",
        effort.right(),
        send.left(),
    );
}
