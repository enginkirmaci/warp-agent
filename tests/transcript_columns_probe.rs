//! The transcript's two columns, in the real window.
//!
//! The answer is the reading surface, so it takes the wider share (86%) on the
//! left; the prompt is what was asked, the narrower one (70%) on the right.
//! Every row that is not a message (a tool run, its `details` fold, a
//! `thinking` fold) sits in the answer's column: the same left edge and the
//! same measure. That is the rule a reader scans down.
//!
//! Two regressions are pinned here. A tool row once ran flush to the tile's
//! edge while the bubbles floated in, so the transcript read as a full-width
//! toolbox with two boxes hovering over it. And the shares were once inverted —
//! the reply got 62% while the prompt got 70% — which spends a wide tile on
//! the question instead of on the answer.

use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, SessionItem, Store, ToolDetails, ToolItem};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// The share of the tile's measure each voice takes, as `ui::tile` sets it.
/// One share for both: the two voices read apart by the edge each hugs, not by
/// a width, so the answer is no longer the wider box.
const PROMPT_SHARE: f32 = 0.70;
const ANSWER_SHARE: f32 = 0.70;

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
        (actual - expected).abs() <= 1.0,
        "{what}: expected {expected}px, got {actual}px"
    );
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing transcript surface {selector}"))
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = bounds(cx, selector).center();
    cx.simulate_click(at, Modifiers::default());
    draw(cx);
}

/// A chat with a prompt, a running tool run, a reply and a `thinking` fold
/// under the reply, mounted and drawn.
fn mount<'a>(cx: &'a mut TestAppContext, home: &HomeGuard) -> &'a mut VisualTestContext {
    let workspace = home.home.join("warp-station");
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
                text: "Add the bump gate script and prove it runs.".into(),
                created_ms: 0,
            },
            ChatItem::Tool(ToolItem::probe_completed(
                "tool-1",
                "bash",
                "cargo test --locked --all-targets",
                ToolDetails {
                    input: "cargo test --locked --all-targets".into(),
                    output: "test result: ok".into(),
                    error: String::new(),
                },
            )),
            ChatItem::AssistantText {
                key: "reply-1".into(),
                text: "Step complete. Report below.".into(),
                meta_label: "↑29.6k ↓134".into(),
                created_ms: 0,
            },
            ChatItem::Reasoning {
                key: "reasoning-1".into(),
                text: "The gate should run the suite before the commit lands.".into(),
            },
        ];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
    });

    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    cx
}

#[gpui_kit::gpui::test]
fn a_tool_row_sits_in_the_answers_column(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("transcript-columns-tool");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let cx = mount(cx, &home);

    let transcript = bounds(cx, "transcript");
    let measure = transcript.size.width.as_f32() - 40.0;
    let answer = bounds(cx, "bubble-assistant");
    let prompt = bounds(cx, "bubble-user");
    let title = bounds(cx, "tool-title");
    // The two voices keep their shares.
    assert_near(
        prompt.size.width.as_f32(),
        measure * PROMPT_SHARE,
        "the prompt is 70% of the measure",
    );
    assert_near(
        answer.size.width.as_f32(),
        measure * ANSWER_SHARE,
        "the answer is the same 70% of the measure as the prompt",
    );

    // The tool row lives inside the answer's column: its own chip and gap
    // push the title in, so the check is containment, not an exact edge. What
    // a flush row would do — and did — is start on the tile's own edge, a
    // whole `measure * (1 - ANSWER_SHARE)` to the left of this.
    let answer_edge = (answer.left() - transcript.left()).as_f32();
    let tool_edge = (title.left() - transcript.left()).as_f32();
    assert!(
        tool_edge >= answer_edge,
        "the tool row does not start left of the answer's column ({tool_edge} < {answer_edge})",
    );
    // `tool-title` is the row's second child: the tool's own chip and the
    // row's gap come first, so the title starts inside the column by their
    // width rather than on its edge.
    assert!(
        tool_edge < answer_edge + 80.0,
        "the tool row sits in the answer's column, not adrift in it ({tool_edge} vs {answer_edge})",
    );
    // And it *ends* in it. The row used to be `w_full`, so a tool line ran
    // 352 px past the reply it belongs to — the same left column, twice as
    // wide, which read as two unrelated measures. The detail row keeps the
    // reply's measure now, and the chip before it is the only thing between
    // the column's edge and the title.
    let column = bounds(cx, "row-column");
    let column_right = (column.right() - transcript.left()).as_f32();
    let title_right = (title.right() - transcript.left()).as_f32();
    assert!(
        title_right <= column_right,
        "the tool row ends inside the column, not past it ({title_right} > {column_right})",
    );
    assert_near(
        column.size.width.as_f32(),
        measure * ANSWER_SHARE,
        "the row's column is the answer's share and the prompt's",
    );
}

#[gpui_kit::gpui::test]
fn the_details_and_thinking_folds_keep_the_same_column(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("transcript-columns-folds");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let cx = mount(cx, &home);

    let transcript = bounds(cx, "transcript");
    let answer = bounds(cx, "bubble-assistant");
    let answer_edge = (answer.left() - transcript.left()).as_f32();

    // A tool's `details` fold, opened: its header and its body stay in the
    // answer's column. A fold's own padding sits inside that column, so the
    // check is containment with a tight upper bound.
    click(cx, "fold-tool-details");
    let details = bounds(cx, "text-tool-details");
    let details_edge = (details.left() - transcript.left()).as_f32();
    assert!(
        details_edge >= answer_edge,
        "the details body does not start left of the answer's column \
         ({details_edge} < {answer_edge})",
    );
    assert!(
        details_edge < answer_edge + 24.0,
        "the details body sits in the answer's column ({details_edge} vs {answer_edge})",
    );

    // A reply's `thinking` fold, opened: same column, header and body.
    click(cx, "fold-reasoning");
    let reasoning_fold = bounds(cx, "fold-reasoning");
    let fold_edge = (reasoning_fold.left() - transcript.left()).as_f32();
    assert!(
        fold_edge >= answer_edge && fold_edge < answer_edge + 24.0,
        "the reasoning header sits in the answer's column ({fold_edge} vs {answer_edge})",
    );
    let reasoning = bounds(cx, "text-reasoning");
    let reasoning_edge = (reasoning.left() - transcript.left()).as_f32();
    assert!(
        reasoning_edge >= answer_edge && reasoning_edge < answer_edge + 24.0,
        "the reasoning body sits in the answer's column ({reasoning_edge} vs {answer_edge})",
    );
}

/// The prompt is not a detail row.
///
/// Narrowing the detail rows to the reply's column was right — a `bash` line
/// that ran 352 px past the answer it belongs to read as a second, wider
/// measure. But the column was wrapped around *every* row, so a person's own
/// prompt stopped closing at the tile's right air and sat against a column
/// that ends 30 % short of it. What was asked is not a detail about the reply;
/// it comes from the person, on the person's side of the tile.
#[gpui_kit::gpui::test]
fn the_prompt_keeps_the_tiles_right_edge(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("transcript-columns-prompt");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let cx = mount(cx, &home);

    let transcript = bounds(cx, "transcript");
    let measure = transcript.size.width.as_f32() - 40.0;
    let answer = bounds(cx, "bubble-assistant");
    let prompt = bounds(cx, "bubble-user");
    let title = bounds(cx, "tool-title");

    // The voices keep their own shares and their own edges: the answer at the
    // tile's left air, the prompt at its right.
    assert_near(
        prompt.size.width.as_f32(),
        measure * PROMPT_SHARE,
        "the prompt keeps its share",
    );
    assert_near(
        (prompt.right() - transcript.left()).as_f32(),
        transcript.size.width.as_f32() - 20.0,
        "the prompt closes at the tile's own right air",
    );
    assert_near(
        (answer.left() - transcript.left()).as_f32(),
        20.0,
        "the answer starts at the tile's own left air",
    );

    // And the detail row is the one that takes the column: its column ends
    // short of the tile, which is right for a `bash` line and wrong for a
    // prompt.
    let column = bounds(cx, "row-column");
    assert_near(
        column.size.width.as_f32(),
        measure * ANSWER_SHARE,
        "the detail rows' column is the reply's share",
    );
    let title_right = (title.right() - transcript.left()).as_f32();
    assert!(
        title_right <= (column.right() - transcript.left()).as_f32(),
        "a tool line stays inside the column ({title_right})",
    );
    // The proof that the two are different edges: the prompt reaches past the
    // column, and it is meant to.
    assert!(
        prompt.right() > column.right(),
        "the prompt is not boxed into the detail column ({} vs {})",
        prompt.right(),
        column.right(),
    );
}
