//! One chat tile in the grid: transcript, composer and stream state for a
//! single session — the ChatTile view port.

use crate::harness::{HarnessId, TaskStatus, ToolStatus};
use crate::oc::CommandInfo;
use crate::store::{
    ChatItem, DEFAULT_MODEL_ENTRY, QuestionEntry, Store, ToolItem, WorktreeIdentity, at_token_start,
};
use crate::theme;
use crate::ui::{BtnKind, menu_row, popover_card};
use warpui_kit_picker::{
    DismissFn, FilteredPicker, OverlayAnchor, PanelChrome, PickerBody, PickerData, PickerIcons,
    PickerItem, PickerRow, PickerSpec, PickerTarget, Selection, TriggerScale, model_name,
    model_provider,
};

/// The tile head, one row of the shell's rhythm: concept 1's 52 px head, so
/// the title and its state word sit on the same line whatever the tile's
/// width.
const TILE_HEAD_HEIGHT: f32 = 52.;
/// How much of the tile's own width a message may take. The measure is no
/// longer a fixed 600 column: a transcript fills the tile it sits in, and the
/// two voices read apart by their share and their edge rather than by a narrow
/// centred strip.
///
/// The two voices share **one** measure. The prompt sits on the right and the
/// answer on the left, and that edge is what tells them apart — not a width.
///
/// The answer used to take 0.86 against the prompt's 0.70, on the reasoning
/// that the reply is the reading surface. Measured, that made a 1272 px box
/// under a 1035 px one in a 1519 px tile: two left-aligned columns where the
/// wider box was not wider for any content reason, only louder. A chat reads
/// as a conversation when the two sides are balanced, and the reply is already
/// the one that stretches down the screen.
const PROMPT_FRACTION: f32 = 0.70;
const ANSWER_FRACTION: f32 = PROMPT_FRACTION;
/// Space below one transcript row. The flex column this replaced supplied it
/// with `gap_2p5`; a list lays rows out flush, so each row carries its own.
const TRANSCRIPT_GAP: f32 = 10.;
const PILL_HEIGHT: f32 = 28.;
const SEND_SIZE: f32 = 40.;
/// The tile's own air, from concept 1: the transcript is 16/20, the composer
/// 10/20/16, and the head keeps the same 20 at each edge.
const TILE_PAD_X: f32 = 20.;
const TRANSCRIPT_PAD_Y: f32 = 16.;
/// The copied-flash key of the head's worktree line.
const WORKTREE_COPY_KEY: &str = "worktree-path";
/// A message bubble's radius and padding, on the family's card step. The
/// prompt is the narrower box on the right, the answer the wider one on the
/// left: the prompt is what was asked, the answer what was said.
const BUBBLE_RADIUS: f32 = 8.;
const BUBBLE_PAD_X: f32 = 16.;
const BUBBLE_PAD_Y: f32 = 14.;
/// The card inside a tile (approval, question): the family's card step.
const OFFER_RADIUS: f32 = 8.;
/// The thinking beat, concept 1's `.dots`: 6 px dots, a 5 px gap, a 1.2 s
/// cycle, each dot `.15s` behind the one before, lifting 3 px at its peak.
///
/// The icon is drawn as an svg box, and `icon-dot.svg`'s circle is 14 of its
/// 24 viewBox units: a 10 px box is the 6 px dot the concept draws. Sizing the
/// box at 6 would paint a 3.5 px dot.
const DOTS_SIZE: f32 = 10.;
const DOTS_GAP: f32 = 5.;
/// The row's own height: the lift needs room above the dots, or the tail row
/// clips it.
const DOTS_BOX: f32 = 14.;
const DOTS_RISE: f32 = 3.;
const DOTS_CYCLE: std::time::Duration = std::time::Duration::from_millis(1200);
/// `.15s` over a 1.2 s cycle.
const DOTS_LAG: f32 = 0.125;
/// How many run rows the `Tasks & agents` flyout draws before it says how many
/// more there are. A wide fan-out must not turn the card into a scroll wall.
const FLYOUT_AGENT_CAP: usize = 12;

/// How much of a pane's chrome fits **its width**. The window sets it: panes
/// are cached views, and a paint-time measure could not re-render them.
///
/// The steps exist so a narrow window narrows a tile instead of taking a
/// column away from it — the grid keeps its tracks at every width, and the
/// pane gives up words before it gives up a track.
///
/// Width alone does not say whether a pane still has room for its transcript:
/// the grid's rows split the stage's height, so twenty-four chats leave a pane
/// 380 wide and 172 tall — a full-width composer that fits the width and not
/// the height. [`TileRoom`] is the other half of that answer.
///
/// Each step is a promise the renderers keep, and every one of them is read
/// through the helpers below rather than compared inline, so a probe can ask
/// the ladder what a pane will draw instead of re-deriving it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TileDensity {
    #[default]
    Full,
    /// Under 560: the context readout keeps its percentage and the used
    /// tokens but drops the window limit; the message meta line drops the
    /// token flow and keeps the time; the harness pill keeps only its spark.
    Compact,
    /// Under 440: the agent pill keeps only its glyph, the composer's toggles
    /// stop naming themselves, and the harness is a glyph alone. The model
    /// and the effort are what a reply is made of, so they keep their words.
    Tight,
    /// Under 350: the head's state word gives way to its glyph alone, the
    /// model pill gives way to its glyph alone (the effort still names its
    /// tier), and an offer stops offering *Always* — Allow and Deny are the
    /// two answers a person owes it, and the third is the one a narrow card
    /// cannot pay for.
    Narrow,
}

impl TileDensity {
    pub const COMPACT_WIDTH: f32 = 560.;
    pub const TIGHT_WIDTH: f32 = 440.;
    pub const NARROW_WIDTH: f32 = 350.;

    /// Every threshold, widest first, so a probe can sweep them without the
    /// ladder living in two places.
    pub const STEPS: [(f32, TileDensity); 3] = [
        (Self::COMPACT_WIDTH, TileDensity::Compact),
        (Self::TIGHT_WIDTH, TileDensity::Tight),
        (Self::NARROW_WIDTH, TileDensity::Narrow),
    ];

    /// `scale` is the text size against the base ladder: larger text needs the
    /// same room in fewer words.
    pub fn for_width(width: f32, scale: f32) -> Self {
        if width < Self::NARROW_WIDTH * scale {
            Self::Narrow
        } else if width < Self::TIGHT_WIDTH * scale {
            Self::Tight
        } else if width < Self::COMPACT_WIDTH * scale {
            Self::Compact
        } else {
            Self::Full
        }
    }

    /// Whether the composer's toggles say their word. Three of them share one
    /// row with the attach glyph, the pills and Send, and a word is ~60 px:
    /// on a 234 px pane the row cannot hold three words *and* the controls
    /// they describe, so below `Compact` the icons carry the state alone
    /// (a lit shield, a lit plug) and the tooltip keeps the name.
    pub fn toggle_words(self) -> bool {
        matches!(self, TileDensity::Full | TileDensity::Compact)
    }

    /// Whether **the harness** pill names itself.
    ///
    /// It is the only pill this ladder spends. A pane's foot has three
    /// selectors, and they are not equally worth their words: the model and
    /// the effort are what a reply is made of, while the harness is a fact
    /// about where the chat runs — a `spark` glyph and a tooltip still say it,
    /// and a bound chat cannot switch anyway. So the harness gives its word up
    /// first, and the two that shape the answer never do.
    pub fn harness_word(self) -> bool {
        matches!(self, TileDensity::Full)
    }

    /// Whether a composer pill prints its dropdown chevron. Below `Compact`
    /// the row is a budget of controls, not badges: the chevron is the first
    /// thing a model/agent/variant chip gives up so its word (or the Send
    /// button beside it) stays whole.
    pub fn pill_chevron(self) -> bool {
        matches!(self, TileDensity::Full | TileDensity::Compact)
    }

    /// Whether the effort pill keeps its gauge glyph. The word is what says
    /// `high`; the gauge is decoration that loses to it below `Compact`.
    pub fn variant_gauge(self) -> bool {
        matches!(self, TileDensity::Full | TileDensity::Compact)
    }

    /// Whether **the model** pill names itself.
    ///
    /// The model and the effort shape every reply, so both keep their words
    /// from `Tight` up — a multi-tile grid is what draws `Tight` panes, and a
    /// model that vanished behind an icon there left a person unable to tell
    /// which model any tile was set to. Only `Narrow` keeps a glyph alone,
    /// and its accessible name and tooltip still say the model.
    pub fn model_word(self) -> bool {
        !matches!(self, TileDensity::Narrow)
    }

    /// The model pill's floor while it carries a word. A `Narrow` pane has no
    /// word to protect; `Tight` is the running multi-tile row where the word
    /// must yield to the effort and the Stop/Send pair.
    pub fn model_floor(self) -> f32 {
        if matches!(self, TileDensity::Tight) {
            36.
        } else {
            56.
        }
    }

    /// Whether the **agent** pill names itself.
    ///
    /// The last name to go and the first to come back, because it is the one
    /// selector a person picks once for a fan-out — not the two facts every
    /// reply is made of. A composer this narrow keeps the model's full name
    /// and the effort's instead, which is what a person came to read.
    pub fn agent_word(self) -> bool {
        matches!(self, TileDensity::Full)
    }

    /// Whether the head draws its state as a word. A head that has to, says
    /// the word; `Narrow` keeps the glyph (the shield, the chat outline) and
    /// the accessible name, which is what a person reads from across the
    /// screen anyway, and gives the title its line back.
    pub fn head_state_word(self) -> bool {
        self != TileDensity::Narrow
    }

    /// Whether an offer (a permission, a question) draws its quieter answer.
    /// *Always* is a convenience; *Allow* and *Deny* are the two answers the
    /// card exists to collect, and a card this narrow has to choose.
    pub fn offer_always(self) -> bool {
        self != TileDensity::Narrow
    }
}

/// How much of a pane's chrome fits **its height**.
///
/// [`TileDensity`] spends width; this spends the other axis. A grid row is a
/// share of the stage's height, so opening more chats makes each pane shorter
/// without making it narrower: twelve chats are 380 wide (Tight) and 172 tall,
/// where a 52 px head, a 116 px composer and a 150 px queue band leave the
/// transcript four pixels and push the send button past the tile's own box.
/// The head, the composer and the queue give way together, so the transcript
/// keeps a screenful at every tile height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TileRoom {
    /// The full head, the full composer, and a queue that may take its share.
    #[default]
    Tall,
    /// Under 240: the head keeps one line (the workspace folds away with it)
    /// and the composer closes up, because neither is the thing being read.
    Short,
    /// Under 150: the head keeps only its name, and the composer is a field
    /// and a send button. A tile this short is a monitor of what runs.
    Thin,
}

impl TileRoom {
    pub const SHORT_HEIGHT: f32 = 240.;
    pub const THIN_HEIGHT: f32 = 150.;

    /// Every threshold, tallest first, so a probe can sweep them without the
    /// ladder living in two places.
    pub const STEPS: [(f32, TileRoom); 2] = [
        (Self::SHORT_HEIGHT, TileRoom::Short),
        (Self::THIN_HEIGHT, TileRoom::Thin),
    ];

    /// `scale` is the text size against the base ladder: larger text needs the
    /// same room in fewer lines, so it steps down sooner.
    pub fn for_height(height: f32, scale: f32) -> Self {
        if height < Self::THIN_HEIGHT * scale {
            Self::Thin
        } else if height < Self::SHORT_HEIGHT * scale {
            Self::Short
        } else {
            Self::Tall
        }
    }

    /// Whether the head draws the workspace under the title. The second line
    /// is what a short pane spends first: it names a folder, not the chat.
    pub fn head_workspace(self) -> bool {
        matches!(self, TileRoom::Tall)
    }

    /// The head's height. The room a pane has is a fact of its box, so the
    /// head yields before the transcript does.
    pub fn head_height(self) -> f32 {
        match self {
            TileRoom::Tall => TILE_HEAD_HEIGHT,
            TileRoom::Short => 34.,
            TileRoom::Thin => 26.,
        }
    }

    /// The composer's share of the tile's foot. `Tall` is concept 1's 10/16
    /// around a 42 px field with a 28 px pill row under it; the shorter rooms
    /// close that air up and drop the field.
    pub fn composer(self) -> (f32, f32, f32, f32) {
        // (pad top, pad bottom, field min height, inner pad y)
        match self {
            TileRoom::Tall => (10., 16., 42., 9.),
            TileRoom::Short => (6., 8., 30., 5.),
            TileRoom::Thin => (4., 6., 24., 3.),
        }
    }

    /// How much of the tile's height the queue strip may take when it is open.
    /// It sits between the transcript and the composer, so its cap is a share
    /// of the tile rather than a fixed band: a number that fits a tall tile
    /// swallows a short one — a 172 px tile gave it 150 and had no transcript
    /// left — and a thin one has nothing to give at all.
    pub fn queue_share(self) -> f32 {
        match self {
            TileRoom::Tall => 0.28,
            TileRoom::Short => 0.18,
            TileRoom::Thin => 0.0,
        }
    }
}

/// A model pick from the composer pill: applies through the store/tile.
type ModelPick = Box<dyn Fn(&str, &mut App)>;
use crate::ui::markdown::{HostMenu, render_markdown};
use crate::ui::tooltip::tip;
use gpui::prelude::*;
use gpui::{
    AccessibleAction, Anchor, Animation, AnimationExt as _, App, Bounds, Context, Entity,
    FocusHandle, Focusable, FollowMode, ImageFormat, ListAlignment, ListOffset, ListState,
    MouseButton, Pixels, Render, Role, ScrollHandle, SharedString, Toggled, Window, actions,
    anchored, canvas, deferred, div, img, list, px, relative,
};
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::input::{
    Enter, Escape, InputEvent, InputState, MoveDown, MoveUp, Position, TextareaState,
};
use gpui_kit::component::menu::PopupMenuItem;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use warpui_kit_core::pane_nav::{self, PaneNav};
use warpui_kit_core::{list_nav, motion, shell, text_menu};
use warpui_kit_diff::{DiffScrollHandles, render_code, render_diff_with_scroll, sniff_lang};
use warpui_kit_markdown::LiveEditorState;

// composer-only key overrides, bound in the "Input" context after
// gpui_kit::init so the later binding wins over the editor's own up/down
actions!(warp_agent, [ComposerUp, ComposerDown, ComposerFocusPrev]);

// composer-suggestion keys, bound over a "Composer > Input" context (the
// composer frame sets "Composer"): they win the same-depth tie as later
// registrations and never fire for the app's other inputs, which keep the
// stock editor bindings
actions!(
    warp_agent,
    [
        ComposerSlashUp,
        ComposerSlashDown,
        ComposerSlashEnter,
        ComposerSlashEscape
    ]
);

/// How many suggestion rows either menu shows at once; the rest collapse
/// into a "keep typing" hint.
const SLASH_MENU_VISIBLE: usize = 8;

/// Which suggestion menu the composer is showing: server commands for a
/// leading `/`, filename mentions for an active `@token`.
#[derive(Clone, Copy, PartialEq)]
enum SuggestMode {
    Commands,
    Files,
}

#[derive(Clone, Copy)]
enum PickerKind {
    Model,
    Variant,
    Agent,
}

#[derive(Clone)]
enum ContextMenu {
    /// copy image bytes
    CopyImage { png: Arc<Vec<u8>> },
}

/// One cached assistant-message editor: the entity, the text it was last
/// fed, and the selection/height the tile last saw (the tile re-renders only
/// when one of those moves — see `md_editor`).
struct MdEditor {
    fed: SharedString,
    editor: Entity<LiveEditorState>,
    seen: Rc<Cell<(usize, usize, f32)>>,
}

/// One row of the transcript: a single card, or a run of two or more
/// consecutive tool calls folded into one disclosure. The virtualized list
/// renders these by index; `key` is the row's identity, what the splice
/// compares so a streaming append leaves the rows above it untouched.
///
/// A row carries the item's index and id, not the `Arc<ChatItem>`: a row lives
/// across frames, and a held Arc would turn every streaming update's
/// `Arc::make_mut` into a full copy of the text. The payload is read from the
/// store when the row renders, and the id catches an index that moved.
enum Row {
    Item {
        index: usize,
        id: String,
    },
    ToolGroup {
        key: String,
        members: Vec<(usize, String)>,
        open: bool,
    },
    /// The start of a calendar day: a quiet rule under the date, so a long
    /// chat does not repeat "08 Dec" on every row's timestamp.
    DayBoundary {
        key: String,
        /// The day's first stamp, so the label is read here rather than
        /// re-derived from the key.
        stamp: i64,
    },
    /// The thinking beat, as the transcript's own last row: it sits under the
    /// newest message where the reply will land, instead of a footer pinned to
    /// the list's bottom (which a short chat would strand a screen away from
    /// its last message).
    Thinking {
        key: String,
    },
}

impl Row {
    fn key(&self) -> &str {
        match self {
            Row::Item { id, .. } => id,
            Row::ToolGroup { key, .. } => key,
            Row::DayBoundary { key, .. } => key,
            Row::Thinking { key } => key,
        }
    }
}

/// The thinking row's key. It is not an item id, so it can never collide with
/// one, and it is stable across frames so the splice treats it as the tail.
const THINKING_ROW_KEY: &str = "row:thinking";

/// The mark in `expanded` of a tool group the person folded.
fn folded_key(group: &str) -> String {
    format!("folded:{group}")
}

/// Flattens the tile's items into transcript rows: a run of two or more
/// consecutive tool calls becomes one collapsible row, everything else one
/// row each, and a working chat gets the thinking row at the tail.
fn transcript_rows(
    items: &[Arc<ChatItem>],
    expanded: &HashSet<String>,
    thinking: bool,
) -> Vec<Row> {
    let mut rows = Vec::with_capacity(items.len());
    // The day the last boundary opened. A transcript's own timestamps repeat
    // "08 Dec 14:22" on every row of a long chat, so the first message of a
    // new day carries a rule instead and the rows under it can say the time.
    let mut day: Option<String> = None;
    let mut idx = 0;
    while idx < items.len() {
        if matches!(items[idx].as_ref(), ChatItem::Tool(_)) {
            let mut end = idx + 1;
            while end < items.len() && matches!(items[end].as_ref(), ChatItem::Tool(_)) {
                end += 1;
            }
            if end - idx >= 2 {
                let key = format!("toolgroup:{}", items[idx].id());
                // A call whose details are being read becomes a group when the
                // next one arrives; the group opens with it instead of
                // shutting it, until the group itself is folded.
                let reading = || {
                    items[idx..end].iter().any(|item| {
                        let id = item.id();
                        expanded.contains(&format!("{id}:details"))
                            || expanded.contains(&format!("{id}:diff"))
                    })
                };
                rows.push(Row::ToolGroup {
                    open: expanded.contains(&key)
                        || (!expanded.contains(&folded_key(&key)) && reading()),
                    key,
                    members: (idx..end).map(|at| (at, items[at].id())).collect(),
                });
                idx = end;
                continue;
            }
        }
        // A message opens its day; a tool or a note never does, because it
        // carries no stamp of its own and belongs to the message above it.
        let stamp = items[idx].as_ref().created_ms();
        if let Some(this_day) = crate::store::local_day(stamp) {
            if day.as_deref() != Some(this_day.as_str()) && day.is_some() {
                rows.push(Row::DayBoundary {
                    key: format!("day:{this_day}"),
                    stamp,
                });
            }
            day = Some(this_day);
        }
        rows.push(Row::Item {
            index: idx,
            id: items[idx].id(),
        });
        idx += 1;
    }
    if thinking {
        rows.push(Row::Thinking {
            key: THINKING_ROW_KEY.to_string(),
        });
    }
    rows
}

/// The splice that takes `old` to `new`: the range of old rows that changed
/// and how many new rows replace it. `None` when the keys line up, so an
/// unchanged transcript costs a comparison, not a list reset. A streaming
/// append touches only the last row.
fn row_splice(old: &[Row], new: &[Row]) -> Option<(std::ops::Range<usize>, usize)> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix].key() == new[prefix].key() {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix].key() == new[new.len() - 1 - suffix].key()
    {
        suffix += 1;
    }
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    (old_end != prefix || new_end != prefix).then_some((prefix..old_end, new_end - prefix))
}

pub struct TileView {
    pub key: String,
    store: Entity<Store>,
    /// The transcript as a virtualized list: only the rows in view are built
    /// and laid out, so a chat with a thousand messages costs a screenful per
    /// frame instead of the whole transcript.
    list_state: ListState,
    /// The transcript's keyboard focus: arrows scroll it.
    transcript_focus: FocusHandle,
    /// The window's pane order: `←`/`→` and `Tab`/`Shift+Tab` hand the keys to
    /// the pane beside this transcript; the window registers this tile's
    /// handle only while the tile is mounted.
    pane_nav: Rc<PaneNav>,
    /// The rows the list's item count mirrors, built on the last render. A
    /// changed tail is spliced into the list rather than reset, which keeps
    /// the measured heights of everything above it.
    rows: Rc<Vec<Row>>,
    /// `fold_rev` the rows were built with: a fold toggle changes which tools
    /// are rows (and which group is open).
    rows_fold_rev: u64,
    /// Mirror of the list's follow state, refreshed from render and from the
    /// list's scroll events: the jump-to-latest button reads it.
    following: bool,
    /// One pending re-read of the follow state after a scroll: the list
    /// re-engages following inside its layout, after this frame's render.
    follow_check: Option<gpui::Task<()>>,
    /// `font_body` of the last render: a text-size change moves every line,
    /// and the list only invalidates its cached heights on a width change.
    last_font_body: f32,
    /// This pane's chat is a subagent's own. Read once at construction, like
    /// `key`: a session's lineage never changes under a mounted tile.
    is_subagent_chat: bool,
    expanded: HashSet<String>, // fold state by item id
    /// One scroll offset per fold body, keyed like `expanded`. A fold is a
    /// scroller nested inside the transcript list, so it keeps its own offset
    /// and consumes its wheel step until it is at its edge (see
    /// [`warpui_kit_core::scroll`]); sharing one handle would tie two folds
    /// together.
    fold_scrolls: HashMap<String, ScrollHandle>,
    /// One set of diff viewport handles per fold body that draws a patch, keyed
    /// like `expanded`. A fold's diff owns its own vertical viewport and its
    /// own horizontal position, so two folds never scroll together — and it
    /// must outlive the frame, which is what makes the scrolling entry the
    /// right one here.
    diff_scrolls: HashMap<String, DiffScrollHandles>,
    /// Bumped on every fold toggle: `expanded` is unordered, so the cache-key
    /// fingerprint hashes this counter instead of the set.
    fold_rev: u64,
    /// Folds opened at the tile's **full** measure instead of their voice's
    /// share, keyed like `expanded`.
    ///
    /// A patch is the one body that reads worse the narrower it is: a diff line
    /// carries the code, the gutter and the sign in one row, and a card's 86 %
    /// share of a 380 px pane leaves ~300 px for all three. Widening is the
    /// reader's call rather than a rule, because the answer column is what
    /// every other row keeps.
    ///
    /// Lives and dies with the view, like `expanded` beside it: no prune keeps
    /// either, and both are bounded by the number of folds the chat has.
    wide_folds: HashSet<String>,
    /// The cache keys handed to `prune_caches` last time and the content
    /// fingerprint they were built from. A repaint with no content change
    /// (caret, scroll, resize) reuses both instead of building a set of
    /// Strings per frame (audit B7).
    live_keys: HashSet<String>,
    live_fingerprint: Option<u64>,
    picker: Option<PickerKind>,
    /// the composer model dropdown as its own entity: filter typing repaints
    /// only the picker (see FilteredPicker::overlay); created on first open
    model_picker: Option<Entity<FilteredPicker>>,
    menu: Option<TileMenu>,
    /// window-space bounds of the tile root, captured each paint; converts
    /// click positions into tile-local menu coordinates
    origin: std::rc::Rc<std::cell::Cell<(f32, f32, f32, f32)>>,
    /// window-space bounds of the composer pills, captured at prepaint (one
    /// per PickerKind) so a dropdown opens against its own pill instead of
    /// the tile's corner
    pill_bounds: [std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>; 3],
    /// Window-space bounds of the pill that owns the open picker: the card
    /// anchors to this pill in a window-level layer, not to the tile corner.
    picker_trigger: Option<Bounds<Pixels>>,
    /// The `Store::overlay_epoch` this view last synced with.
    seen_overlay_epoch: u64,
    composer: Entity<TextareaState>,
    /// The placeholder the composer currently shows, mirrored for probes and
    /// re-synced in render when the sole-harness rule changes it.
    composer_placeholder: String,
    /// the same textarea state wrapped in a leaf view: a keystroke notifies
    /// TextareaState, and any view that read the entity during its render
    /// re-renders — embedding the kit element straight in TileView made every
    /// keypress re-render the whole transcript. TileView keeps the state
    /// handle for event-time reads (send, history, suggest).
    composer_field: Entity<ComposerField>,
    /// focus flag mirrored from InputEvent::Focus/Blur — reading the live
    /// focus handle in render would re-create the per-keystroke dependency
    composer_focused: bool,
    /// field text as of the last Change event or programmatic set_value
    /// (set_value emits no Change) — replaces render-time value reads
    last_field_text: String,
    question_inputs: HashMap<String, Entity<QuestionField>>,
    /// question input keys of the current transcript — the prune after the
    /// transcript loop drops inputs of resolved/removed questions
    question_keys: HashSet<String>,
    last_composer_text: String,
    /// composer suggestion menu as its own leaf view: it subscribes to the
    /// composer state directly, so the filter re-evaluates per keystroke
    /// (see SuggestMenu below)
    suggest: Entity<SuggestMenu>,
    flyout_open: bool,
    /// Whether the docked `Finished` drawer lists its rows or sits collapsed
    /// to its header. Toggled only by a click on the drawer itself.
    finished_open: bool,
    /// Last frame's `flyout_open`: when the card transitions closed -> open,
    /// its scroll position resets to the top instead of reusing the previous
    /// session's offset.
    flyout_was_open: bool,
    /// Whether the queue strip shows every queued message. Collapsed it is one
    /// line that says how many wait; the strip sits between the transcript and
    /// the composer, so a long queue open by default spends the one part of the
    /// tile a narrow pane cannot spare.
    queue_open: bool,
    /// The flyout's own offset: it hangs over the transcript, so its wheel
    /// must not also move the list under it.
    flyout_scroll: ScrollHandle,
    /// The docked `Finished` drawer's own vertical scroll handle: its full
    /// list of finished tasks and agents scrolls independently of Active.
    finished_scroll: ScrollHandle,
    density: TileDensity,
    /// How much chrome fits the tile's height. The window measures the pane it
    /// gives this view (see [`TileRoom`]).
    room: TileRoom,
    /// Whether the pointer is over this tile. Concept 1 draws the hover edge
    /// as an inset ring rather than a border, because a border on a flush
    /// tile moves its neighbour by a pixel.
    hovered: bool,
    last_spring_seq: u64,
    /// item id whose copy button is flashing its "copied" state right now
    copied_flash: Option<String>,
    /// message text as pointer-stable SharedStrings by item id — the kit's
    /// text view recognizes the same allocation across frames and skips
    /// re-parsing; entries are replaced when a message's text changes
    md_cache: HashMap<String, SharedString>,
    /// the read-only live editor per assistant message, with the text it was
    /// last fed — an unchanged message (the common case) skips set_value,
    /// which would reset the document; entries die with their transcript item
    md_editors: HashMap<String, MdEditor>,
    /// decoded images by item id / attachment key — PNG decode is far too
    /// expensive to repeat on every repaint; evicted with the transcript
    img_cache: HashMap<String, Arc<gpui::RenderImage>>,
}

/// Bidi embedding/override controls (U+202A–U+202E, U+2066–U+2069) reorder
/// glyphs without appearing. gpui's line splitter can underflow on the
/// resulting unordered line (`LineLayout::split_at`), which crashed the tile
/// on a reply containing U+202E. They carry no visible content, so strip them
/// from display text; real RTL text and directional marks stay.
fn strip_bidi_overrides(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(is_bidi_override) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.chars().filter(|c| !is_bidi_override(*c)).collect())
}

fn is_bidi_override(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

impl TileView {
    /// Start the one-second "copied" flash for `key` (a message item id, or
    /// "{item_id}#code{n}" for a fenced code block inside it). Reverts itself
    /// after the second unless a newer click has taken over the slot.
    pub fn flash_copied(&mut self, key: String, cx: &mut Context<Self>) {
        self.copied_flash = Some(key.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1000))
                .await;
            let _ = this.update(cx, |this, cx| this.clear_copied_flash(&key, cx));
        })
        .detach();
    }

    /// Revert the flash only if `key` still owns it (a newer click keeps its flash)
    pub fn clear_copied_flash(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.copied_flash.as_deref() == Some(key) {
            self.copied_flash = None;
            cx.notify();
        }
    }

    /// The body of the fold identified by `key` (the same string `expanded`
    /// and `fold_header` use): one scroll handle per fold, so the nested
    /// scroller takes its own wheel step and only chains out at its edge.
    fn fold_body(&mut self, key: &str) -> gpui::Stateful<gpui::Div> {
        let scroll = self
            .fold_scrolls
            .entry(key.to_string())
            .or_default()
            .clone();
        warpui_kit_core::fold_body(
            gpui::ElementId::NamedInteger("fold".into(), Self::hash(key)),
            &scroll,
        )
    }

    /// The body of the fold identified by `key` when it draws a patch: the
    /// band a folded diff sits in, with a horizontal bar pinned under it.
    ///
    /// The scrolling entry owns the vertical viewport and the horizontal
    /// offsets, which is what keeps a wheel step from being translated into
    /// the transcript's axis by a parent scroller. It has no height of its
    /// own, so the band gives it one: the same `max_h` the plain fold body
    /// uses, so a long patch stays capped inside the transcript.
    ///
    /// The bar is the family's one scrollbar shape (`gpui_kit::base::
    /// Scrollbar`), pinned outside the vertical scroller so it reflects the
    /// offset instead of scrolling with it.
    fn fold_diff_body(
        &mut self,
        key: &str,
        patch: &str,
        path_hint: Option<&str>,
        fonts: theme::FontTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let handles = self.diff_scrolls.entry(key.to_string()).or_default();
        let bar = gpui_kit::base::Scrollbar::horizontal(&handles.unified)
            .id(gpui::ElementId::NamedInteger(
                "fold-diff-bar".into(),
                Self::hash(key),
            ))
            .mode(gpui_kit::base::ScrollbarMode::Always)
            .viewport_from_layout();
        let scroll = handles.clone();
        let body = warpui_kit_core::fold_body(
            gpui::ElementId::NamedInteger("fold-diff".into(), Self::hash(key)),
            &self
                .fold_scrolls
                .entry(key.to_string())
                .or_default()
                .clone(),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(120.))
                .child(render_diff_with_scroll(
                    patch,
                    path_hint,
                    warpui_kit_diff::DiffOptions::default(),
                    &scroll,
                    fonts.font_meta,
                    window,
                    cx,
                )),
        )
        .child(
            div()
                .flex_shrink_0()
                .h(px(16.))
                .px_1()
                .flex()
                .flex_row()
                .child(div().flex_1().min_w_0().relative().child(bar)),
        );
        body.into_any_element()
    }

    /// Message text as a pointer-stable SharedString for the kit's text view,
    /// which recognizes the same allocation across frames and skips re-parsing
    /// an unchanged document. Replaced whenever the store's copy has moved on
    /// (the streaming tail).
    fn md_text(&mut self, item_id: &str, text: &str) -> SharedString {
        let text = strip_bidi_overrides(text);
        if let Some(cached) = self.md_cache.get(item_id)
            && cached.as_ref() == text.as_ref()
        {
            return cached.clone();
        }
        let fresh = SharedString::from(text.into_owned());
        self.md_cache.insert(item_id.to_string(), fresh.clone());
        fresh
    }

    /// The read-only live editor for one assistant message or reasoning
    /// block: created on first render, then fed new text only when the text
    /// actually changed. An existing editor takes the stream through
    /// `apply_streamed`, so a chunk keeps the reader's selection and scroll.
    fn md_editor(
        &mut self,
        item_id: &str,
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<LiveEditorState> {
        if let Some(entry) = self.md_editors.get(item_id) {
            let editor = entry.editor.clone();
            if entry.fed == text {
                return editor;
            }
            editor.update(cx, |editor, cx| {
                editor.apply_streamed(text.clone(), window, cx)
            });
            self.md_editors.insert(
                item_id.to_string(),
                MdEditor {
                    fed: text,
                    editor: editor.clone(),
                    seen: entry.seen.clone(),
                },
            );
            return editor;
        }
        let editor = cx.new(|cx| {
            let mut editor = LiveEditorState::new(window, cx);
            editor.set_read_only(true, cx);
            editor.set_value(text.clone(), window, cx);
            editor
        });
        // the tile is a cached view: it re-renders only when it is notified,
        // and the editor is not a view, so its own notify never invalidates
        // this cached subtree. Two things must be chased explicitly:
        // - the content height the message wrapper sizes itself from, and
        // - the selection, which is painted by the editor but moved by the
        //   mouse: without this the tile only showed a drag's highlight when
        //   some unrelated store event happened to repaint it (the ticker
        //   inside a streaming chat hid it; an idle one did not).
        // Both are compared here so hover moves and identical re-notifies stay
        // free.
        let seen = Rc::new(Cell::new((usize::MAX, usize::MAX, f32::NAN)));
        {
            let seen = seen.clone();
            cx.observe(&editor, move |_, editor, cx| {
                let editor = editor.read(cx);
                let range = editor.selection_range();
                let next = (range.start, range.end, editor.content_height());
                if seen.get() != next {
                    seen.set(next);
                    cx.notify();
                }
            })
            .detach();
        }
        self.md_editors.insert(
            item_id.to_string(),
            MdEditor {
                fed: text,
                editor: editor.clone(),
                seen,
            },
        );
        editor
    }

    /// Read-only markdown text for a transcript sub-surface (tool title /
    /// details, question text, notes): pointer-stable text through md_text
    /// plus a stable per-surface element id, so the kit neither re-parses on
    /// every render nor collides element ids between surfaces. `max_lines` is
    /// the tool row's one-line clamp; the text goes through the Markdown guard,
    /// which renders a text the parser panics on as plain prose instead. The
    /// static `selector` is the probe hook for this surface.
    fn transcript_text(
        &mut self,
        cache_key: &str,
        text: &str,
        id_name: &'static str,
        selector: &'static str,
        max_lines: Option<usize>,
        cx: &gpui::App,
    ) -> gpui::AnyElement {
        let stable = self.md_text(cache_key, text);
        crate::ui::markdown::text_view(
            gpui::ElementId::NamedInteger(id_name.into(), Self::hash(cache_key)),
            selector,
            stable,
            max_lines,
            text_menu::focus(cx),
        )
    }

    /// The transcript's focus handle, for the real-view keyboard probe.
    #[doc(hidden)]
    /// Puts the caret in the message box.
    pub fn focus_composer(&self, window: &mut Window, cx: &mut gpui::App) {
        let focus = self.composer.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    pub fn transcript_focus_handle(&self) -> FocusHandle {
        self.transcript_focus.clone()
    }

    /// The transcript's vertical scroll offset, for the real-view keyboard
    /// probe: `ListState` exposes the live offset through its scrollbar value.
    #[doc(hidden)]
    pub fn transcript_scroll_offset_for_probe(&self) -> Pixels {
        self.list_state.scroll_px_offset_for_scrollbar().y
    }

    /// Scroll the transcript to the newest card that waits on a person.
    ///
    /// A waiting chat is the one state a person is asked to do something
    /// about, and until now the only way to find the card was to scroll for
    /// it: the task/agent flyout button is drawn only when the chat has tasks
    /// or agents, which a permission-triggering chat may not.
    ///
    /// The peer is the follow state, not a second copy of it: the list stays
    /// where it lands until the reader scrolls back to the tail, so a card
    /// that reveals itself does not fight a reply that is still streaming in.
    pub fn reveal_pending(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // The newest ask, found through the store the rows point into: a `Row`
        // carries an index and an id, never the item (see `Row`), so the item
        // itself has to come from the tile.
        let Some(id) = ({
            let Some(tile) = self.store.read(cx).tile_by_key(&self.key) else {
                return;
            };
            // The row's key is the item's id, so the two cannot disagree. The
            // *earliest* ask is the one the turn is blocked on — and the one
            // the head's word names — so the jump lands where the word points.
            tile.items.iter().find_map(|item| {
                let pending = match item.as_ref() {
                    ChatItem::Permission(perm) => perm.is_pending(),
                    ChatItem::Question(question) => question.is_pending(),
                    _ => false,
                };
                pending.then(|| item.id())
            })
        }) else {
            return;
        };
        let Some(row) = self.rows.iter().position(|row| row.key() == id) else {
            return;
        };
        self.list_state.pause_following_tail();
        self.list_state.scroll_to_reveal_item(row);
        cx.notify();
    }

    /// Widen one fold's body to the tile's whole measure, or put it back on the
    /// answer's column. See [`Self::wide_folds`].
    fn toggle_fold_width(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.wide_folds.remove(key) {
            self.wide_folds.insert(key.to_string());
        }
        // The fold's own scroll handle survives (the body is not re-created);
        // the diff's does not, because a narrower viewport invalidates the
        // horizontal offset the old one held.
        self.diff_scrolls.remove(key);
        self.fold_rev = self.fold_rev.wrapping_add(1);
        cx.notify();
    }

    /// A fold header for a body that draws a patch, with the reader's choice of
    /// measure beside it: the answer's column, or the whole tile.
    ///
    /// The button is a *sibling* of the header, never a child: the header is
    /// one press target that opens and closes the fold, and a press inside it
    /// would either be swallowed by it or toggle both at once.
    fn diff_fold_header(
        &self,
        key: &str,
        label: &str,
        selector: &'static str,
        open: bool,
        fonts: theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let wide = self.wide_folds.contains(key);
        let word = if wide { "Fit to column" } else { "Full width" };
        let toggle_key = key.to_string();
        let mut row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(self.fold_header(key, label, selector, None, open, fonts, cx));
        // Only an open fold has a measure to choose: a closed one draws no body.
        if open {
            row = row.child(
                tip(
                    div()
                        .id(gpui::ElementId::NamedInteger(
                            "fold-wide".into(),
                            Self::hash(key),
                        ))
                        .debug_selector(|| "fold-diff-wide".into())
                        .role(Role::Button)
                        .aria_label(SharedString::from(word))
                        .aria_toggled(if wide { Toggled::True } else { Toggled::False })
                        .flex_shrink_0()
                        .cursor_pointer()
                        .px_1()
                        .py_0p5()
                        .rounded(px(6.))
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_fold_width(&toggle_key, cx);
                        })),
                    word,
                )
                .child(
                    div()
                        .debug_selector(|| "fold-diff-wide-word".into())
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_muted())
                        .child(SharedString::from(word)),
                ),
            );
        }
        row.into_any_element()
    }

    /// The tile's painted window bounds `(x, y, w, h)`, captured at paint by
    /// the same canvas that anchors the context menu. The grid probe reads it
    /// to prove two tiles are flush and that a tile is square.
    #[doc(hidden)]
    pub fn bounds_for_probe(&self) -> (f32, f32, f32, f32) {
        self.origin.get()
    }

    /// The text currently held by a markdown surface's editor, for the
    /// streaming probe.
    #[doc(hidden)]
    pub fn markdown_value_for_probe(&self, item_id: &str, cx: &gpui::App) -> Option<SharedString> {
        self.md_editors
            .get(item_id)
            .map(|entry| entry.editor.read(cx).value())
    }

    /// The read-only editor behind a markdown surface, for selecting a phrase
    /// in a probe.
    #[doc(hidden)]
    pub fn markdown_editor_for_probe(&self, item_id: &str) -> Option<Entity<LiveEditorState>> {
        self.md_editors
            .get(item_id)
            .map(|entry| entry.editor.clone())
    }

    /// The field's own input state, for the probe that drives a real press:
    /// what the field holds is what its subscription has not carried yet.
    #[doc(hidden)]
    pub fn question_field_state_for_probe(
        &self,
        question_id: &str,
        qi: usize,
        cx: &gpui::App,
    ) -> Option<Entity<InputState>> {
        self.question_inputs
            .get(&format!("{question_id}#{qi}"))
            .map(|field| field.read(cx).state.clone())
    }

    /// The custom-answer field's focus handle for a question entry.
    #[doc(hidden)]
    pub fn question_field_focus_for_probe(
        &self,
        question_id: &str,
        qi: usize,
        cx: &gpui::App,
    ) -> Option<FocusHandle> {
        self.question_inputs
            .get(&format!("{question_id}#{qi}"))
            .map(|field| field.read(cx).state.read(cx).focus_handle(cx))
    }

    /// The composer text the tile last mirrored, for the message-menu probe.
    #[doc(hidden)]
    pub fn composer_text_for_probe(&self) -> &str {
        &self.last_field_text
    }

    /// The composer's visible placeholder, for the harness-label probe.
    #[doc(hidden)]
    pub fn composer_placeholder_for_probe(&self) -> &str {
        &self.composer_placeholder
    }

    /// Opens or closes the `Tasks & agents` flyout, for the agents-tree probe.
    #[doc(hidden)]
    pub fn set_flyout_open_for_probe(&mut self, open: bool) {
        self.flyout_open = open;
    }

    #[doc(hidden)]
    pub fn pill_center_for_probe(&self, which: &str) -> Option<gpui::Point<Pixels>> {
        let ix = match which {
            "model" => PickerKind::Model as usize,
            "variant" => PickerKind::Variant as usize,
            "agent" => PickerKind::Agent as usize,
            _ => return None,
        };
        self.pill_bounds[ix].get().map(|bounds| bounds.center())
    }

    #[doc(hidden)]
    pub fn picker_is_open_for_probe(&self) -> bool {
        self.picker.is_some()
    }

    #[doc(hidden)]
    pub fn flyout_is_open_for_probe(&self) -> bool {
        self.flyout_open
    }

    /// Opens a transcript fold by its key (`<item>:details`, `<item>:diff`,
    /// an item id for a reasoning fold), for the folds' alignment probe.
    #[doc(hidden)]
    pub fn open_fold_for_probe(&mut self, key: &str) {
        self.expanded.insert(key.to_string());
    }

    /// The composer's focus handle, so the pane probe proves a text field
    /// keeps its own keys.
    #[doc(hidden)]
    pub fn composer_focus_for_probe(&self, cx: &gpui::App) -> FocusHandle {
        self.composer.read(cx).focus_handle(cx)
    }

    /// Decoded image for a transcript item or composer attachment, cached by a
    /// stable key (item id / "att{key}") — both name immutable bytes, so an
    /// entry never goes stale, only unreachable (pruned after each render).
    fn image_for(&mut self, cache_key: &str, png: &[u8]) -> Option<Arc<gpui::RenderImage>> {
        if let Some(cached) = self.img_cache.get(cache_key) {
            return Some(cached.clone());
        }
        let decoded = warpui_kit_core::decode_png_render(png)?;
        self.img_cache
            .insert(cache_key.to_string(), decoded.clone());
        Some(decoded)
    }

    /// Drops cache entries whose transcript item or attachment is gone.
    fn prune_caches(
        &mut self,
        live: &HashSet<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.md_cache.retain(|k, _| live.contains(k));
        self.md_editors.retain(|k, _| live.contains(k));
        // evicted decoded images must also leave the window's sprite atlas —
        // atlas tiles persist until drop_image, so without this every image
        // ever shown in the session would stay on the GPU forever
        let evicted: Vec<Arc<gpui::RenderImage>> = self
            .img_cache
            .iter()
            .filter(|(k, _)| !live.contains(k.as_str()))
            .map(|(_, img)| Arc::clone(img))
            .collect();
        self.img_cache.retain(|k, _| live.contains(k));
        for img in evicted {
            cx.drop_image(img, Some(window));
        }
    }

    /// Decoded images still held for this tile's transcript/attachments —
    /// dropped from the atlas when the tile closes (see render_main).
    pub fn held_images(&self) -> Vec<Arc<gpui::RenderImage>> {
        self.img_cache.values().cloned().collect()
    }
}

/// A context menu request: the actions to offer plus the tile-local anchor point.
#[derive(Clone)]
struct TileMenu {
    items: Vec<ContextMenu>,
    x: f32,
    y: f32,
}

/// One host row in a read-only markdown surface's context menu: the label a
/// person reads, a stable selector a probe can find, and the action it runs.
fn host_action(
    label: &'static str,
    selector: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(label))
        .on_click(on_click)
}

/// A composer toggle's word.
///
/// Two toggles still take one — the plug and the branch — and neither is a
/// state a person can read off its glyph alone: a lit plug says "on" but not
/// "on *what*". So the word is drawn while the toggle is **on**, and only when
/// the composer's row can pay for it ([`TileDensity::toggle_words`]): words on
/// a 234 px pane push the controls they describe off the row, which is worse
/// than the tooltip.
///
/// The auto-allow shield is not one of them. Its glyph *is* the state — filled
/// and in WARN when armed, an outline when not — so its 78 px word was the
/// first thing a narrow pane dropped and the right thing to drop everywhere.
fn toggle_word(
    on: bool,
    label: &'static str,
    fonts: theme::FontTokens,
    density: TileDensity,
) -> gpui::AnyElement {
    div()
        // The word rides the control's own row inside its padding, so it must
        // not make the button taller than an unlabelled neighbour: every
        // toggle in the cluster is one line high, labelled or not.
        .flex()
        .items_center()
        .h(px(fonts.icon_small))
        .when(on && density.toggle_words(), |d| {
            d.child(
                div()
                    .debug_selector(move || format!("toggle-word-{label}"))
                    .text_size(px(fonts.font_meta))
                    .child(SharedString::from(label)),
            )
        })
        .into_any_element()
}

/// A message's action, shared by the right-click menu and the meta line's icon
/// buttons: both call this with the click's window and context.
type MessageAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// One answer on an offer's action row, in a box the probe can address.
///
/// The kit's `button` builds its own node and takes no selector, so a probe
/// could only count the row's children — and an offer's row is exactly the
/// thing the width ladder changes. The wrapper draws nothing: it is the
/// identity and nothing else.
fn answer_button(selector: &'static str, button: gpui::AnyElement) -> gpui::AnyElement {
    div()
        .debug_selector(move || selector.into())
        .flex_shrink_0()
        .child(button)
        .into_any_element()
}

/// One of a message's actions as an icon button on its meta line.
///
/// The prompt's actions (copy, edit, re-prompt, fork) were reachable only
/// through the right-click menu; a person reusing a prompt should not have to
/// guess that a menu exists. They share the copy button's behaviour on
/// purpose: quiet until the message is hovered, one glyph, and a tooltip that
/// names the action — so the meta line stays a line of letters and time, not a
/// toolbar. `flash` overrides the glyph and colour for the copied state, which
/// is the one action that answers visibly.
#[expect(
    clippy::too_many_arguments,
    reason = "one button's identity: id, glyph, tooltip, hover group, and the click"
)]
fn msg_action(
    id: gpui::ElementId,
    selector: &'static str,
    hover_group: &'static str,
    icon: &'static str,
    icon_color: gpui::Rgba,
    border: gpui::Rgba,
    background: gpui::Rgba,
    tooltip: &'static str,
    fonts: theme::FontTokens,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    tip(
        div()
            .id(id)
            .debug_selector(move || selector.into())
            .role(Role::Button)
            .aria_label(tooltip)
            .cursor_pointer()
            .p_0p5()
            .rounded_sm()
            .border_1()
            .border_color(border)
            .bg(background)
            .opacity(0.)
            .group_hover(hover_group, |s| s.opacity(1.))
            .hover(|s| s.bg(theme::HOVER))
            .on_click(on_click),
        tooltip,
    )
    .child(crate::ui::icon(icon, px(fonts.icon_medium), icon_color))
    .into_any_element()
}

/// The tile's one state edge, drawn *inside* its bounds: concept 1's 1 px ring.
///
/// It is an overlay child rather than the tile's own border, for two reasons.
/// A border on a flush tile would move its neighbour by a pixel every time a
/// state turned on. And gpui paints an element's border *after* its children,
/// so a ring drawn as the tile's border (or as an inset shadow, which paints
/// even earlier — the inset shadow draws before the children and the border)
/// loses its right and bottom sides under the tile's own seam. A child painted
/// last covers all four edges, which is exactly what the concept draws.
fn state_ring(color: gpui::Rgba) -> gpui::AnyElement {
    div()
        .debug_selector(|| "tile-state-ring".into())
        .absolute()
        .inset_0()
        .rounded(px(0.))
        .border_1()
        .border_color(color)
        .into_any_element()
}

/// One wheel notch's step over a composer pill: a positive delta moves to the
/// next entry, a negative one to the previous. The sign is flipped from the
/// transcript's own scroll direction so a tick over the effort or the model
/// reads as moving the selection down its list.
fn wheel_step(event: &gpui::ScrollEvent) -> i32 {
    let delta = match event.delta {
        gpui::ScrollDelta::Pixels(delta) => delta.y.as_f32(),
        gpui::ScrollDelta::Lines(delta) => delta.y,
    };
    if delta > 0. {
        1
    } else if delta < 0. {
        -1
    } else {
        0
    }
}

/// What the header's context readout prints at a density.
///
/// The percentage is the one number a person scans for — how full the window
/// is — so the ladder keeps it longest: `Full` prints percentage, used and
/// limit; `Compact` drops the limit; `Tight` and `Narrow` keep the bare
/// percentage. A chat whose model has no known limit has no percentage to
/// print, so its `N tok` form stays (shortened below `Compact`).
fn context_readout_text(ctx: &str, density: TileDensity) -> String {
    let Some((percent, detail)) = ctx.split_once(" · ") else {
        return match density {
            TileDensity::Full | TileDensity::Compact => ctx.to_string(),
            TileDensity::Tight | TileDensity::Narrow => ctx.trim_end_matches(" tok").to_string(),
        };
    };
    let used = detail
        .split_once(" / ")
        .map_or(detail, |(used, _limit)| used);
    match density {
        TileDensity::Full => ctx.to_string(),
        TileDensity::Compact => format!("{percent} · {used}"),
        TileDensity::Tight | TileDensity::Narrow => percent.to_string(),
    }
}

/// Mounts a composer popover in a window-sized deferred layer.
///
/// The tile clips its own children (`overflow_hidden`), so a dropdown drawn
/// inside it lost its top above the tile's edge in short grid tiles. A deferred
/// child paints after the whole tree with no ancestor clip mask; placing the
/// wrapper back at the window origin makes its full-window click-outside
/// catcher cover the whole window rather than one tile.
fn popup_window_host(
    origin: (f32, f32, f32, f32),
    viewport: gpui::Size<Pixels>,
    child: gpui::AnyElement,
) -> gpui::AnyElement {
    let (x, y, _, _) = origin;
    deferred(
        div()
            .absolute()
            .left(px(-x))
            .top(px(-y))
            .w(viewport.width)
            .h(viewport.height)
            .child(child),
    )
    .into_any_element()
}

/// A flyout section header in the family's type scale (`font_brand` semibold
/// label on the left, `font_meta` muted summary on the right).
fn section_header(title: &str, summary: String, brand_px: f32, meta_px: f32) -> gpui::AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .min_w_0()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(brand_px))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(SharedString::from(title.to_string())),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(meta_px))
                .text_color(theme::text_muted())
                .child(SharedString::from(summary)),
        )
        .into_any_element()
}

/// Miniature context-usage gauge: a ring of dots whose arc fills clockwise
/// from 12 o'clock in proportion to the context window consumed. Neutral
/// below 60%, amber below 85%, salmon at the danger line. Absolutely-positioned
/// dot divs, not canvas — the canvas variant painted with its bounds shifted by
/// half the container, floating the ring high beside the header text.
///
/// The dots are spaced to read as dots rather than one blurred ring: 14 dots
/// of 2 px on a 7 px radius leave a visible gap between neighbours, so the
/// filled arc and the empty track stay distinguishable at 16 px.
fn context_ring(frac: f32) -> gpui::AnyElement {
    let frac = frac.clamp(0., 1.);
    let filled_color = if frac >= 0.85 {
        theme::DANGER
    } else if frac >= 0.6 {
        theme::WARN
    } else {
        theme::text_dim()
    };
    let track_color = theme::line_strong();
    let dot = 2.0_f32;
    let ring_size = 16.0_f32;
    let radius = (ring_size - dot) / 2.;
    let segments = 14;
    let mut ring = div().relative().flex_shrink_0().size(px(ring_size));
    for i in 0..segments {
        let phase = i as f32 / segments as f32;
        let theta = phase * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let (sin, cos) = theta.sin_cos();
        let color = if phase < frac {
            filled_color
        } else {
            track_color
        };
        ring = ring.child(
            div()
                .absolute()
                .left(px(ring_size / 2. + sin * radius - dot / 2.))
                .top(px(ring_size / 2. - cos * radius - dot / 2.))
                .size(px(dot))
                .rounded_full()
                .bg(color),
        );
    }
    ring.into_any_element()
}

/// Three dots for a chat whose turn is still working: the run has started and
/// the next word is the agent's. It is concept 1's `.dots` — 6 px, a 5 px gap,
/// a 1.2 s cycle, each dot a fifth of a cycle behind the one before — drawn at
/// the transcript's tail, where the reply will land.
///
/// The dot lifts as well as brightens. gpui animates an element's opacity and
/// transform, not a box's offset, so the lift rides the svg's own
/// `Transformation`; the rise is what makes the three read as a beat rather
/// than a brightness wobble. Reduced motion leaves them still and opaque: the
/// head's `Running` word carries the state, so nothing depends on the motion.
fn thinking_dots(id: &str, color: gpui::Hsla) -> gpui::AnyElement {
    let mut row = div()
        .id(SharedString::from(format!("{id}-dots")))
        .debug_selector(|| "tile-dots".into())
        .role(Role::Status)
        .aria_label("Working")
        .flex()
        .items_center()
        .gap(px(DOTS_GAP))
        .h(px(DOTS_BOX));
    for dot in 0..3u32 {
        // the svg is the animated element (a box cannot animate in this gpui);
        // each dot runs a fifth of a cycle behind the one before it, the
        // sequence the concept's `.15s` over `1.2s` gives
        let glyph = crate::ui::icon("icons/icon-dot.svg", px(DOTS_SIZE), color);
        let body = if warpui_kit_core::motion::reduced() {
            glyph.into_any_element()
        } else {
            glyph
                .with_animation(
                    gpui::ElementId::Name(SharedString::from(format!("{id}-dot-{dot}"))),
                    Animation::new(DOTS_CYCLE).repeat(),
                    move |glyph, delta| {
                        // 0 at rest, 1 at the top of the lift: the concept's
                        // `30%` keyframe, over a cycle that is quiet for the
                        // rest of the beat
                        let phase = (delta + dot as f32 * DOTS_LAG).fract();
                        let lift = if phase < 0.3 {
                            (phase / 0.3).powi(2)
                        } else if phase < 0.6 {
                            1. - ((phase - 0.3) / 0.3).powi(2)
                        } else {
                            0.
                        };
                        glyph.opacity(0.35 + 0.65 * lift).with_transformation(
                            gpui::Transformation::translate(gpui::point(
                                px(0.),
                                px(-DOTS_RISE * lift),
                            )),
                        )
                    },
                )
                .into_any_element()
        };
        row = row.child(body);
    }
    row.into_any_element()
}

/// The rule a transcript opens a new calendar day with: its name over a
/// hairline. `stamp` is the day's first message, so the label is the same
/// "Today" / "Yesterday" / date the row's own timestamp would have said.
fn day_rule(stamp: i64) -> gpui::AnyElement {
    let label = crate::store::day_label(stamp);
    div()
        .debug_selector(|| "day-rule".into())
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .pb(px(2.))
        .child(
            div()
                .text_size(px(theme::active_tokens().font_micro))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::text_muted())
                .child(SharedString::from(label)),
        )
        .child(div().flex_1().h(px(1.)).bg(theme::border_light()))
        .into_any_element()
}

/// The thinking row: the beat as a transcript row, so it follows the newest
/// message instead of being pinned to the list's bottom. The row keeps the
/// tile's own 10 px below it (`TRANSCRIPT_GAP`), so the beat sits under the
/// last bubble the way concept 1 draws it.
fn thinking_row(tile_key: &str) -> gpui::AnyElement {
    div()
        .w_full()
        .pb(px(TRANSCRIPT_GAP))
        .flex()
        .items_center()
        .child(thinking_dots(tile_key, theme::text_muted().into()))
        .into_any_element()
}

/// The word a tile's head shows while its chat waits on a person, and how
/// many cards are still outstanding.
///
/// The *earliest* open card speaks for the chat, because that is the one the
/// turn is actually blocked on and the one a person has to lift first; the
/// count is what says a second one waits behind it. One word per kind was not
/// enough: a chat can hold a permission *and* a question, two screens of
/// scrolling apart, and "Needs approval" alone read as one card.
fn waiting_word<'a>(items: impl Iterator<Item = &'a ChatItem>) -> Option<(&'static str, usize)> {
    let mut word: Option<&'static str> = None;
    let mut pending = 0;
    for item in items {
        let this = match item {
            ChatItem::Permission(perm) if perm.is_pending() => Some("Needs approval"),
            ChatItem::Question(question) if question.is_pending() => Some("Has a question"),
            _ => None,
        };
        if let Some(this) = this {
            word = word.or(Some(this));
            pending += 1;
        }
    }
    word.map(|word| (word, pending))
}

impl TileView {
    /// The window's measure of this tile: its width ([`TileDensity`]) and its
    /// height ([`TileRoom`]). Only a real change repaints it.
    pub fn set_density(&mut self, density: TileDensity, room: TileRoom, cx: &mut Context<Self>) {
        if self.density != density || self.room != room {
            self.density = density;
            self.room = room;
            cx.notify();
        }
    }

    pub fn new(
        store: Entity<Store>,
        key: String,
        pane_nav: Rc<PaneNav>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // the store bumps this tile's revision entity when its content
        // changed: as a cached view (see render_main) this tile re-renders
        // on that bump and on nothing else — other tiles' streams, sidebar
        // events and global chrome pings keep the recycled subtree
        if let Some(rev) = store.read(cx).tile_by_key(&key).and_then(|t| t.rev.clone()) {
            cx.observe(&rev, |_, _, cx| cx.notify()).detach();
        }
        // kit textarea: submit_on_enter gives Warp-style Enter=send, Shift+Enter=newline;
        // a persisted draft (ui.json) is restored straight into the field
        let initial = store
            .read(cx)
            .tile_by_key(&key)
            .map(|t| t.input.clone())
            .unwrap_or_default();
        let initial_flyout_spring = store
            .read(cx)
            .tile_by_key(&key)
            .map(|t| t.flyout_spring)
            .unwrap_or(0);
        let initial_text = initial.clone();
        let (harness_label, harness_name_hidden) = {
            let store = store.read(cx);
            store
                .tile_by_key(&key)
                .map(|tile| {
                    (
                        tile.harness.label(),
                        store.harness_label_redundant(&tile.harness),
                    )
                })
                .unwrap_or(("opencode", false))
        };
        let placeholder = if harness_name_hidden {
            "Ask…".to_string()
        } else {
            format!("Ask {harness_label}…")
        };
        let composer = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .placeholder(SharedString::from(placeholder.clone()))
                .submit_on_enter(true)
                .auto_grow(2, 9);
            if !initial.is_empty() {
                state.set_value(initial.as_str(), window, cx);
            }
            state
        });
        let composer_field = cx.new(|_| ComposerField {
            state: composer.clone(),
            store: store.clone(),
            key: key.clone(),
        });

        let store_handle = store.clone();
        let key_for_change = key.clone();
        cx.subscribe(&composer, move |this, field, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = field.read(cx).value().to_string();
                this.last_field_text = text.clone();
                let key = key_for_change.clone();
                store_handle.update(cx, move |s, _| {
                    if let Some(tile) = s.tile_by_key_mut(&key)
                        && tile.input != text
                    {
                        tile.set_input_from_user(text);
                    }
                });
            }
        })
        .detach();

        // focus transitions are rare; the mirrored flag keeps render from
        // reading the live focus handle (a TextareaState dependency)
        cx.subscribe(&composer, move |this, _, event: &InputEvent, cx| {
            let focused = match event {
                InputEvent::Focus => true,
                InputEvent::Blur => false,
                _ => return,
            };
            if this.composer_focused != focused {
                this.composer_focused = focused;
                cx.notify();
            }
        })
        .detach();

        let store_handle = store.clone();
        let key_for_send = key.clone();
        // the first arg is this TileView, already mid-update — mutating it
        // directly is required; this.update() here would re-enter the entity
        // and gpui panics ("cannot update TileView while it is already being
        // updated")
        cx.subscribe(&composer, move |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = event {
                let key = key_for_send.clone();
                store_handle.update(cx, move |s, cx| s.send_from_tile(&key, cx));
                // sending re-pins: the reply lands at the tail of the chat
                this.list_state.set_follow_mode(FollowMode::Tail);
                cx.notify();
            }
        })
        .detach();

        // the suggestion menu is a leaf view subscribed to the composer
        // state itself: the filter re-evaluates on every keystroke without
        // repainting this tile (see SuggestMenu)
        let tile_handle = cx.entity();
        let suggest = cx.new(|cx| {
            let menu = SuggestMenu {
                composer: composer.clone(),
                store: store.clone(),
                tile: tile_handle.clone(),
                tile_key: key.clone(),
                focused: false,
                open: false,
                mode: SuggestMode::Commands,
                selected: 0,
                dismissed: false,
                at_start: 0,
                at_query: String::new(),
                find_requested: None,
                pending_search: None,
                search_task: None,
            };
            cx.subscribe(
                &composer,
                move |this: &mut SuggestMenu, field, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        let text = field.read(cx).value().to_string();
                        this.recompute(&text, true, cx);
                    }
                    InputEvent::Focus => {
                        this.focused = true;
                        let text = field.read(cx).value().to_string();
                        this.recompute(&text, false, cx);
                    }
                    InputEvent::Blur => {
                        // the menu lives only while the composer holds focus:
                        // clicking elsewhere closes it like Escape would, and a
                        // later refocus may open it again
                        this.focused = false;
                        this.open = false;
                        this.dismissed = false;
                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
            menu
        });

        // top-aligned so a chat shorter than the tile keeps its first message
        // at the top (the flex column's look); the tail follow below puts a
        // longer chat at its newest message and keeps it there while it
        // streams, and scrolling up stops it until the view returns to the
        // bottom (the list owns that state now)
        let list_state = ListState::new(0, ListAlignment::Top, px(800.));
        list_state.set_follow_mode(FollowMode::Tail);
        {
            let tile = cx.entity().downgrade();
            list_state.set_scroll_handler(move |event, _window, cx| {
                let following = event.is_following_tail;
                let _ = tile.update(cx, |this, cx| this.on_transcript_scrolled(following, cx));
            });
        }

        // Read before the fields move: a session's lineage never changes under
        // a mounted tile, so this is a constructor fact like `key`.
        let is_subagent_chat = store
            .read(cx)
            .tile_by_key(&key)
            .and_then(|tile| tile.session_id.as_deref())
            .map(|id| store.read(cx).session_is_subagent(id))
            .unwrap_or(false);
        Self {
            key,
            store,
            list_state,
            transcript_focus: cx.focus_handle(),
            pane_nav,
            rows: Rc::new(Vec::new()),
            rows_fold_rev: u64::MAX,
            following: true,
            follow_check: None,
            last_font_body: 0.,
            expanded: HashSet::new(),
            fold_scrolls: HashMap::new(),
            diff_scrolls: HashMap::new(),
            fold_rev: 0,
            is_subagent_chat,
            wide_folds: HashSet::new(),
            live_keys: HashSet::new(),
            live_fingerprint: None,
            picker: None,
            model_picker: None,
            menu: None,
            origin: std::rc::Rc::new(std::cell::Cell::new((0., 0., 0., 0.))),
            pill_bounds: std::array::from_fn(|_| std::rc::Rc::new(std::cell::Cell::new(None))),
            picker_trigger: None,
            seen_overlay_epoch: 0,
            composer,
            composer_placeholder: placeholder,
            composer_field,
            composer_focused: false,
            last_field_text: initial_text,
            question_inputs: HashMap::new(),
            question_keys: HashSet::new(),
            last_composer_text: String::new(),
            suggest,
            flyout_open: false,
            finished_open: true,
            flyout_was_open: false,
            queue_open: false,
            flyout_scroll: ScrollHandle::default(),
            finished_scroll: ScrollHandle::default(),
            density: TileDensity::default(),
            room: TileRoom::default(),
            hovered: false,
            last_spring_seq: initial_flyout_spring,
            copied_flash: None,
            md_cache: HashMap::new(),
            md_editors: HashMap::new(),
            img_cache: HashMap::new(),
        }
    }

    /// The pill's own window bounds: the trigger a composer dropdown opens
    /// against, from the last painted frame.
    fn picker_trigger_bounds(&self, kind: PickerKind) -> Option<Bounds<Pixels>> {
        self.pill_bounds[kind as usize].get()
    }

    /// The anchor pair the shared model picker takes: its trigger and a
    /// window-sized host. `composer_placement` anchors the card above
    /// `trigger.top` inside `host`; when a top-row tile is too short for the
    /// card above the pill, a synthetic trigger top past the pill's bottom
    /// makes the picker open downward instead of above the window edge.
    fn model_picker_anchor(
        &self,
        kind: PickerKind,
        window: &Window,
    ) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
        const MODEL_CARD_HEIGHT: f32 = 292.;
        const GAP: f32 = 8.;
        const EDGE: f32 = 8.;
        let trigger = self.picker_trigger_bounds(kind)?;
        let viewport = window.viewport_size();
        let host = Bounds {
            origin: gpui::point(px(0.), px(0.)),
            size: viewport,
        };
        let above = (trigger.top() - px(EDGE)).as_f32();
        let below = (viewport.height - trigger.bottom() - px(EDGE)).as_f32();
        let anchor = if above < MODEL_CARD_HEIGHT && below > above {
            // composer_placement returns `host.bottom - trigger.top + GAP`;
            // moving the trigger top this far past the pill's bottom leaves
            // the card GAP under the pill and grows downward from there.
            let synthetic_top = trigger.bottom() + px(MODEL_CARD_HEIGHT + 2. * GAP);
            Bounds {
                origin: gpui::point(trigger.origin.x, synthetic_top),
                size: trigger.size,
            }
        } else {
            trigger
        };
        Some((anchor, host))
    }

    /// Window click position → tile-local menu anchor, kept inside the tile.
    fn menu_anchor(&self, event: &gpui::MouseDownEvent) -> (f32, f32) {
        let (ox, oy, w, h) = self.origin.get();
        let x = (event.position.x.as_f32() - ox).clamp(8., (w - 185.).max(8.));
        let y = (event.position.y.as_f32() - oy).clamp(8., (h - 64.).max(8.));
        (x, y)
    }

    /// File attach via the platform picker; files over 512 KB are skipped like the C# app.
    fn pick_files(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        let store = self.store.clone();
        let key = self.key.clone();
        cx.spawn(async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = task.await {
                for path in paths {
                    let Ok(meta) = std::fs::metadata(&path) else {
                        continue;
                    };
                    if meta.len() > 512 * 1024 {
                        let name = path.display().to_string();
                        store.update(cx, |s, cx| {
                            s.announce(&format!("{name} is over 512 KB — skipped."), true, cx)
                        });
                        continue;
                    }
                    if let Ok(data) = std::fs::read(&path) {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.display().to_string());
                        let mime = crate::ui::mime_for_path(&name);
                        let key = key.clone();
                        store.update(cx, move |s, cx| {
                            s.attach_file(&key, name, mime.into(), data, cx)
                        });
                    }
                }
            }
        })
        .detach();
    }

    // ---- composer suggestions: /commands · @files ----
    // the menu itself lives in SuggestMenu (leaf view) — only the composer
    // write-back and the key-action plumbing stay on the tile

    /// Writes `text` into the composer AND the store copy (set_value emits no
    /// Change, so the store would keep the old draft), caret parked at the
    /// end — the shared tail of menu acceptance. `last_composer_text` moves
    /// too: text starting with `/` must not re-trigger a stale menu open.
    fn insert_composer_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.clone();
        self.store.update(cx, |s, _| {
            if let Some(tile) = s.tile_by_key_mut(&key) {
                tile.set_input_from_user(text.clone());
            }
        });
        // Position is line/col: the caret goes after the last character
        let lines = text.split('\n').collect::<Vec<_>>();
        let end = Position {
            line: (lines.len() - 1) as u32,
            character: lines.last().map(|l| l.chars().count() as u32).unwrap_or(0),
        };
        self.composer.update(cx, |field, cx| {
            field.set_value(text.as_str(), window, cx);
            field.set_cursor_position(end, window, cx);
        });
        self.last_field_text = text.clone();
        self.last_composer_text = text;
        // set_value emits no Change, so the suggest menu's filter would go
        // stale against the inserted text — recompute it explicitly. The
        // menu stays closed: acceptance dismisses it and `allow_reopen` is
        // false (only a real keystroke may reopen a dismissed menu).
        let text = self.last_field_text.clone();
        self.suggest
            .update(cx, |menu, cx| menu.recompute(&text, false, cx));
    }

    /// Aligns the list's item count with `rows`, splicing only the range that
    /// actually moved: a streaming append adds one row and leaves every
    /// measured height above it in place.
    fn sync_rows(&mut self, rows: Vec<Row>) {
        if let Some((range, count)) = row_splice(self.rows.as_slice(), &rows) {
            // the splice keeps the list's scroll anchor: an append at the tail
            // of a pinned chat stays pinned
            self.list_state.splice(range, count);
        }
        self.rows = Rc::new(rows);
    }

    /// Whether `rows` still describes `items`: the same items, in the same
    /// order and grouping. Row ids derive from the items, so a matching id
    /// sequence means the rows have not moved and a repaint can reuse them
    /// instead of building a String per item. The ids are compared without
    /// allocating, and a text update under the same id leaves the rows valid.
    /// `rows_fold_rev` covers the other input, the folds.
    fn rows_match(&self, items: &[Arc<ChatItem>], thinking: bool) -> bool {
        if self.rows_fold_rev != self.fold_rev {
            return false;
        }
        // the beat is a row, so a chat that starts or stops working moves the
        // tail: the rows must be rebuilt for it to appear or leave
        if self
            .rows
            .iter()
            .any(|row| matches!(row, Row::Thinking { .. }))
            != thinking
        {
            return false;
        }
        let mut next = 0usize;
        for row in self.rows.iter() {
            match row {
                Row::Thinking { .. } => {}
                // a day rule owns no item: it is derived from the stamps the
                // items already carry
                Row::DayBoundary { .. } => {}
                Row::Item { id, .. } => {
                    if !items.get(next).is_some_and(|item| item.matches_id(id)) {
                        return false;
                    }
                    next += 1;
                }
                Row::ToolGroup { members, .. } => {
                    for (_, id) in members {
                        if !items.get(next).is_some_and(|item| item.matches_id(id)) {
                            return false;
                        }
                        next += 1;
                    }
                }
            }
        }
        next == items.len()
    }

    /// A wheel tick over the transcript, from the list's scroll handler. The
    /// list reports whether it is still following the tail; a change repaints
    /// the tile so the jump-to-latest button tracks it.
    fn on_transcript_scrolled(&mut self, following: bool, cx: &mut Context<Self>) {
        if self.following != following {
            self.following = following;
            cx.notify();
        }
        if !following {
            // a scroll that reaches the bottom re-engages following inside the
            // list's layout, after this frame's render: one deferred read
            // catches it, and a newer scroll replaces the pending check
            self.follow_check = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(32))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    let following = this.list_state.is_following_tail();
                    if this.following != following {
                        this.following = following;
                        cx.notify();
                    }
                });
            }));
        }
    }

    /// One list row: a card, or a tool group with its members when open. The
    /// gap the old flex column supplied lives here, because a list lays rows
    /// out flush.
    ///
    /// The row names its item by index and id; the payload comes from the
    /// store, so a text update that kept the id renders fresh without the row
    /// holding an `Arc` the store would have to copy around.
    fn render_row(
        &mut self,
        row: &Row,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let body = match row {
            Row::Item { index, id, .. } => match self.store_item(cx, *index, id) {
                Some(item) => {
                    self.render_item(id, item.as_ref(), fonts, accent, self.density, window, cx)
                }
                None => div().into_any_element(),
            },
            Row::Thinking { .. } => thinking_row(&self.key),
            Row::DayBoundary { stamp, .. } => day_rule(*stamp),
            Row::ToolGroup {
                key, members, open, ..
            } => {
                let mut run: Vec<(&str, Arc<ChatItem>)> = Vec::with_capacity(members.len());
                for (index, id) in members {
                    if let Some(item) = self.store_item(cx, *index, id) {
                        run.push((id.as_str(), item));
                    }
                }
                self.render_tool_group(&run, key, *open, fonts, accent, window, cx)
            }
        };
        // A row may ask its column to open to the tile: a patch does (see
        // `wide_folds`), because a diff line spends its width on a gutter, a
        // sign and the code. The ask is the row's, so the row's neighbours keep
        // the column and no layout moves.
        let wide_row = match row {
            Row::Item { id, .. } => self.wide_folds.contains(&format!("{id}:diff")),
            _ => false,
        };
        // **A prompt is not a detail row.** The two voices own the tile's whole
        // measure: the answer takes [`ANSWER_FRACTION`] of it on the left, the
        // prompt closes at the tile's own right air. A detail row (a tool call,
        // its `details`, a `thinking` fold) is what the reply is *about*, so it
        // reads at the reply's measure and stops there instead of running to
        // the tile's right edge.
        //
        // The column is the *detail* rows' only. Wrapping the prompt in it
        // too pulled the prompt off the tile's right air and sat it against a
        // column that ends 30 % short of it — which is where a person's own
        // words stopped being theirs and started looking like another detail.
        // A detail row is the one thing that takes the column; a voice fills
        // the row on its own share and its own edge.
        let root = div()
            .w_full()
            .pb(px(TRANSCRIPT_GAP))
            .flex()
            .flex_col()
            .min_w_0();
        let root = if self.row_is_a_voice(row, cx) {
            root.child(body)
        } else {
            root.child(
                div()
                    .debug_selector(|| {
                        if wide_row {
                            "row-column-wide".into()
                        } else {
                            "row-column".into()
                        }
                    })
                    .when(wide_row, |d| d.w_full())
                    .when(!wide_row, |d| d.w(relative(ANSWER_FRACTION)))
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(body),
            )
        };
        root.into_any_element()
    }

    /// Whether this row carries a voice — the prompt or the answer — rather than
    /// a detail about them.
    ///
    /// One store lookup per drawn row. The alternative is a kind tag on [`Row`],
    /// which would put the answer to "is this a voice" in two places at once
    /// (`transcript_rows` builds the tag, `render_row` reads it) for a lookup
    /// the row's own render is about to do anyway.
    fn row_is_a_voice(&self, row: &Row, cx: &gpui::App) -> bool {
        let Row::Item { index, id, .. } = row else {
            return false;
        };
        self.store_item(cx, *index, id).is_some_and(|item| {
            matches!(
                item.as_ref(),
                ChatItem::UserMessage { .. } | ChatItem::AssistantText { .. }
            )
        })
    }

    /// A row's item out of the store. The index is a fast path; when it no
    /// longer names the row's id (the list kept a row across a structural
    /// change), the id finds it.
    fn store_item(&self, cx: &gpui::App, index: usize, id: &str) -> Option<Arc<ChatItem>> {
        let store = self.store.read(cx);
        let items = &store.tile_by_key(&self.key)?.items;
        if let Some(item) = items.get(index)
            && item.matches_id(id)
        {
            return Some(Arc::clone(item));
        }
        items.iter().find(|item| item.matches_id(id)).cloned()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI render helper: self + cx are structural, the rest are one render's inputs"
    )]
    fn render_item(
        &mut self,
        item_id: &str,
        item: &ChatItem,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        density: TileDensity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match item {
            ChatItem::UserMessage {
                key: msg_key,
                text,
                created_ms,
                attachments,
            } => {
                // cached, pointer-stable: the read-only editor is fed a new
                // document only when the text actually moved
                let text = self.md_text(item_id, text);
                let time = crate::store::message_time_label(*created_ms);
                let copy_text = text.clone();
                let flash_key = item_id.to_string();
                let flashed = self.copied_flash.as_deref() == Some(item_id);
                let (copy_icon_path, copy_icon_color, copy_border) = if flashed {
                    ("icons/icon-check.svg", theme::accent_ink(), accent)
                } else {
                    (
                        "icons/icon-copy.svg",
                        theme::text_muted(),
                        theme::hairline(),
                    )
                };
                let editor = self.md_editor(item_id, text.clone(), window, cx);
                let msg_key = *msg_key;

                // The prompt's three actions, built once and used twice: the
                // right-click menu lists them by name, and the meta line under
                // the message offers them as icon buttons. One body per action
                // means the two surfaces cannot drift apart.
                // The body stages the text into the store and the field. It
                // cannot touch `TileView`: a click on the meta line runs
                // inside this view's own update, and `Entity::update` on the
                // entity already being updated panics. Each surface mirrors
                // `last_field_text` itself — the toolbar has `this`, the menu
                // gets the entity back from its own click.
                let edit: MessageAction = {
                    let store = self.store.clone();
                    let composer = self.composer.clone();
                    let key = self.key.clone();
                    let text = text.clone();
                    Rc::new(move |window, cx| {
                        store.update(cx, {
                            let key = key.clone();
                            let text = text.clone();
                            move |store, _| {
                                if let Some(tile) = store.tile_by_key_mut(&key) {
                                    tile.set_input_from_user(text.to_string());
                                }
                            }
                        });
                        composer.update(cx, |field, cx| field.set_value(text.as_ref(), window, cx));
                    })
                };
                let reprompt: MessageAction = {
                    let store = self.store.clone();
                    let key = self.key.clone();
                    let text = text.clone();
                    Rc::new(move |_, cx| {
                        store.update(cx, {
                            let key = key.clone();
                            let text = text.clone();
                            move |store, cx| store.reprompt(&key, text.as_ref(), cx)
                        });
                    })
                };
                let fork: MessageAction = {
                    let store = self.store.clone();
                    let key = self.key.clone();
                    Rc::new(move |_, cx| {
                        store.update(cx, {
                            let key = key.clone();
                            move |store, cx| store.fork_from_message(&key, msg_key, cx)
                        });
                    })
                };
                let host_menu: HostMenu = {
                    let edit = edit.clone();
                    let reprompt = reprompt.clone();
                    let fork = fork.clone();
                    let mirror = cx.entity().downgrade();
                    let mirror_text = text.clone();
                    Rc::new(move |menu, _window, _cx| {
                        let edit = host_action("Edit in input", "host-edit", {
                            let edit = edit.clone();
                            let mirror = mirror.clone();
                            let mirror_text = mirror_text.clone();
                            move |_, window, cx| {
                                edit(window, cx);
                                // the composer holds the new text, and
                                // `set_value` emits no Change: keep the tile's
                                // mirror in step so the next render does not
                                // reset the field and its caret
                                let _ = mirror.update(cx, |tile, _| {
                                    tile.last_field_text = mirror_text.to_string();
                                });
                            }
                        });
                        let reprompt = host_action("Re-prompt", "host-reprompt", {
                            let reprompt = reprompt.clone();
                            move |_, window, cx| reprompt(window, cx)
                        });
                        let fork = host_action("Fork from here", "host-fork", {
                            let fork = fork.clone();
                            move |_, window, cx| fork(window, cx)
                        });
                        menu.separator().item(edit).item(reprompt).item(fork)
                    })
                };
                let attachments_el = self.render_user_attachments(item_id, attachments, fonts);
                let text_el = (!text.is_empty()).then(|| {
                    div()
                        .debug_selector(|| "text-user".into())
                        .child(render_markdown(
                            &editor,
                            fonts.font_body,
                            fonts.icon_medium,
                            item_id.to_string(),
                            self.copied_flash.as_deref(),
                            cx.entity().downgrade(),
                            accent,
                            Some(host_menu),
                            Some(0.0),
                            cx,
                        ))
                        .into_any_element()
                });
                div()
                    .w_full()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .group("umsg")
                            .debug_selector(|| "bubble-user".into())
                            // The prompt takes its share of the tile and
                            // closes at the tile's own right air: what was
                            // asked, on the side it came from.
                            .w(relative(PROMPT_FRACTION))
                            .min_w_0()
                            .rounded(px(BUBBLE_RADIUS))
                            .bg(theme::raised())
                            .py(px(BUBBLE_PAD_Y))
                            .px(px(BUBBLE_PAD_X))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .when_some(attachments_el, |bubble, el| bubble.child(el))
                            // the same read-only markdown surface as an
                            // answer; its menu carries the message actions
                            // after Copy / Select all
                            .when_some(text_el, |bubble, el| bubble.child(el))
                            .child({
                                // The meta line carries the prompt's actions as
                                // quiet icons (they appear on hover, like the
                                // copy button always did), then the time. The
                                // same four actions are in the right-click menu;
                                // the icons are what makes them discoverable.
                                let edit_btn = msg_action(
                                    gpui::ElementId::NamedInteger(
                                        "uedit".into(),
                                        TileView::hash(item_id),
                                    ),
                                    "msg-edit",
                                    "umsg",
                                    "icons/icon-edit.svg",
                                    theme::text_muted(),
                                    theme::hairline(),
                                    theme::raised(),
                                    "Edit in input",
                                    fonts,
                                    cx.listener({
                                        let edit = edit.clone();
                                        let text = text.clone();
                                        move |this, _, window, cx| {
                                            edit(window, cx);
                                            // the composer holds the new text,
                                            // and `set_value` emits no Change:
                                            // this view is the one being
                                            // updated, so the mirror is set
                                            // here rather than through an
                                            // `Entity::update`
                                            this.last_field_text = text.to_string();
                                        }
                                    }),
                                );
                                let reprompt_btn = msg_action(
                                    gpui::ElementId::NamedInteger(
                                        "ureprompt".into(),
                                        TileView::hash(item_id),
                                    ),
                                    "msg-reprompt",
                                    "umsg",
                                    "icons/icon-reprompt.svg",
                                    theme::text_muted(),
                                    theme::hairline(),
                                    theme::raised(),
                                    "Re-prompt",
                                    fonts,
                                    cx.listener({
                                        let reprompt = reprompt.clone();
                                        move |_, _, window, cx| reprompt(window, cx)
                                    }),
                                );
                                let fork_btn = msg_action(
                                    gpui::ElementId::NamedInteger(
                                        "ufork".into(),
                                        TileView::hash(item_id),
                                    ),
                                    "msg-fork",
                                    "umsg",
                                    "icons/icon-branch.svg",
                                    theme::text_muted(),
                                    theme::hairline(),
                                    theme::raised(),
                                    "Fork from here",
                                    fonts,
                                    cx.listener({
                                        let fork = fork.clone();
                                        move |_, _, window, cx| fork(window, cx)
                                    }),
                                );
                                // copy stays the last of the group: it is the
                                // one action whose answer is a glyph change,
                                // so it reads best right before the time
                                let copy_btn = msg_action(
                                    gpui::ElementId::NamedInteger(
                                        "ucopy".into(),
                                        TileView::hash(item_id),
                                    ),
                                    "msg-copy",
                                    "umsg",
                                    copy_icon_path,
                                    copy_icon_color,
                                    copy_border,
                                    theme::raised(),
                                    "Copy message",
                                    fonts,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copy_text.to_string(),
                                        ));
                                        this.flash_copied(flash_key.clone(), cx);
                                    }),
                                );
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_0p5()
                                    .child(edit_btn)
                                    .child(reprompt_btn)
                                    .child(fork_btn)
                                    .child(copy_btn)
                                    // The time closes the row on its right
                                    // edge, the way the answer's does: the
                                    // actions lead and the stamp trails, so a
                                    // prompt's line reads as one line rather
                                    // than as icons with a date stuck to them.
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .debug_selector(|| "meta-time-user".into())
                                            .flex_shrink_0()
                                            .text_size(px(fonts.font_micro))
                                            .text_color(theme::text_muted())
                                            .child(time),
                                    )
                            }),
                    )
                    .into_any_element()
            }
            ChatItem::AssistantText {
                text,
                meta_label,
                created_ms,
                ..
            } => {
                let time = crate::store::message_time_label(*created_ms);
                let meta = meta_label.clone();
                // cached, pointer-stable: the kit skips re-parsing unchanged text,
                // and the copy button's string is a refcount, not a fresh copy
                let text = self.md_text(item_id, text);
                let copy_text = text.clone();
                let flash_key = item_id.to_string();
                let flashed = self.copied_flash.as_deref() == Some(item_id);
                let (copy_icon_path, copy_icon_color, copy_border) = if flashed {
                    ("icons/icon-check.svg", theme::accent_ink(), accent)
                } else {
                    (
                        "icons/icon-copy.svg",
                        theme::text_muted(),
                        theme::hairline(),
                    )
                };
                // Three voices, three steps of one ramp: the prompt is the
                // raised fill, a reply to the person the panel, and a
                // subagent's reply the recessed well. A subagent does not
                // answer the person — it works for the parent chat — so its
                // words sit *under* the transcript rather than beside the
                // person's own.
                // The fill is a value, not two branches: the bubble draws with
                // it and the published mark is derived from it, so a probe
                // cannot pass while the colour is wrong.
                let subagent_fill = self.is_subagent_chat;
                let fill = if subagent_fill {
                    theme::well()
                } else {
                    theme::panel()
                };
                let markdown = render_markdown(
                    &self.md_editor(item_id, text, window, cx),
                    fonts.font_body,
                    fonts.icon_medium,
                    item_id.to_string(),
                    self.copied_flash.as_deref(),
                    cx.entity().downgrade(),
                    accent,
                    None,
                    Some(0.0),
                    cx,
                );
                div()
                    .w_full()
                    .flex()
                    .justify_start()
                    .child(
                        div()
                            // The answer takes its share and sits on the
                            // tile's left: what was said, flush to its own
                            // left air.
                            .w(relative(ANSWER_FRACTION))
                            // One key per element, so the subagent's mark rides
                            // the same selector rather than a second call that
                            // would overwrite this one.
                            .debug_selector(|| {
                                if self.is_subagent_chat {
                                    "bubble-subagent".into()
                                } else {
                                    "bubble-assistant".into()
                                }
                            })
                            .min_w_0()
                            .group("amsg")
                            .rounded(px(BUBBLE_RADIUS))
                            // Three voices, three steps of one ramp: the prompt
                            // is the raised fill, a reply to the person the
                            // panel, and a subagent's reply the recessed well.
                            // A subagent does not answer the person — it works
                            // for the parent chat — so its words sit *under*
                            // the transcript rather than beside the person's own.
                            //
                            // The border is the well's; without it the recessed
                            // step reads as a hole in a dark palette and as
                            // nothing at all in a light one.
                            .bg(fill)
                            // The fill is published like the room and the
                            // density are: gpui's test context reads painted
                            // boxes, not styles, so a probe that asserted on
                            // the selector alone would pass with the wrong
                            // colour. This node is the value the bubble
                            // actually draws with.
                            .child(
                                div()
                                    .debug_selector(|| {
                                        if subagent_fill {
                                            "fill-subagent".into()
                                        } else {
                                            "fill-assistant".into()
                                        }
                                    })
                                    .size(px(0.)),
                            )
                            .when(self.is_subagent_chat, |d| {
                                d.border_1().border_color(theme::hairline())
                            })
                            .py(px(BUBBLE_PAD_Y))
                            .px(px(BUBBLE_PAD_X))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .text_size(px(fonts.font_body))
                            .child(
                                div()
                                    .debug_selector(|| "text-assistant".into())
                                    .child(markdown),
                            )
                            .child(
                                // copy button shares the meta line: pinned left,
                                // token flow + time pushed to the right
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id(gpui::ElementId::NamedInteger(
                                                "acopy".into(),
                                                TileView::hash(item_id),
                                            ))
                                            .role(Role::Button)
                                            .aria_label("Copy message")
                                            .cursor_pointer()
                                            .p_0p5()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(copy_border)
                                            .bg(theme::panel())
                                            .opacity(0.)
                                            .group_hover("amsg", |s| s.opacity(1.))
                                            .hover(|s| s.bg(theme::HOVER))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui::ClipboardItem::new_string(
                                                        copy_text.to_string(),
                                                    ),
                                                );
                                                this.flash_copied(flash_key.clone(), cx);
                                            }))
                                            .child(crate::ui::icon(
                                                copy_icon_path,
                                                px(fonts.icon_medium),
                                                copy_icon_color,
                                            )),
                                    )
                                    .child(div().flex_1())
                                    // The token flow is the number a person
                                    // reads once; the timestamp is the one
                                    // they scan for. A compact tile keeps the
                                    // time and drops the counts.
                                    .when(density == TileDensity::Full, |d| {
                                        d.child(
                                            div()
                                                .debug_selector(|| "meta-tokens".into())
                                                .text_size(px(fonts.font_micro))
                                                .text_color(theme::text_muted())
                                                .child(meta),
                                        )
                                    })
                                    .child(
                                        div()
                                            .debug_selector(|| "meta-time-assistant".into())
                                            .text_size(px(fonts.font_micro))
                                            .text_color(theme::text_muted())
                                            .child(time),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            ChatItem::Reasoning { text, .. } => {
                let open = self.expanded.contains(item_id);
                let body = self.md_text(item_id, text);
                let editor = self.md_editor(item_id, body, window, cx);
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(self.fold_header(
                        item_id,
                        "thinking",
                        "fold-reasoning",
                        None,
                        open,
                        fonts,
                        cx,
                    ))
                    .when(open, |d| {
                        d.child(self.fold_body(item_id).child(
                            div().debug_selector(|| "text-reasoning".into()).child(
                                crate::ui::markdown::render_markdown(
                                    &editor,
                                    fonts.font_meta,
                                    fonts.icon_tiny,
                                    item_id.to_string(),
                                    self.copied_flash.as_deref(),
                                    cx.entity().downgrade(),
                                    accent,
                                    None,
                                    Some(0.0),
                                    cx,
                                ),
                            ),
                        ))
                    })
                    .into_any_element()
            }
            ChatItem::Tool(tool) => self.render_tool(item_id, tool, fonts, window, cx),
            ChatItem::Image {
                file_name,
                png,
                created_ms,
                ..
            } => {
                let time = crate::store::message_time_label(*created_ms);
                // decoded once per item; PNG decode on every repaint dominated
                // long transcripts with screenshots
                let render = self.image_for(item_id, png);
                // A picture keeps the column's measure: its band is the card's
                // content width, at most the picture's own height and never
                // over 240. Both sizes are definite, so the element cannot
                // grow past the card the way an intrinsic-size image could;
                // the picture is fitted inside the band, never cropped, and a
                // press opens it at full size.
                let band = render
                    .as_ref()
                    .map(|image| u32::from(image.size(0).height) as f32)
                    .unwrap_or(240.)
                    .clamp(1., 240.);
                let mut image_el: gpui::AnyElement = div().into_any_element();
                if let Some(render) = render {
                    let preview_store = self.store.clone();
                    let preview_name = file_name.clone();
                    let preview_png = png.clone();
                    let a11y_store = preview_store.clone();
                    let a11y_name = preview_name.clone();
                    let a11y_png = preview_png.clone();
                    image_el = div()
                        .id(SharedString::from(format!("image-open-{item_id}")))
                        .debug_selector(|| "image-thumb".into())
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!("Open {file_name} at full size")))
                        .cursor_pointer()
                        .w_full()
                        .h(px(band))
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(move |_, _, cx| {
                            preview_store.update(cx, |store, cx| {
                                store.request_image_preview(
                                    preview_name.clone(),
                                    preview_png.clone(),
                                    cx,
                                )
                            });
                        })
                        // the same press from assistive tech: the band is a
                        // button, so it must answer Click without a pointer
                        .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                            a11y_store.update(cx, |store, cx| {
                                store.request_image_preview(a11y_name.clone(), a11y_png.clone(), cx)
                            });
                        })
                        .child(
                            img(render)
                                .size_full()
                                .object_fit(gpui::ObjectFit::ScaleDown),
                        )
                        .into_any_element();
                }
                let menu_png = png.clone();
                div()
                    .w_full()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .debug_selector(|| "image-card".into())
                            // An image is what the person pasted, so it keeps
                            // the column's measure rather than a width of
                            // its own: a screenshot and the sentence that
                            // asked about it are one column.
                            .w_full()
                            .rounded_lg()
                            .bg(theme::raised())
                            .p_2()
                            // nothing a picture draws may leave the card: the
                            // band already fits it, and the clip keeps a
                            // future size rule honest
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .on_mouse_down(MouseButton::Right, {
                                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                    let (x, y) = this.menu_anchor(event);
                                    this.menu = Some(TileMenu {
                                        items: vec![ContextMenu::CopyImage {
                                            png: menu_png.clone(),
                                        }],
                                        x,
                                        y,
                                    });
                                    cx.notify();
                                })
                            })
                            .child(image_el)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(fonts.font_meta))
                                            .text_color(theme::text_dim())
                                            .child(SharedString::from(file_name.clone())),
                                    )
                                    .child(
                                        div()
                                            .debug_selector(|| "meta-time-image".into())
                                            .text_size(px(fonts.font_micro))
                                            .text_color(theme::text_muted())
                                            .child(time),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            ChatItem::Permission(perm) => {
                self.render_permission(item_id, perm, fonts, accent, density, window, cx)
            }
            ChatItem::Question(question) => {
                self.render_question(item_id, question, fonts, accent, window, cx)
            }
            ChatItem::SystemNote { text, is_error, .. } => {
                if *is_error {
                    div()
                        .w_full()
                        .flex()
                        .child(
                            div()
                                .min_w_0()
                                .w_full()
                                .rounded(px(OFFER_RADIUS))
                                .border_1()
                                .border_color(theme::DANGER)
                                .bg(theme::tint(theme::DANGER))
                                .flex()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .py_2()
                                        .px_3()
                                        .child(
                                            div()
                                                .text_size(px(fonts.font_body))
                                                .text_color(theme::DANGER)
                                                .child(self.transcript_text(
                                                    item_id,
                                                    text,
                                                    "errnote",
                                                    "text-error-note",
                                                    None,
                                                    cx,
                                                )),
                                        ),
                                ),
                        )
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .text_align(gpui::TextAlign::Center)
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_muted())
                        .italic()
                        .py_0p5()
                        .child(self.transcript_text(
                            item_id,
                            text,
                            "sysnote",
                            "text-note",
                            None,
                            cx,
                        ))
                        .into_any_element()
                }
            }
        }
    }

    fn render_tool(
        &mut self,
        item_id: &str,
        tool: &ToolItem,
        fonts: theme::FontTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let diff_key = format!("{item_id}:diff");
        let details_key = format!("{item_id}:details");
        let open_diff = self.expanded.contains(&diff_key);
        let open_details = self.expanded.contains(&details_key);
        let has_diff = tool.has_diff();
        let has_details = tool.has_details();
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        // a control-ish fill, so it takes the ladder's control
                        // radius (6), not an off-ladder 4
                        div()
                            .flex_shrink_0()
                            .rounded(px(6.))
                            .px_1p5()
                            .bg(theme::raised())
                            .text_size(px(fonts.font_mono_meta))
                            .font_family(theme::code_font())
                            .text_color(theme::text())
                            .child(SharedString::from(tool.tool.clone())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text_dim())
                            .truncate()
                            .debug_selector(|| "tool-title".into())
                            // a tool title is a label, not a document: plain
                            // text, no selection menu, no markdown syntax
                            .child(SharedString::from(tool.title.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(fonts.font_meta))
                            .text_color(if tool.is_error {
                                theme::DANGER
                            } else {
                                theme::text_muted()
                            })
                            // a running tool carries the family's spinner; the
                            // word beside it stays when motion is off
                            .when(tool.status == ToolStatus::Running, |d| {
                                d.child(tip(
                                    div()
                                        .id(format!("tool-spin-status-{item_id}"))
                                        .role(Role::Status)
                                        .aria_label("Running tool")
                                        .flex()
                                        .items_center()
                                        .child(motion::spinner(
                                            gpui::ElementId::Name(
                                                format!("tool-spin-{item_id}").into(),
                                            ),
                                            "icons/icon-spinner.svg",
                                            px(fonts.icon_tiny),
                                            theme::BEHIND,
                                        )),
                                    "Running tool",
                                ))
                            })
                            // the transcript is prose: "completed" is the
                            // word it says to the harness, not to a person
                            .child(SharedString::from(tool.status.as_word())),
                    ),
            )
            .when(tool.is_error && !tool.error_preview.is_empty(), |d| {
                d.child(
                    div()
                        .min_w_0()
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::DANGER)
                        .truncate()
                        .child(SharedString::from(tool.error_preview.clone())),
                )
            })
            .when(has_diff, |d| {
                d.child(self.fold_header(
                    &diff_key,
                    "Changes",
                    "fold-tool-diff",
                    Some((
                        tool.numstat.as_ref().map(|n| n.additions).unwrap_or(0),
                        tool.numstat.as_ref().map(|n| n.deletions).unwrap_or(0),
                    )),
                    open_diff,
                    fonts,
                    cx,
                ))
                .when(open_diff, |d| {
                    let body = self.fold_diff_body(
                        &diff_key,
                        tool.diff.as_deref().unwrap_or(""),
                        Some(&tool.file_path),
                        fonts,
                        window,
                        cx,
                    );
                    d.child(text_menu::attach(
                        gpui::ElementId::Name(format!("tool-diff-menu-{item_id}").into()),
                        body,
                        text_menu::focus(cx),
                        // the window answers Ctrl+C for the read-only
                        // selection, so the Copy row prints the key
                        Some("Ctrl C".into()),
                    ))
                })
            })
            .when(has_details, |d| {
                let header = self.fold_header(
                    &details_key,
                    "details",
                    "fold-tool-details",
                    None,
                    open_details,
                    fonts,
                    cx,
                );
                d.child(header).when(open_details, |d| {
                    let body = self.fold_body(&details_key).flex().flex_col().gap_2p5();
                    let body = body
                        .when(!tool.details.input.is_empty(), |d| {
                            d.child(self.detail_section(
                                &format!("{item_id}:input"),
                                "input",
                                &tool.details.input,
                                theme::text_dim(),
                                sniff_lang(&tool.details.input),
                                fonts,
                                window,
                                cx,
                            ))
                        })
                        .when(!tool.details.output.is_empty(), |d| {
                            d.child(self.detail_section(
                                &format!("{item_id}:output"),
                                "output",
                                &tool.details.output,
                                theme::text_dim(),
                                sniff_lang(&tool.details.output),
                                fonts,
                                window,
                                cx,
                            ))
                        })
                        .when(!tool.details.error.is_empty(), |d| {
                            d.child(self.detail_section(
                                &format!("{item_id}:error"),
                                "error",
                                &tool.details.error,
                                theme::DANGER,
                                None,
                                fonts,
                                window,
                                cx,
                            ))
                        });
                    d.child(body)
                })
            })
            .into_any_element()
    }

    /// One labeled block inside the details fold: small faint label over the
    /// body. Structured payloads (sniffed JSON) and arbitrary text render as
    /// line-numbered code; error payloads keep the plain red block.
    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI render helper: self + cx are structural, the rest are one render's inputs"
    )]
    fn detail_section(
        &mut self,
        cache_key: &str,
        label: &str,
        text: &str,
        color: gpui::Rgba,
        lang: Option<&'static str>,
        fonts: theme::FontTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(fonts.font_meta))
                    .text_color(theme::text_muted())
                    .child(SharedString::from(label.to_string())),
            )
            .child(match lang {
                Some(lang) => div()
                    .rounded_md()
                    .bg(theme::raised())
                    .p_2()
                    .child(render_code(
                        text,
                        Some(lang),
                        color,
                        fonts.font_meta,
                        window,
                        cx,
                    )),
                None => div()
                    .rounded_md()
                    .bg(theme::raised())
                    .p_2()
                    .text_size(px(fonts.font_meta))
                    .font_family(theme::code_font())
                    .text_color(color)
                    .child(self.transcript_text(
                        cache_key,
                        text,
                        "tooldetails",
                        "text-tool-details",
                        None,
                        cx,
                    )),
            })
            .into_any_element()
    }

    /// A run of ≥2 consecutive tool calls collapses into one disclosure row so
    /// a queued turn reads as one line instead of a wall of pending chips.
    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI render helper: self + cx are structural, the rest are one render's inputs"
    )]
    fn render_tool_group(
        &mut self,
        run: &[(&str, Arc<ChatItem>)],
        group_key: &str,
        open: bool,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut adds = 0i64;
        let mut dels = 0i64;
        let mut running = 0usize;
        let mut pending = 0usize;
        let mut failed = 0usize;
        for (_, item) in run {
            let ChatItem::Tool(tool) = item.as_ref() else {
                continue;
            };
            if tool.is_running() {
                running += 1;
            } else if tool.status == ToolStatus::Pending {
                pending += 1;
            }
            if tool.is_error {
                failed += 1;
            }
            if let Some(n) = &tool.numstat {
                adds += n.additions;
                dels += n.deletions;
            }
        }
        let state_word = if running > 0 {
            "running".to_string()
        } else if pending > 0 {
            format!("{pending} waiting")
        } else if failed > 0 {
            format!("{failed} failed")
        } else {
            "done".to_string()
        };
        // "1 tool calls" was the row for the commonest case of all
        let calls = if run.len() == 1 {
            "1 tool call".to_string()
        } else {
            format!("{} tool calls", run.len())
        };
        let label = format!("{calls} · {state_word}");
        let numstat = (adds > 0 || dels > 0).then_some((adds, dels));
        let mut group = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.fold_header(
                group_key,
                &label,
                "fold-tool-group",
                numstat,
                open,
                fonts,
                cx,
            ));
        if open {
            let mut body = self.fold_body(group_key).flex().flex_col().gap_1();
            for (member_id, member) in run {
                body = body.child(self.render_item(
                    member_id,
                    member.as_ref(),
                    fonts,
                    accent,
                    self.density,
                    window,
                    cx,
                ));
            }
            group = group.child(body);
        }
        group.into_any_element()
    }

    /// A disclosure row: chevron + label, full row is the click target.
    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI render helper: self + cx are structural, the rest are one fold row's inputs"
    )]
    fn fold_header(
        &self,
        key: &str,
        label: &str,
        selector: &'static str,
        numstat: Option<(i64, i64)>,
        open: bool,
        fonts: theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key = key.to_string();
        let label = label.to_string();
        div()
            .id(gpui::ElementId::NamedInteger(
                "fold".into(),
                Self::hash(key.as_str()),
            ))
            .debug_selector(move || selector.into())
            .role(Role::Button)
            .aria_label(SharedString::from(label.clone()))
            .aria_expanded(open)
            .flex()
            .items_center()
            .gap_1p5()
            .px_1()
            .py_0p5()
            .rounded(px(6.))
            .hover(|s| s.bg(theme::raised()))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                if open {
                    this.expanded.remove(&key);
                    if key.starts_with("toolgroup:") {
                        this.expanded.insert(folded_key(&key));
                    }
                    // a closed fold's body is gone; its offset would only
                    // reopen at a stale position, so the handle goes with it
                    this.fold_scrolls.remove(&key);
                    // the patch's viewport state goes with the body: a folded
                    // diff must reopen at the top, not at a stale offset
                    this.diff_scrolls.remove(&key);
                } else {
                    this.expanded.insert(key.clone());
                    this.expanded.remove(&folded_key(&key));
                    // the body grows below the header — stop pinning to the
                    // tail or the expanded content lands above the viewport
                    this.list_state.pause_following_tail();
                }
                this.fold_rev = this.fold_rev.wrapping_add(1);
                cx.notify();
            }))
            .child(crate::ui::icon(
                if open {
                    "icons/icon-chevron-down.svg"
                } else {
                    "icons/icon-chevron-right.svg"
                },
                px(fonts.icon_tiny),
                theme::text_muted(),
            ))
            .child(
                div()
                    .text_size(px(fonts.font_meta))
                    .text_color(theme::text_dim())
                    .child(label),
            )
            .when_some(numstat, |d, (adds, dels)| {
                d.when(adds > 0 || dels > 0, |d| {
                    d.child(
                        div()
                            .font_family(theme::code_font())
                            .text_size(px(fonts.font_mono_meta))
                            .text_color(theme::ADD)
                            .child(format!("+{adds}")),
                    )
                    .child(
                        div()
                            .font_family(theme::code_font())
                            .text_size(px(fonts.font_mono_meta))
                            .text_color(theme::DEL)
                            .child(format!("−{dels}")),
                    )
                })
            })
            .into_any_element()
    }

    /// A permission card: the ask, its detail, the patch, and the answers.
    ///
    /// `density` is the pane's, not the card's: the answers sit on one wrapped
    /// row, and at `Narrow` that row can hold two buttons rather than three.
    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI render helper: self + cx are structural, the rest are one render's inputs"
    )]
    fn render_permission(
        &mut self,
        item_id: &str,
        perm: &crate::store::PermissionItem,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        density: TileDensity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let diff_key = format!("{item_id}:diff");
        let open_diff = self.expanded.contains(&diff_key);
        // A patch takes the tile, not the answer's column: a diff line spends
        // its width on a gutter, a sign and the code, and the card's own share
        // of a narrow pane leaves too little for the three. Only while the fold
        // is open, so the ask above it keeps the column every other row keeps.
        let wide = open_diff && self.wide_folds.contains(&diff_key);
        let on_accent = self.store.read(cx).accent.on;
        let pending = perm.is_pending();
        div()
            .w_full()
            .flex()
            .child(
                div()
                    .debug_selector(|| "permission-card".into())
                    .min_w_0()
                    // The row's column already carries the share, so a card
                    // fills it or takes the whole tile — it never applies a
                    // second fraction of its own, which would nest the two.
                    .when(wide, |d| d.w_full())
                    .when(!wide, |d| d.w_full())
                    .rounded(px(OFFER_RADIUS))
                    .border_1()
                    .border_color(if pending {
                        theme::CHANGES
                    } else {
                        theme::hairline()
                    })
                    .bg(theme::panel())
                    .overflow_hidden()
                    .flex()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .py_3()
                            .px_3p5()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(crate::ui::icon(
                                        "icons/icon-shield.svg",
                                        px(fonts.icon_small),
                                        if pending {
                                            theme::CHANGES
                                        } else {
                                            theme::text_muted()
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(fonts.font_body))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if pending {
                                                theme::CHANGES
                                            } else {
                                                theme::text_dim()
                                            })
                                            .child(SharedString::from(perm.kind.clone())),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(fonts.font_mono_meta))
                                    .font_family(theme::code_font())
                                    .text_color(theme::text_dim())
                                    .child(SharedString::from(perm.detail.clone())),
                            )
                            .when(perm.has_diff(), |d| {
                                d.child(self.diff_fold_header(
                                    &diff_key,
                                    "View diff",
                                    "fold-permission-diff",
                                    open_diff,
                                    fonts,
                                    cx,
                                ))
                                .when(open_diff, |d| {
                                    let body = self.fold_diff_body(
                                        &diff_key,
                                        perm.diff.as_deref().unwrap_or(""),
                                        None,
                                        fonts,
                                        window,
                                        cx,
                                    );
                                    d.child(text_menu::attach(
                                        gpui::ElementId::Name(
                                            format!("perm-diff-menu-{}", perm.id).into(),
                                        ),
                                        body,
                                        text_menu::focus(cx),
                                        Some("Ctrl C".into()),
                                    ))
                                })
                            })
                            .when(perm.is_pending(), |d| {
                                let id = perm.id.clone();
                                let store = self.store.clone();
                                let auto_text = if perm.has_auto_countdown() {
                                    perm.auto_countdown_text()
                                } else {
                                    Default::default()
                                };
                                d.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .pt_1()
                                        // Each in a named box: the kit's
                                        // button takes no selector of its own,
                                        // and a probe has to tell the three
                                        // answers apart.
                                        .child(answer_button(
                                            "answer-allow",
                                            crate::ui::button(
                                                gpui::ElementId::Name(
                                                    format!("perm-allow-{id}").into(),
                                                ),
                                                "Allow",
                                                BtnKind::Primary(on_accent),
                                                accent,
                                                fonts.font_control,
                                                true,
                                                {
                                                    let store = store.clone();
                                                    let id = id.clone();
                                                    move |_, _, cx| {
                                                        store.update(cx, |s, cx| {
                                                            s.respond_permission(
                                                                &id, "once", false, cx,
                                                            )
                                                        });
                                                    }
                                                },
                                            ),
                                        ))
                                        // *Always* is the convenience answer;
                                        // a card narrow enough has to spend
                                        // its row on the two it must collect
                                        .when(density.offer_always(), |d| {
                                            d.child(answer_button(
                                                "answer-always",
                                                crate::ui::button(
                                                    gpui::ElementId::Name(
                                                        format!("perm-always-{id}").into(),
                                                    ),
                                                    "Always",
                                                    BtnKind::Chip,
                                                    accent,
                                                    fonts.font_control,
                                                    true,
                                                    {
                                                        let store = store.clone();
                                                        let id = id.clone();
                                                        move |_, _, cx| {
                                                            store.update(cx, |s, cx| {
                                                                s.respond_permission(
                                                                    &id, "always", false, cx,
                                                                )
                                                            });
                                                        }
                                                    },
                                                ),
                                            ))
                                        })
                                        .child(answer_button(
                                            "answer-deny",
                                            crate::ui::button(
                                                gpui::ElementId::Name(
                                                    format!("perm-deny-{id}").into(),
                                                ),
                                                "Deny",
                                                BtnKind::Chip,
                                                accent,
                                                fonts.font_control,
                                                true,
                                                {
                                                    let store = store.clone();
                                                    let id = id.clone();
                                                    move |_, _, cx| {
                                                        store.update(cx, |s, cx| {
                                                            s.respond_permission(
                                                                &id, "reject", false, cx,
                                                            )
                                                        });
                                                    }
                                                },
                                            ),
                                        ))
                                        .when(!auto_text.is_empty(), |d| {
                                            d.child(
                                                div()
                                                    .text_size(px(fonts.font_meta))
                                                    .text_color(theme::text_muted())
                                                    .child(auto_text),
                                            )
                                        }),
                                )
                            })
                            .when(!perm.is_pending(), |d| {
                                d.child(
                                    div()
                                        .italic()
                                        .text_size(px(fonts.font_meta))
                                        .text_color(theme::text_dim())
                                        .child(SharedString::from(
                                            perm.answer.clone().unwrap_or_default(),
                                        )),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_question(
        &mut self,
        item_id: &str,
        question: &crate::store::QuestionItem,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let pending = question.is_pending();
        let on_accent = self.store.read(cx).accent.on;
        let mut card = div().flex().flex_col().gap_1p5().flex_1().min_w_0();
        if pending {
            let store = self.store.clone();
            let id = question.id.clone();
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(crate::ui::icon(
                        "icons/icon-chat-outline.svg",
                        px(fonts.icon_small),
                        theme::CHANGES,
                    ))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::CHANGES)
                            .child("question"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_muted())
                            .truncate()
                            .child("pick an answer for each question"),
                    )
                    .child(
                        div()
                            .id(gpui::ElementId::NamedInteger(
                                "dismiss".into(),
                                Self::hash(&id),
                            ))
                            .role(Role::Button)
                            .aria_label("Dismiss question")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .p_1()
                            .rounded(px(4.))
                            .hover(|s| s.bg(theme::raised()))
                            .on_click({
                                let id = id.clone();
                                move |_, _, cx| {
                                    store.update(cx, |s, cx| s.dismiss_question(&id, cx));
                                }
                            })
                            .child(crate::ui::icon(
                                "icons/icon-close.svg",
                                px(fonts.icon_small),
                                theme::text_dim(),
                            )),
                    ),
            );
        }
        for (qi, entry) in question.questions.iter().enumerate() {
            card = card.child(self.render_question_entry(
                self.key.clone(),
                item_id,
                question,
                qi,
                entry,
                fonts,
                accent,
                window,
                cx,
            ));
        }
        if pending {
            let id = question.id.clone();
            let can_submit = question.can_submit();
            let store = self.store.clone();
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_1()
                    .child(crate::ui::button(
                        gpui::ElementId::NamedInteger("answer".into(), Self::hash(&id)),
                        "Answer",
                        BtnKind::Primary(on_accent),
                        accent,
                        fonts.font_control,
                        can_submit,
                        {
                            let store = store.clone();
                            let id = id.clone();
                            move |_, _, cx| {
                                if can_submit {
                                    store.update(cx, |s, cx| s.submit_question(&id, cx));
                                }
                            }
                        },
                    )),
            );
        } else if let Some(resolution) = &question.resolution {
            let key = format!("{item_id}:res");
            let body = self.md_text(&key, resolution);
            let editor = self.md_editor(&key, body, window, cx);
            card = card.child(
                div()
                    .debug_selector(|| "text-question-resolution".into())
                    .child(render_markdown(
                        &editor,
                        fonts.font_body,
                        fonts.icon_tiny,
                        key,
                        self.copied_flash.as_deref(),
                        cx.entity().downgrade(),
                        accent,
                        None,
                        Some(0.0),
                        cx,
                    )),
            );
        }
        div()
            .w_full()
            .flex()
            .child(
                div()
                    .debug_selector(|| "question-card".into())
                    .min_w_0()
                    .w_full()
                    .rounded(px(OFFER_RADIUS))
                    .border_1()
                    .border_color(if pending {
                        theme::CHANGES
                    } else {
                        theme::hairline()
                    })
                    .bg(theme::panel())
                    .py_3()
                    .px_3p5()
                    .flex()
                    .child(card),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_question_entry(
        &mut self,
        this_tile_key: String,
        item_id: &str,
        question: &crate::store::QuestionItem,
        qi: usize,
        entry: &QuestionEntry,
        fonts: theme::FontTokens,
        accent: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let input_key = format!("{}#{qi}", question.id);
        // custom-answer field, created lazily as its own leaf view: typing
        // must not re-render the transcript (see QuestionField below)
        if let std::collections::hash_map::Entry::Vacant(slot) =
            self.question_inputs.entry(input_key.clone())
        {
            let store = self.store.clone();
            let qid = question.id.clone();
            let this_key = self.key.clone();
            let tile = cx.entity();
            // A chat closed and opened again still holds what was typed: show
            // it, or Answer would send text nobody sees.
            let typed = entry.custom_text.clone();
            let field = cx.new(|cx| {
                let filled = !typed.trim().is_empty();
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("custom answer…")
                        .default_value(typed)
                });
                cx.subscribe(
                    &state,
                    move |this: &mut QuestionField, field, event: &InputEvent, cx| {
                        if !matches!(event, InputEvent::Change) {
                            return;
                        }
                        let text = field.read(cx).value().to_string();
                        let filled = !text.trim().is_empty();
                        let flip = filled != this.filled;
                        this.filled = filled;
                        let store = this.store.clone();
                        let tile_key = this.tile_key.clone();
                        let question_id = this.question_id.clone();
                        let qi = this.qi;
                        store.update(cx, move |s, _| {
                            s.set_question_custom(&tile_key, &question_id, qi, text)
                        });
                        if flip {
                            // the Answer button's can_submit only moves when some
                            // entry's filled state flips; every other keystroke
                            // stays inside this leaf
                            this.tile.update(cx, |_, cx| cx.notify());
                        }
                    },
                )
                .detach();
                QuestionField {
                    state,
                    store,
                    tile,
                    tile_key: this_key,
                    question_id: qid,
                    qi,
                    filled,
                }
            });
            slot.insert(field);
        }
        let field = self.question_inputs.get(&input_key).cloned().unwrap();
        let entry_locked = entry.locked;
        let question_key = format!("{item_id}#{qi}");
        let question_body = self.md_text(&question_key, &entry.question);
        let question_editor = self.md_editor(&question_key, question_body, window, cx);
        let mut column = div().flex().flex_col().gap_1().pb_1();
        column = column
            .when(!entry.header.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(fonts.font_meta))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .child(SharedString::from(entry.header.clone())),
                )
            })
            .child(
                div()
                    .debug_selector(|| "text-question".into())
                    .child(render_markdown(
                        &question_editor,
                        fonts.font_body,
                        fonts.icon_tiny,
                        question_key,
                        self.copied_flash.as_deref(),
                        cx.entity().downgrade(),
                        accent,
                        None,
                        Some(0.0),
                        cx,
                    )),
            );
        for (oi, option) in entry.options.iter().enumerate() {
            let store = self.store.clone();
            let qid = question.id.clone();
            let this_key2 = this_tile_key.clone();
            let is_multi = entry.multiple;
            let selected = option.is_selected;
            let label = option.label.clone();
            let description = option.description.clone();
            column = column.child(
                div()
                    .id(gpui::ElementId::NamedInteger(
                        "qopt".into(),
                        Self::hash(&format!("{item_id}:{qi}:{oi}")),
                    ))
                    // Published for the probe that drives a real press: the
                    // row's own selector, so a click can be aimed at the drawn
                    // row rather than at a coordinate guessed from the card.
                    .debug_selector(move || format!("question-option-{qi}-{oi}"))
                    .role(if is_multi {
                        Role::CheckBox
                    } else {
                        Role::RadioButton
                    })
                    .aria_label(SharedString::from(format!(
                        "{} — {}",
                        entry
                            .question
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(60)
                            .collect::<String>(),
                        option.label
                    )))
                    .aria_toggled(if selected {
                        Toggled::True
                    } else {
                        Toggled::False
                    })
                    .w_full()
                    .flex()
                    .items_start()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme::line_strong())
                    .when(selected, |d| d.bg(theme::raised()))
                    .when(!selected, |d| d.hover(|s| s.bg(theme::raised())))
                    .cursor_pointer()
                    .when(!entry_locked, |d| {
                        d.on_click({
                            let store = store.clone();
                            let qid = qid.clone();
                            move |_, _, cx| {
                                store.update(cx, |s, cx| {
                                    s.toggle_question_option(
                                        &this_key2, &qid, qi, oi, is_multi, cx,
                                    );
                                });
                            }
                        })
                    })
                    .child(
                        // marker: checkbox for multi, radio for single
                        if is_multi {
                            if selected {
                                div()
                                    .size(px(15.))
                                    .mt_1()
                                    .rounded(px(4.))
                                    .bg(accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(crate::ui::icon(
                                        "icons/icon-check.svg",
                                        px(fonts.icon_tiny),
                                        warpui_kit_core::palette::on_accent(),
                                    ))
                                    .into_any_element()
                            } else {
                                div()
                                    .size(px(15.))
                                    .mt_1()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(theme::line_strong())
                                    .into_any_element()
                            }
                        } else if selected {
                            crate::ui::icon(
                                "icons/icon-check.svg",
                                px(fonts.icon_small),
                                theme::accent_ink(),
                            )
                            .into_any_element()
                        } else {
                            div()
                                .size(px(15.))
                                .mt_0p5()
                                .rounded_full()
                                .border_1()
                                .border_color(theme::line_strong())
                                .into_any_element()
                        },
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(fonts.font_body))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child(SharedString::from(label)),
                            )
                            .when(!description.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_size(px(fonts.font_meta))
                                        .text_color(theme::text_muted())
                                        .child(SharedString::from(description)),
                                )
                            }),
                    ),
            );
        }
        if !entry_locked {
            column = column.child(div().px_1().child(field));
        }
        column.into_any_element()
    }

    pub fn hash(s: &str) -> u64 {
        let mut hash: u64 = 5381;
        for b in s.as_bytes() {
            hash = hash.wrapping_mul(33) ^ *b as u64;
        }
        hash
    }
}

/// Everything one render pass needs from the store, snapshotted up front so
/// the store borrow is released before the element tree is built.
struct TileSnap {
    fonts: theme::FontTokens,
    accent: gpui::Rgba,
    accent_text: gpui::Rgba,
    input: String,
    /// The chat's run is live: what the composer's Stop button reads, because a
    /// card that waits on a person still has a turn to abort.
    is_busy: bool,
    /// The run is live and nothing waits on a person: what the beat and the
    /// head's `Running` word read. `is_busy` is the wider truth on purpose —
    /// aborting a paused turn is a real move, animating one is not.
    working: bool,
    is_connected: bool,
    /// The composer's prompt optimizer has a run in flight for this tile.
    prompt_optimizing: bool,
    /// The optimizer's master switch in Settings: off hides the wand.
    prompt_optimizer_enabled: bool,
    /// The wand can start an optimization now: draft present, connected and
    /// an optimizer model selected in Settings.
    prompt_optimize_ready: bool,
    /// The wand's tooltip: the target when ready, or the reason it is not.
    prompt_optimize_tooltip: String,
    /// The composer still holds the last optimizer rewrite, so its slot offers
    /// one-click undo instead of the wand.
    prompt_optimize_undo: bool,
    is_reconnecting: bool,
    /// The event stream has no live connection: the head says so even when the
    /// server answers its health poll, which is exactly the frozen case.
    is_stream_down: bool,
    is_focused: bool,
    title: String,
    /// The chat's workspace name, the head's second line (concept 1's
    /// `.tile-ws`). Empty for a chat whose session has no workspace yet.
    workspace: String,
    /// The branch checked out for an ordinary repository workspace, drawn
    /// beside the workspace name. None for a worktree (the worktree line
    /// carries its own branch), a plain folder, or a pending probe.
    workspace_branch: Option<String>,
    /// The linked worktree the chat runs in, when it is one; the head's second
    /// line names this instead of the workspace name.
    worktree: Option<WorktreeIdentity>,
    ctx: String,
    ctx_frac: f32,
    has_ctx: bool,
    /// Transcript rows, built with the fold state applied: a tool run is one
    /// row when it is longer than one call. `None` when the last render's rows
    /// still describe the tile.
    rows: Option<Vec<Row>>,
    queue_keys: Vec<usize>,
    queue: Vec<crate::store::QueueEntry>,
    attachments: Vec<crate::store::AttachmentItem>,
    has_queue: bool,
    has_messages: bool,
    /// Another app runs this chat: it is followed here, never prompted.
    watched: bool,
    has_variants: bool,
    selected_variant: String,
    selected_model_short: String,
    selected_agent: String,
    has_agents: bool,
    /// Backend of this chat: label for the harness pill, disabled once the
    /// session exists (a chat is bound to the server it was created on).
    harness: HarnessId,
    harness_label: &'static str,
    /// Only one harness is enabled and this tile runs on it: the composer
    /// omits the redundant harness name and selector pill.
    harness_name_hidden: bool,
    harness_locked: bool,
    has_tasks_or_agents: bool,
    tasks: Vec<crate::store::TaskItem>,
    tile_agents: Vec<crate::store::RunningAgentItem>,
    multiple_workspaces: bool,
    /// What this chat waits on, if a person has to answer it, and how many
    /// cards are waiting behind the newest one.
    waiting: Option<(&'static str, usize)>,
    /// When this chat last moved, for the head's age mark. 0 for a draft.
    last_activity_ms: i64,
    density: TileDensity,
    /// The same measure on the tile's height.
    room: TileRoom,
    overlay_epoch: u64,
    allow_on: bool,
    /// MCP toggle: any servers configured for the tile's workspace, and
    /// whether the toggle currently keeps them enabled
    has_mcp: bool,
    mcp_on: bool,
    /// Worktree controls: the toggle is offered on a draft in a repository
    /// and dims once the choice is spent; a missing checkout keeps a restore.
    worktree_visible: bool,
    worktree_on: bool,
    /// The choice is spent: the toggle dims and ignores clicks.
    worktree_locked: bool,
    worktree_creating: bool,
    /// The checkout's folder is gone: the composer offers a restore.
    worktree_missing: bool,
    spring_seq: u64,
}

impl TileView {
    /// The transcript's arrow keys scroll the list. A message is not a
    /// selectable row, so there is no cursor here: selection belongs to the
    /// text inside a message.
    fn handle_transcript_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.modifiers.modified() {
            return false;
        }
        let Some(key) = list_nav::list_key(event) else {
            return false;
        };
        let line = px((self.last_font_body.max(14.) * 1.6).max(20.));
        match key {
            list_nav::ListKey::Up => self.list_state.scroll_by(-line),
            list_nav::ListKey::Down => self.list_state.scroll_by(line),
            list_nav::ListKey::PageUp => self.list_state.scroll_by(-(line * 10.)),
            list_nav::ListKey::PageDown => self.list_state.scroll_by(line * 10.),
            list_nav::ListKey::Home => self.list_state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            }),
            list_nav::ListKey::End => {
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
            }
            list_nav::ListKey::Left
            | list_nav::ListKey::Right
            | list_nav::ListKey::Enter
            | list_nav::ListKey::Menu => return false,
        }
        cx.notify();
        true
    }

    /// Header row: close, busy pulse, title, state, then the right cluster —
    /// reconnecting pill, tasks/agents toggle, and the context readout last.
    fn render_header(&mut self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let close_store = self.store.clone();
        let close_key = self.key.clone();

        // The right cluster may give up width at the narrowest panes, but the
        // context readout is its last child and truncates in place: the
        // running state or the tasks toggle must never push it off the tile.
        let mut header_right = div()
            .flex_shrink_1()
            .min_w_0()
            .flex()
            .items_center()
            .justify_end()
            .gap_1p5();
        // stream-status pill: amber while this tile's workspace pump retries
        // its event stream, salmon once it has no live connection at all. The
        // health poll can still answer ready in that state, so the head is
        // where a dead stream has to say so — the word is not optional.
        if snap.is_stream_down || snap.is_reconnecting {
            let (ink, word, detail) = if snap.is_stream_down {
                (
                    theme::DANGER,
                    "stream down",
                    "Event stream is down — reconnecting at the slow interval.",
                )
            } else {
                (theme::WARN, "reconnecting", "Connection lost — retrying…")
            };
            header_right = header_right.child(
                tip(
                    div()
                        .id("reconnect-pill")
                        .role(Role::Status)
                        .aria_label(detail)
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .px_2()
                        .py_1()
                        .rounded_lg()
                        .bg(theme::tint(ink)),
                    detail,
                )
                .child(div().size(px(5.)).rounded_full().bg(ink).flex_shrink_0())
                .child(
                    div()
                        .text_size(px(fonts.font_meta))
                        .text_color(ink)
                        .child(word),
                ),
            );
        }
        // the context readout: the ring and its numbers, pinned as the tile's
        // rightmost fact — independent of the running state and of whether
        // the tasks/agents toggle is present
        let readout_text = context_readout_text(&snap.ctx, snap.density);
        let readout = div()
            .flex()
            .flex_shrink_1()
            .min_w_0()
            .items_center()
            .gap_1p5()
            .when(snap.has_ctx, |d| {
                d.child(context_ring(snap.ctx_frac)).child(
                    div()
                        .flex_shrink_1()
                        .min_w_0()
                        .max_w(px(180.))
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_dim())
                        .truncate()
                        .child(SharedString::from(readout_text.to_string())),
                )
            });
        if snap.has_tasks_or_agents {
            header_right = header_right.child(
                tip(
                    div()
                        .id("tasks-btn")
                        .debug_selector(|| "tile-flyout-toggle".into())
                        .role(Role::Button)
                        .aria_label("Tasks & agents")
                        .aria_expanded(self.flyout_open)
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.flyout_open {
                                this.claim_overlay(cx);
                            }
                            this.flyout_open = !this.flyout_open;
                            cx.notify();
                        })),
                    "Tasks & agents",
                )
                .child(crate::ui::icon(
                    "icons/icon-task.svg",
                    px(fonts.icon_small),
                    theme::text_dim(),
                )),
            );
        }
        // The readout is always the cluster's last child: the running state,
        // the reconnect pill and the tasks toggle sit to its left and yield
        // their room first, so the context size stays at the far right.
        if snap.has_ctx {
            header_right = header_right.child(
                tip(
                    div()
                        .id("ctx-readout")
                        .debug_selector(|| "ctx-readout".into())
                        .role(Role::Label)
                        .aria_label(SharedString::from(format!("Context used: {}", snap.ctx)))
                        .flex_shrink_1()
                        .min_w_0()
                        .px_1p5(),
                    format!("Context used: {}", snap.ctx),
                )
                .child(readout),
            );
        }

        // A running chat always carries a word, at every density: the family
        // rule is "never motion alone", and a tooltip is not a visible word.
        // The tight row is one word narrower, which is why the word is short.
        let state = snap
            .waiting
            .map(|(word, pending)| (word, pending, true))
            .or(snap.working.then_some(("Running", 0, false)));

        let head_line: Option<gpui::AnyElement> = if let Some(worktree) = snap.worktree.clone() {
            let copied = self.copied_flash.as_deref() == Some(WORKTREE_COPY_KEY);
            let tooltip = if copied {
                "Worktree path copied".to_string()
            } else {
                format!("Copy worktree path: {}", worktree.path)
            };
            let aria = format!(
                "Worktree {} in {}. Copy the worktree path.",
                worktree.branch, worktree.repo
            );
            let path = worktree.path.clone();
            let flash_key = WORKTREE_COPY_KEY.to_string();
            let id =
                gpui::ElementId::NamedInteger("tile-worktree".into(), TileView::hash(&self.key));
            let (icon_path, icon_color) = if copied {
                ("icons/icon-check.svg", theme::accent_ink())
            } else {
                ("icons/icon-branch.svg", theme::BRANCH)
            };
            Some(
                tip(
                    div()
                        .id(id)
                        .debug_selector(|| "tile-worktree".into())
                        .role(Role::Button)
                        .aria_label(SharedString::from(aria))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .px_1()
                        .py_0p5()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(path.clone()));
                            this.flash_copied(flash_key.clone(), cx);
                        })),
                    tooltip,
                )
                .child(crate::ui::icon(icon_path, px(fonts.icon_tiny), icon_color))
                .child(
                    div()
                        .debug_selector(|| "tile-worktree-repo".into())
                        .flex_shrink(100.)
                        .min_w_0()
                        .truncate()
                        .font_family(theme::code_font())
                        .text_size(px(fonts.font_micro))
                        .text_color(theme::text_muted())
                        .child(SharedString::from(worktree.repo.clone())),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(theme::code_font())
                        .text_size(px(fonts.font_micro))
                        .text_color(theme::text_dim())
                        .child("›"),
                )
                .child(
                    div()
                        .debug_selector(|| "tile-worktree-word".into())
                        .flex_shrink_0()
                        .font_family(theme::code_font())
                        .text_size(px(fonts.font_micro))
                        .text_color(theme::text_dim())
                        .child("worktree"),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(theme::code_font())
                        .text_size(px(fonts.font_micro))
                        .text_color(theme::text_dim())
                        .child("·"),
                )
                .child(
                    div()
                        .debug_selector(|| "tile-worktree-branch".into())
                        .flex_shrink(1.)
                        .min_w_0()
                        .truncate()
                        .font_family(theme::code_font())
                        .text_size(px(fonts.font_micro))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(SharedString::from(worktree.branch.clone())),
                )
                .when(copied, |d| {
                    d.child(
                        div()
                            .debug_selector(|| "tile-worktree-copied".into())
                            .size(px(0.)),
                    )
                })
                .into_any_element(),
            )
        } else if !snap.workspace.is_empty() {
            let branch = snap
                .workspace_branch
                .as_deref()
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_string);
            let mut line = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap_1()
                .font_family(theme::code_font())
                .text_size(px(fonts.font_micro))
                .child(
                    div()
                        .debug_selector(|| "tile-workspace-name".into())
                        // The repository yields to its branch, the way the
                        // worktree line's repo yields to `worktree · branch`.
                        .flex_shrink(100.)
                        .min_w_0()
                        .truncate()
                        .text_color(theme::text_muted())
                        .child(SharedString::from(snap.workspace.clone())),
                );
            if let Some(branch) = branch {
                line = line
                    .child(
                        div()
                            .debug_selector(|| "tile-workspace-sep".into())
                            .flex_shrink_0()
                            .text_color(theme::text_dim())
                            .child("·"),
                    )
                    .child(
                        div()
                            .debug_selector(|| "tile-workspace-branch".into())
                            .flex_shrink_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme::text())
                            .child(SharedString::from(branch)),
                    );
            }
            Some(line.into_any_element())
        } else {
            None
        };

        div()
            .debug_selector(|| "tile-head".into())
            // The head publishes the room it drew at, so a probe reads the
            // ladder the window handed this pane instead of guessing it. It is
            // its own zero-size node: `debug_selector` stores one key per
            // element, so a second call on the head would replace "tile-head".
            .child(
                div()
                    .debug_selector(move || format!("tile-room-{:?}", snap.room))
                    .size(px(0.)),
            )
            .child(
                div()
                    .debug_selector(move || format!("tile-density-{:?}", snap.density))
                    .size(px(0.)),
            )
            .flex_shrink_0()
            // The room a pane has is a fact of its box: a short one gives the
            // head less before the transcript gives any.
            .h(px(shell::scaled(snap.room.head_height())))
            .flex()
            .items_center()
            // Concept 1's head: the close button leads at the tile's own 20,
            // the title follows on the same line, and the state word and
            // readout sit at the far edge.
            .gap_2()
            .px(px(shell::scaled(TILE_PAD_X)))
            .border_b_1()
            // the head's hairline is the quiet one (line-soft)
            .border_color(theme::border_light())
            .child(
                tip(
                    div()
                        .id("close-tile")
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!("Close chat {}", snap.title)))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .p_1p5()
                        .rounded(px(4.))
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(move |_, _, cx| {
                            close_store.update(cx, |s, cx| s.close_tile(&close_key, cx));
                        }),
                    "Close",
                )
                .child(crate::ui::icon(
                    "icons/icon-close.svg",
                    px(fonts.icon_small),
                    theme::text_dim(),
                )),
            )
            .child(
                div()
                    .debug_selector(|| "tile-id".into())
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    // Concept 1's head carries two lines: the chat's name and,
                    // under it, the workspace it runs in. A chat with no
                    // workspace yet keeps the name alone, so the line is never
                    // an empty slot.
                    .child(
                        div()
                            .debug_selector(|| "tile-title".into())
                            .text_size(px(fonts.font_name))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .truncate()
                            .child(SharedString::from(snap.title.clone())),
                    )
                    .when(snap.room.head_workspace(), |d| {
                        d.when_some(head_line, |d, line| {
                            d.child(
                                div()
                                    .debug_selector(|| "tile-workspace".into())
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(line)
                                    // How long ago this chat last moved. A chat
                                    // that landed while a person was reading
                                    // another tile reads exactly like one that
                                    // landed an hour ago, and the transcript's
                                    // own "done in 4 s" is a screen of
                                    // scrolling away. Only a settled chat gets
                                    // the mark: while it runs, "Running" is the
                                    // fact and an age would tick against it.
                                    .when(
                                        snap.last_activity_ms > 0
                                            && !snap.working
                                            && snap.waiting.is_none(),
                                        |d| {
                                            d.child(
                                                div()
                                                    .debug_selector(|| "tile-age".into())
                                                    .flex_shrink_0()
                                                    .text_size(px(fonts.font_micro))
                                                    .text_color(theme::text_muted())
                                                    .child(SharedString::from(
                                                        crate::store::relative_time_label(
                                                            snap.last_activity_ms,
                                                        ),
                                                    )),
                                            )
                                        },
                                    ),
                            )
                        })
                    }),
            )
            .when_some(state, |d, (word, pending, needs_you)| {
                // The role is a value, not two branches: the node and the probe
                // both read this binding, so the published fact cannot drift
                // from the one the screen reader hears.
                let role = if needs_you {
                    Role::Button
                } else {
                    Role::Status
                };
                let ink = if needs_you {
                    theme::CHANGES
                } else {
                    theme::BEHIND
                };
                // The accessible name carries the count, because the visible
                // word does not have to: a screen reader has no other way to
                // know a second card waits under the newest one.
                let said = match (word, pending) {
                    ("Running", _) => "Running chat".to_string(),
                    (word, 1) => word.to_string(),
                    (word, pending) => format!("{word} · {pending} cards waiting"),
                };
                let mut stat = div()
                    // `role`/`aria_label` need an id first: they live on the
                    // stateful builder, not on a bare div
                    .id("tile-state")
                    .debug_selector(|| "tile-state".into())
                    // Only a waiting chat's state is a control: it jumps to the
                    // card. A running one is a statement, and a role that says
                    // "button" for a node with no press is a lie a screen
                    // reader would read out.
                    .role(role)
                    .aria_label(SharedString::from(said.clone()))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(fonts.font_meta))
                    .text_color(ink)
                    // The role is published like the room and the density are:
                    // gpui's test context reads painted boxes, not the
                    // accessibility tree, so a probe cannot ask this node what
                    // it says it is — and "a button that does nothing" is
                    // exactly the kind of drift a probe should catch.
                    .child(
                        div()
                            .debug_selector(|| match role {
                                Role::Button => "tile-state-is-control".into(),
                                _ => "tile-state-is-statement".into(),
                            })
                            .size(px(0.)),
                    );
                if needs_you {
                    stat = stat
                        .font_weight(gpui::FontWeight::MEDIUM)
                        // The word is the way to the card that asked; the
                        // existing flyout button only exists when the chat has
                        // tasks or agents, so without this a waiting chat had
                        // no jump at all.
                        .cursor_pointer()
                        .rounded(px(4.))
                        .when(snap.density != TileDensity::Narrow, |d| d.px_1().py_0p5())
                        .hover(|s| s.bg(theme::raised()))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.reveal_pending(window, cx)),
                        )
                        .child(crate::ui::icon(
                            if word == "Needs approval" {
                                "icons/icon-shield.svg"
                            } else {
                                "icons/icon-chat-outline.svg"
                            },
                            px(fonts.icon_tiny),
                            theme::CHANGES,
                        ));
                } else {
                    // Running: a dot, not a turn. The tile's motion lives at
                    // the transcript's tail (the three dots), so the head never
                    // animates twice for one state — and a head that is scrolled
                    // away still says the word.
                    stat = stat.child(tip(
                        div()
                            .id(SharedString::from(format!(
                                "tile-state-status-{}",
                                snap.title
                            )))
                            .role(Role::Status)
                            .aria_label("Running chat")
                            .flex()
                            .items_center()
                            .child(crate::ui::icon(
                                "icons/icon-dot.svg",
                                px(fonts.icon_tiny),
                                theme::BEHIND,
                            )),
                        "Running chat",
                    ));
                }
                // The word is what a narrow head gives up, and only the word:
                // the glyph above it is the state itself, and its accessible
                // name still says the sentence. Three words of state on a
                // 234 px head left the chat's own name one character.
                if snap.density.head_state_word() {
                    stat = stat.child(
                        div()
                            .debug_selector(|| "tile-state-word".into())
                            .child(word),
                    );
                }
                // The count rides beside the word: one card is the word's own
                // job, and "2" is what tells a person the word did not say it
                // all. It costs the head one glyph of width, so it stays at
                // every density the word does.
                if pending > 1 && snap.density.head_state_word() {
                    stat = stat.child(
                        div()
                            .debug_selector(|| "tile-state-count".into())
                            .font_family(theme::code_font())
                            .text_color(theme::text_muted())
                            .child(SharedString::from(format!("+{}", pending - 1))),
                    );
                }
                d.child(stat)
            })
            .child(header_right)
            .into_any_element()
    }

    /// Queued messages: Warp-style full-width rows with Steer / Edit / Remove.
    ///
    /// The strip is a header over one expanded row. Collapsed it spends 28 px
    /// on the one fact — how many messages wait — and the rows behind it stay
    /// out of the layout; open it shows each row with its own actions. It sits
    /// between the transcript and the composer, so a queue that opened by
    /// default took the tile's reading room for something the person already
    /// knows they wrote.
    fn render_queue_strip(&mut self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let queued = snap.queue_keys.len();
        if queued == 0 {
            return div().into_any_element();
        }
        let open = self.queue_open;
        let toggle = div()
            .id("queue-toggle")
            .debug_selector(|| "queue-toggle".into())
            .role(Role::Button)
            .aria_label(if open {
                "Hide the queued messages"
            } else {
                "Show the queued messages"
            })
            .aria_expanded(open)
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_2()
            .py_1()
            .hover(|s| s.bg(theme::raised()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.queue_open = !this.queue_open;
                cx.notify();
            }))
            .child(crate::ui::icon(
                "icons/icon-clock.svg",
                px(fonts.icon_tiny),
                theme::text_muted(),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(fonts.font_meta))
                    .text_color(theme::text_muted())
                    // the count is the fact; the verb names what the click does
                    .child(SharedString::from(format!(
                        "{} queued — {}",
                        queued,
                        if open { "hide" } else { "show" }
                    ))),
            )
            .child(crate::ui::icon(
                if open {
                    "icons/icon-chevron-down.svg"
                } else {
                    "icons/icon-chevron-right.svg"
                },
                px(fonts.icon_tiny),
                theme::text_dim(),
            ));
        let strip = div()
            .debug_selector(|| "queue-strip".into())
            .flex()
            .flex_col()
            .gap_1()
            .child(toggle);
        if !open {
            return strip.into_any_element();
        }
        let mut queue_rows_el = div().flex().flex_col().gap_1();
        for qkey in &snap.queue_keys {
            if let Some(entry) = snap.queue.iter().find(|e| e.key == *qkey) {
                let text = entry.text.clone();
                let count = entry.attachments.len();
                let store_handle = self.store.clone();
                let steer_key = entry.key;
                let edit_key = entry.key;
                let remove_key = entry.key;
                queue_rows_el = queue_rows_el.child(
                    div()
                        .debug_selector(|| "queue-row".into())
                        .w_full()
                        .min_h(px(36.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::hairline())
                        .bg(theme::panel())
                        .pl_3()
                        .pr_1p5()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(crate::ui::icon(
                            "icons/icon-clock.svg",
                            px(fonts.icon_tiny),
                            theme::text_muted(),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(fonts.font_body))
                                        .text_color(theme::text())
                                        .truncate()
                                        .child(SharedString::from(text)),
                                )
                                .when(count > 0, |d| {
                                    d.child(
                                        div()
                                            .text_size(px(fonts.font_meta))
                                            .text_color(theme::text_muted())
                                            .child(format!("{count} attachment(s)")),
                                    )
                                }),
                        )
                        .child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "steer".into(),
                                        steer_key as u64,
                                    ))
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "Steer — {}",
                                        entry.text.chars().take(40).collect::<String>()
                                    )))
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .hover(|s| s.bg(theme::raised()))
                                    .cursor_pointer()
                                    .text_size(px(fonts.font_control))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(snap.accent_text),
                                "Abort the running turn and send this next",
                            )
                            .child("Steer")
                            .on_click({
                                let store = store_handle.clone();
                                move |_, _, cx| {
                                    store.update(cx, |s, cx| s.steer_queued(steer_key, cx));
                                }
                            }),
                        )
                        .child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "qedit".into(),
                                        edit_key as u64,
                                    ))
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "Edit queued — {}",
                                        entry.text.chars().take(40).collect::<String>()
                                    )))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .p_1()
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(theme::raised())),
                                "Edit in the composer",
                            )
                            .on_click({
                                let store = store_handle.clone();
                                move |_, _, cx| {
                                    store.update(cx, |s, cx| s.edit_queued(edit_key, cx));
                                }
                            })
                            .child(crate::ui::icon(
                                "icons/icon-edit.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )),
                        )
                        .child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "qrm".into(),
                                        remove_key as u64,
                                    ))
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "Remove queued — {}",
                                        entry.text.chars().take(40).collect::<String>()
                                    )))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .p_1()
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(theme::raised())),
                                "Remove from the queue",
                            )
                            .on_click({
                                let store = store_handle.clone();
                                move |_, _, cx| {
                                    store.update(cx, |s, cx| s.remove_queued(remove_key, cx));
                                }
                            })
                            .child(crate::ui::icon(
                                "icons/icon-close.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )),
                        ),
                );
            }
        }
        strip.child(queue_rows_el).into_any_element()
    }

    /// The files sent with one user prompt, drawn inside its bubble: an image
    /// is a thumbnail that opens at full size, any other file a doc chip.
    fn render_user_attachments(
        &mut self,
        item_id: &str,
        attachments: &[crate::store::AttachmentItem],
        fonts: theme::FontTokens,
    ) -> Option<gpui::AnyElement> {
        if attachments.is_empty() {
            return None;
        }
        let mut strip = div().flex().flex_wrap().gap_1p5();
        for (index, att) in attachments.iter().enumerate() {
            let file_chip = || {
                div()
                    .debug_selector(|| "user-attachment-file".into())
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(px(6.))
                    .bg(theme::panel())
                    .px_2()
                    .py_1()
                    .child(crate::ui::icon(
                        "icons/icon-doc.svg",
                        px(fonts.icon_small),
                        theme::text_muted(),
                    ))
                    .child(
                        div()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_muted())
                            .truncate()
                            .child(att.file_name.clone()),
                    )
            };
            let chip = if att.is_image() {
                let cache_key = format!("{item_id}:att{index}");
                match self.image_for(&cache_key, &att.data) {
                    Some(render) => {
                        let store = self.store.clone();
                        let file_name = att.file_name.clone();
                        let data = att.data.clone();
                        let a11y_store = self.store.clone();
                        let a11y_name = att.file_name.clone();
                        let a11y_data = att.data.clone();
                        div()
                            .id(SharedString::from(format!("user-att-{item_id}-{index}")))
                            .debug_selector(|| "user-attachment-image".into())
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!(
                                "Open {} at full size",
                                att.file_name
                            )))
                            .cursor_pointer()
                            .w(px(148.))
                            .h(px(96.))
                            .rounded_lg()
                            .overflow_hidden()
                            .bg(theme::panel())
                            .on_click(move |_, _, cx| {
                                store.update(cx, |store, cx| {
                                    store.request_image_preview(file_name.clone(), data.clone(), cx)
                                })
                            })
                            // the same press from assistive tech: the
                            // thumbnail is a button
                            .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                                a11y_store.update(cx, |store, cx| {
                                    store.request_image_preview(
                                        a11y_name.clone(),
                                        a11y_data.clone(),
                                        cx,
                                    )
                                })
                            })
                            .child(img(render).size_full().object_fit(gpui::ObjectFit::Contain))
                            .into_any_element()
                    }
                    None => file_chip().into_any_element(),
                }
            } else {
                file_chip().into_any_element()
            };
            strip = strip.child(chip);
        }
        Some(strip.into_any_element())
    }

    /// Composer attachment chips: thumbnail or doc glyph, with a remove X.
    fn render_attachments(&mut self, snap: &TileSnap) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let mut attachments_el = div();
        if !snap.attachments.is_empty() {
            let mut strip = div().flex().gap_1p5();
            for att in &snap.attachments {
                let store_handle = self.store.clone();
                let akey = att.key;
                let key = self.key.clone();
                let mut chip = div()
                    .rounded_lg()
                    .bg(theme::raised())
                    .p_1()
                    .flex()
                    .flex_col()
                    .items_center();
                if att.is_image() {
                    if let Some(render) = self.image_for(&format!("att{akey}"), &att.data) {
                        chip = chip.child(
                            img(render)
                                .size(px(56.))
                                .object_fit(gpui::ObjectFit::Cover)
                                .rounded_sm(),
                        );
                    }
                } else {
                    chip = chip.child(crate::ui::icon(
                        "icons/icon-doc.svg",
                        px(64.),
                        theme::text_muted(),
                    ));
                }
                chip = chip.child(
                    div()
                        .id(gpui::ElementId::NamedInteger("att-rm".into(), akey as u64))
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!(
                            "Remove attachment {}",
                            att.file_name
                        )))
                        .cursor_pointer()
                        .p_0p5()
                        .rounded(px(4.))
                        .on_click({
                            let store_handle = store_handle.clone();
                            let key = key.clone();
                            move |_, _, cx| {
                                let key = key.clone();
                                store_handle
                                    .update(cx, move |s, cx| s.remove_attachment(&key, akey, cx));
                            }
                        })
                        .child(crate::ui::icon(
                            "icons/icon-close.svg",
                            px(fonts.icon_small),
                            theme::text_muted(),
                        )),
                );
                strip = strip.child(chip);
            }
            attachments_el = strip;
        }
        attachments_el.into_any_element()
    }

    /// The one composer affordance a missing checkout keeps: a warning chip
    /// with the restore action. The branch name itself is generated at send
    /// and never shown.
    fn render_worktree_restore(&self, snap: &TileSnap) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let store = self.store.clone();
        let key = self.key.clone();
        div()
            .debug_selector(|| "worktree-restore".into())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .h(px(PILL_HEIGHT))
            .px_1p5()
            .rounded(px(6.))
            .text_color(theme::WARN)
            .child(crate::ui::icon(
                "icons/icon-branch.svg",
                px(fonts.icon_tiny),
                theme::WARN,
            ))
            .child(
                div()
                    .text_size(px(fonts.font_meta))
                    .truncate()
                    .child("Worktree missing"),
            )
            .child(crate::ui::button(
                "worktree-restore-button",
                "Restore",
                BtnKind::Chip,
                snap.accent,
                fonts.font_meta,
                true,
                move |_, _, cx| {
                    let key = key.clone();
                    store.update(cx, |s, cx| s.recreate_worktree(&key, cx));
                },
            ))
            .into_any_element()
    }

    /// The chrome-less selector pills: agent, model and variant.
    fn render_pills(&mut self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let accent_text = snap.accent_text;
        // The pill row shares the composer's foot with the toggles, the pills
        // and Send, so its words are the ladder's to spend, not a lock's: a
        // bound chat and a draft give the same pane the same room.
        // each pill reports its own window bounds, so a dropdown opens
        // against the pill that owns it instead of the tile's corner
        let agent_bounds = self.pill_bounds[PickerKind::Agent as usize].clone();
        let model_bounds = self.pill_bounds[PickerKind::Model as usize].clone();
        let variant_bounds = self.pill_bounds[PickerKind::Variant as usize].clone();
        // the one that gives way is the model: the rest keep their words
        let mut pills = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_0p5()
            .overflow_hidden();
        if !snap.harness_name_hidden {
            // harness pill: click cycles to the next enabled harness on a draft; a
            // chat that already has a session is bound to its server
            let current_harness = snap.harness.clone();
            let next_harness = self
                .store
                .read(cx)
                .next_enabled_harness(&current_harness)
                .map(|harness| harness.label())
                .unwrap_or(snap.harness_label);
            pills = pills.child(
                tip(
                    div()
                        .id("pill-harness")
                        .debug_selector(|| "pill-harness".into())
                        .flex_shrink_0()
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!(
                            "Harness: {} — click to use {}",
                            snap.harness_label, next_harness
                        )))
                        .flex()
                        .items_center()
                        .gap_1()
                        .h(px(PILL_HEIGHT))
                        .px_1p5()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(theme::text_muted())
                        .when(!snap.harness_locked, |d| {
                            d.text_color(theme::text())
                                .hover(|s| s.bg(theme::raised()).text_color(accent_text))
                        })
                        .when(snap.harness_locked, |d| d.cursor_default()),
                    if snap.harness_locked {
                        format!("runs on {} — new chats can switch", snap.harness_label)
                    } else {
                        format!("Harness — click to use {}", next_harness)
                    },
                )
                .on_click(cx.listener(|this, _, window, cx| this.toggle_tile_harness(window, cx)))
                .on_a11y_action(
                    AccessibleAction::Click,
                    TileView::a11y_activator(cx, TileView::toggle_tile_harness),
                )
                .when(snap.harness_locked, |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-spark.svg",
                        px(fonts.icon_tiny),
                        theme::text_muted(),
                    ))
                })
                .when(snap.density.harness_word(), |d| {
                    d.child(
                        div()
                            .debug_selector(|| "pill-harness-word".into())
                            .text_size(px(fonts.font_meta))
                            .child(SharedString::from(snap.harness_label)),
                    )
                })
                .when(!snap.harness_locked, |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-chevron-down.svg",
                        px(fonts.icon_tiny),
                        theme::text_muted(),
                    ))
                }),
            );
        }
        if snap.worktree_missing {
            pills = pills.child(self.render_worktree_restore(snap));
        }
        if snap.has_agents {
            pills = pills.child(
                tip(
                    div()
                        .id("pill-agent")
                        .debug_selector(|| "pill-agent".into())
                        .flex_shrink_0()
                        .role(Role::ComboBox)
                        .aria_label("Agent")
                        .aria_value(SharedString::from(if snap.selected_agent.is_empty() {
                            crate::store::DEFAULT_AGENT_ENTRY
                        } else {
                            snap.selected_agent.as_str()
                        }))
                        .aria_expanded(matches!(self.picker, Some(PickerKind::Agent)))
                        .flex()
                        .items_center()
                        .gap_1()
                        .h(px(PILL_HEIGHT))
                        .px_1p5()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(theme::text())
                        .hover(|s| s.bg(theme::raised()).text_color(accent_text)),
                    "Agent",
                )
                // Like the model and effort pills beside it, a wheel over the
                // agent pill steps through the picker's own list in the
                // wheel's direction without opening the menu.
                .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                    let step = wheel_step(event);
                    if step == 0 {
                        return;
                    }
                    let key = this.key.clone();
                    this.store
                        .update(cx, |s, cx| s.step_tile_agent(&key, step, cx));
                }))
                .on_prepaint(move |bounds, _, _| agent_bounds.set(Some(bounds)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_agent_picker(window, cx)))
                .on_a11y_action(
                    AccessibleAction::Click,
                    TileView::a11y_activator(cx, TileView::toggle_agent_picker),
                )
                // The last name to go in a tight row, and the first to come
                // back: an agent choice is a fan-out a few chats make, while
                // the model and the effort are what every reply is made of.
                // Measured: the pill row has 302 px and three named pills ask
                // for 405. The agent is the one that goes — its name is a
                // fan-out a person picks once, while the model and the effort
                // are what every reply is made of. The pill stays pressable
                // and named for a screen reader, so the picker is still one
                // press away.
                .when(snap.density.agent_word(), |d| {
                    d.child(
                        div()
                            .debug_selector(|| "pill-agent-word".into())
                            .text_size(px(fonts.font_meta))
                            .child(SharedString::from(if snap.selected_agent.is_empty() {
                                crate::store::DEFAULT_AGENT_ENTRY.to_string()
                            } else {
                                snap.selected_agent.clone()
                            })),
                    )
                })
                .when(!snap.density.agent_word(), |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-agent.svg",
                        px(fonts.icon_tiny),
                        theme::text_muted(),
                    ))
                })
                .when(
                    snap.density.pill_chevron() || snap.density.agent_word(),
                    |d| {
                        d.child(crate::ui::icon(
                            "icons/icon-chevron-down.svg",
                            px(fonts.icon_tiny),
                            theme::text_muted(),
                        ))
                    },
                ),
            );
        }
        pills = pills.child(
            tip(
                div()
                    .id("pill-model")
                    .debug_selector(|| "pill-model".into())
                    // **The one pill that gives way.** The model's label is
                    // the longest thing on the row and it is a family name
                    // a person reads once; the effort beside it is the fact
                    // that changes per reply. So the model shrinks (down to
                    // its own floor) and the effort never does — measured:
                    // three unshrinkable pills ask for 405 px of a 302 px
                    // row, and the two that must survive are here and in the
                    // variant.
                    .flex_shrink_1()
                    // The floor is what keeps a bare glyph readable, and a
                    // row of 301 px cannot pay it: the label is already a
                    // glyph by now (`model_word`), so it has nothing to
                    // protect.
                    .when(snap.density.model_word(), |d| {
                        d.min_w(px(snap.density.model_floor()))
                    })
                    .role(Role::ComboBox)
                    .aria_label("Model")
                    .aria_value(SharedString::from(
                        if snap.selected_model_short.is_empty() {
                            crate::store::DEFAULT_MODEL_ENTRY
                        } else {
                            snap.selected_model_short.as_str()
                        },
                    ))
                    .aria_expanded(matches!(self.picker, Some(PickerKind::Model)))
                    .flex()
                    .items_center()
                    // A glyph needs neither the word's gap nor a pill's
                    // padding: at this width the model is an icon, and 24
                    // px of air around an icon is the width the effort
                    // loses.
                    .when(
                        snap.density.model_word() && snap.density.pill_chevron(),
                        |d| d.gap_1().px_1p5(),
                    )
                    .when(
                        snap.density.model_word() && !snap.density.pill_chevron(),
                        |d| d.gap_1().px_1(),
                    )
                    .when(!snap.density.model_word(), |d| d.px_1())
                    .h(px(PILL_HEIGHT))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(theme::text())
                    .hover(|s| s.bg(theme::raised()).text_color(accent_text)),
                "Model",
            )
            .on_prepaint(move |bounds, _, _| model_bounds.set(Some(bounds)))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_model_picker(window, cx)))
            .on_a11y_action(
                AccessibleAction::Click,
                TileView::a11y_activator(cx, TileView::toggle_model_picker),
            )
            // A wheel over the model pill steps one catalog entry in the
            // wheel's direction, through the picker's own list and order.
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                let step = wheel_step(event);
                if step == 0 {
                    return;
                }
                let key = this.key.clone();
                this.store
                    .update(cx, |s, cx| s.step_tile_model(&key, step, cx));
            }))
            // The model keeps its name above `Narrow`: the pill is the
            // one that shrinks to make room, so its word truncates before
            // the effort's. Only a `Narrow` pane draws its glyph alone.
            .when(snap.density.model_word(), |d| {
                d.child(
                    div()
                        .debug_selector(|| "pill-model-word".into())
                        .min_w_0()
                        .truncate()
                        .text_size(px(fonts.font_meta))
                        .child(SharedString::from(
                            if snap.selected_model_short.is_empty() {
                                crate::store::DEFAULT_MODEL_ENTRY.to_string()
                            } else {
                                snap.selected_model_short.clone()
                            },
                        )),
                )
            })
            .when(!snap.density.model_word(), |d| {
                d.child(crate::ui::icon(
                    "icons/icon-bulb.svg",
                    px(fonts.icon_tiny),
                    theme::text_muted(),
                ))
            })
            // The chevron is the first thing a narrow pill gives up: at
            // `Tight` the word (or the Send button beside it) needs the
            // 14 px more than the dropdown hint does.
            .when(
                snap.density.model_word() && snap.density.pill_chevron(),
                |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-chevron-down.svg",
                        px(fonts.icon_tiny),
                        theme::text_muted(),
                    ))
                },
            ),
        );
        // A model with no effort tiers has nothing to pick: drawing a dimmed
        // `(default)` pill that ignores every click spent the row's room on a
        // dead control. The pill exists only when there is a list behind it.
        if snap.has_variants {
            // The sentinel is the server's own default; the parentheses read
            // as punctuation noise in a 70 px pill, so the pill says `default`.
            let variant_label = if snap.selected_variant == crate::store::DEFAULT_VARIANT_ENTRY {
                "default".to_string()
            } else {
                snap.selected_variant.clone()
            };
            pills = pills.child(
                tip(
                    div()
                        .id("pill-variant")
                        .debug_selector(|| "pill-variant".into())
                        .flex_shrink_0()
                        .role(Role::ComboBox)
                        .aria_label("Response variant")
                        .aria_value(SharedString::from(variant_label.clone()))
                        .aria_expanded(matches!(self.picker, Some(PickerKind::Variant)))
                        .flex()
                        .items_center()
                        .gap_1()
                        .h(px(PILL_HEIGHT))
                        .when(snap.density.pill_chevron(), |d| d.px_1p5())
                        .when(!snap.density.pill_chevron(), |d| d.px_1())
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(theme::text())
                        .hover(|s| s.bg(theme::raised()).text_color(accent_text)),
                    "Response variant",
                )
                .on_prepaint(move |bounds, _, _| variant_bounds.set(Some(bounds)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_variant_picker(window, cx)))
                .on_a11y_action(
                    AccessibleAction::Click,
                    TileView::a11y_activator(cx, TileView::toggle_variant_picker),
                )
                // A wheel over the effort pill steps one tier in the wheel's
                // direction: the pill is what a pointer rests on between
                // turns, and opening the picker to move one step is the long
                // way round. A trackpad streams tiny deltas and a wheel sends
                // one notch, so a step per sign keeps either from spinning
                // through the list.
                .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                    let step = wheel_step(event);
                    if step == 0 {
                        return;
                    }
                    let key = this.key.clone();
                    this.store
                        .update(cx, |s, cx| s.step_tile_variant(&key, step, cx));
                }))
                .when(snap.density.variant_gauge(), |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-gauge.svg",
                        px(fonts.icon_small),
                        theme::text_muted(),
                    ))
                })
                // The effort is what a reply is made of, so it keeps its name
                // at every width — the pane narrows the harness instead.
                .child(
                    div()
                        .debug_selector(|| "pill-variant-word".into())
                        .min_w_0()
                        .text_size(px(fonts.font_meta))
                        .truncate()
                        .child(SharedString::from(variant_label)),
                )
                .when(snap.density.pill_chevron(), |d| {
                    d.child(crate::ui::icon(
                        "icons/icon-chevron-down.svg",
                        px(fonts.icon_tiny),
                        theme::text_muted(),
                    ))
                }),
            );
        }

        pills.into_any_element()
    }

    /// AT activation for the pill row: gpui's fallback for the Click action
    /// synthesizes a mouse event at the node's reported bounds, and those
    /// land off the painted control for these pills (the composer row hugs
    /// the card's clipped bottom edge), so the fallback click never reaches
    /// them. The direct listener runs the same handler the mouse uses.
    fn a11y_activator(
        cx: &Context<Self>,
        activate: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> impl FnMut(Option<&gpui::accesskit::ActionData>, &mut Window, &mut App) + 'static {
        let listener = cx.listener(move |this, _: &(), window, cx| activate(this, window, cx));
        move |_, window, cx| listener(&(), window, cx)
    }

    /// Harness pill: toggles harnesses on a draft; a chat that already
    /// has a session is bound to the server it was created on.
    fn toggle_tile_harness(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.clone();
        let store = self.store.clone();
        let locked = store
            .read(cx)
            .tile_by_key(&key)
            .map(|t| t.session_id.is_some())
            .unwrap_or(true);
        if locked {
            return;
        }
        let current = store
            .read(cx)
            .tile_by_key(&key)
            .map(|t| t.harness.clone())
            .unwrap_or_else(|| crate::harness::workspace_harness().unwrap_or_default());
        let Some(next) = store.read(cx).next_enabled_harness(&current) else {
            return;
        };
        store.update(cx, |s, cx| s.set_tile_harness(&key, next.clone(), cx));
        // the kit placeholder was baked in at construction; the flip rewrites
        // it (the leaf's aria_placeholder follows via notify)
        let label = next.label();
        self.composer_placeholder = format!("Ask {label}…");
        let placeholder = self.composer_placeholder.clone();
        self.composer.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx);
        });
        self.composer_field.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn toggle_agent_picker(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.picker = if matches!(self.picker, Some(PickerKind::Agent)) {
            None
        } else {
            self.claim_overlay(cx);
            Some(PickerKind::Agent)
        };
        self.picker_trigger = self
            .picker
            .and_then(|kind| self.picker_trigger_bounds(kind));
        cx.notify();
    }

    fn toggle_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.picker, Some(PickerKind::Model)) {
            if let Some(picker) = &self.model_picker {
                picker.update(cx, |p, cx| p.set_open(false, window, cx));
            }
            self.picker = None;
            self.picker_trigger = None;
        } else {
            self.claim_overlay(cx);
            self.picker = Some(PickerKind::Model);
            self.picker_trigger = self.picker_trigger_bounds(PickerKind::Model);
            let bounds = self.model_picker_anchor(PickerKind::Model, window);
            let picker = self.ensure_model_picker(window, cx);
            picker.update(cx, |p, cx| {
                if let Some((trigger, host)) = bounds {
                    p.set_composer_anchor(trigger, host, cx);
                }
                // the host mounts the picker only while the pill is open, so
                // the entity's own flag is raised again on every open: a
                // dismissal or a pick leaves it false, and a stale false made
                // the catcher's click-elsewhere a no-op
                p.set_open(true, window, cx);
                p.reset_filter(window, cx);
            });
        }
        cx.notify();
    }

    fn toggle_variant_picker(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self
            .store
            .read(cx)
            .tile_by_key(&self.key)
            .map(|t| t.has_variants())
            .unwrap_or(false)
        {
            self.picker = if matches!(self.picker, Some(PickerKind::Variant)) {
                None
            } else {
                self.claim_overlay(cx);
                Some(PickerKind::Variant)
            };
            self.picker_trigger = self
                .picker
                .and_then(|kind| self.picker_trigger_bounds(kind));
            cx.notify();
        }
    }

    /// Closes the tile's transient overlays (the `Tasks & agents` flyout, the
    /// image menu and the composer pickers). Returns whether any closed; the
    /// window's Escape path calls this for every mounted tile.
    /// Marks this tile as the one owning the open popover and bumps the
    /// store's epoch so sibling tiles close theirs on their next render.
    fn claim_overlay(&mut self, cx: &mut Context<Self>) {
        let epoch = self
            .store
            .update(cx, |store, _| store.claim_overlay_epoch());
        self.seen_overlay_epoch = epoch;
    }

    pub fn dismiss_overlays(&mut self, cx: &mut Context<Self>) -> bool {
        let mut closed = false;
        if self.flyout_open {
            self.flyout_open = false;
            closed = true;
        }

        if self.picker.is_some() || self.picker_trigger.is_some() {
            self.picker = None;
            self.picker_trigger = None;
            closed = true;
        }
        if self.menu.is_some() {
            self.menu = None;
            closed = true;
        }
        if closed {
            cx.notify();
        }
        closed
    }

    /// Stop while a turn runs, beside Send: text sent then lands in the queue.
    /// Send mutes out while the workspace is disconnected.
    fn prompt_wand_action(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.clone();
        let (optimizing, ready) = {
            let store = self.store.read(cx);
            let ready = store
                .tile_by_key(&key)
                .is_some_and(|tile| !tile.input.trim().is_empty())
                && store.prompt_optimizer_ready().is_ok();
            (store.prompt_optimizing(&key), ready)
        };
        if !optimizing && !ready {
            return;
        }
        self.store.update(cx, |s, cx| {
            if s.prompt_optimizing(&key) {
                s.cancel_prompt_optimize(&key, cx);
            } else {
                s.optimize_prompt(&key, cx);
            }
        });
    }

    /// One-click undo of the last optimizer rewrite.
    fn prompt_undo_action(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.clone();
        self.store
            .update(cx, |s, cx| s.undo_prompt_optimize(&key, cx));
    }

    /// The wand floating on the composer well: optimize the draft, or cancel
    /// the in-flight optimization. It never sends the prompt.
    fn render_prompt_wand(&self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let busy = snap.prompt_optimizing;
        let ready = snap.prompt_optimize_ready;
        let enabled = busy || ready;
        let accent = snap.accent;
        let button = div()
            .id("prompt-wand")
            .debug_selector(|| "prompt-wand".into())
            .role(Role::Button)
            .aria_label(if busy {
                "Cancel prompt optimization"
            } else {
                "Optimize prompt"
            })
            .flex_shrink_0()
            .size(px(28.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(if busy {
                accent
            } else if ready {
                theme::text_muted()
            } else {
                theme::text_dim()
            })
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(theme::raised()).text_color(accent))
            })
            .when(!enabled, |d| d.opacity(0.45).cursor_default())
            .on_click(cx.listener(move |this, _, window, cx| {
                if enabled {
                    this.prompt_wand_action(window, cx);
                }
            }))
            .on_a11y_action(
                AccessibleAction::Click,
                TileView::a11y_activator(cx, TileView::prompt_wand_action),
            );
        let icon = if busy {
            motion::spinner(
                "prompt-wand-spinner",
                "icons/icon-spinner.svg",
                px(fonts.icon_small),
                accent,
            )
        } else {
            crate::ui::icon(
                "icons/icon-wand.svg",
                px(fonts.icon_small),
                if ready {
                    theme::text_muted()
                } else {
                    theme::text_dim()
                },
            )
            .into_any_element()
        };
        tip(button.child(icon), snap.prompt_optimize_tooltip.clone()).into_any_element()
    }

    /// The undo affordance in the wand's slot: restore the draft the optimizer
    /// replaced. It is shown only while the composer still holds that rewrite.
    fn render_prompt_undo(&self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let accent = snap.accent;
        let button = div()
            .id("prompt-wand-undo")
            .debug_selector(|| "prompt-wand-undo".into())
            .role(Role::Button)
            .aria_label("Undo prompt optimization")
            .flex_shrink_0()
            .size(px(28.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme::text_muted())
            .cursor_pointer()
            .hover(|s| s.bg(theme::raised()).text_color(accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.prompt_undo_action(window, cx);
            }))
            .on_a11y_action(
                AccessibleAction::Click,
                TileView::a11y_activator(cx, TileView::prompt_undo_action),
            );
        let icon = crate::ui::icon(
            "icons/icon-undo.svg",
            px(fonts.icon_small),
            theme::text_muted(),
        );
        tip(
            button.child(icon),
            "Undo prompt optimization — restore the original draft".to_string(),
        )
        .into_any_element()
    }

    fn render_send_button(&self, snap: &TileSnap) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let accent = snap.accent;
        // Concept 1's control pair: a 40 square with an 11 radius. Send is the
        // one filled control in the tile — the accent, the accent's own ink —
        // and Stop is its quiet sibling in `raised`, so the two never look
        // like the same button.
        let square = |id: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .flex_shrink_0()
                .size(px(SEND_SIZE))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
        };
        let mut row = div().flex_shrink_0().flex().items_center().gap_1().ml_1();
        if snap.is_busy {
            let store = self.store.clone();
            let key = self.key.clone();
            let a11y_store = store.clone();
            let a11y_key = key.clone();
            row = row.child(
                tip(
                    square("stop")
                        .aria_label("Stop")
                        .bg(theme::raised())
                        .text_color(theme::text())
                        .hover(|s| s.bg(theme::line_strong()))
                        .on_click(move |_, _, cx| {
                            store.update(cx, |s, cx| s.abort_tile(&key, cx));
                        })
                        .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                            a11y_store.update(cx, |s, cx| s.abort_tile(&a11y_key, cx));
                        }),
                    "Stop",
                )
                .child(crate::ui::icon(
                    "icons/icon-stop.svg",
                    px(fonts.icon_medium),
                    theme::text(),
                )),
            );
        }
        let store = self.store.clone();
        let key = self.key.clone();
        let a11y_store = store.clone();
        let a11y_key = key.clone();
        // A filled accent Send is the tile's one promise that a press does
        // something. It keeps that fill only while there is something to send:
        // an empty composer draws the same square as a quiet outline, as the
        // one state it is in.
        let can_send = !snap.input.trim().is_empty() || !snap.attachments.is_empty();
        let mut send = square("send").aria_label("Send");
        if can_send {
            send = send
                .bg(accent)
                .text_color(snap.accent_text)
                .when(snap.is_connected, |d| {
                    d.hover(|s| s.bg(theme::accent_hover()))
                })
                .when(!snap.is_connected, |d| d.opacity(0.4));
        } else {
            send = send
                .bg(theme::raised())
                .text_color(theme::text_dim())
                .cursor_default();
        }
        row.child(
            tip(
                send.on_click(move |_, _, cx| {
                    store.update(cx, |s, cx| s.send_from_tile(&key, cx));
                })
                .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                    a11y_store.update(cx, |s, cx| s.send_from_tile(&a11y_key, cx));
                }),
                // the label says what the press will do, which on an empty
                // composer is nothing
                if can_send {
                    "Send"
                } else {
                    "Send — write something first"
                },
            )
            .child(crate::ui::icon(
                "icons/icon-arrow-up.svg",
                px(fonts.icon_medium),
                if can_send {
                    snap.accent_text
                } else {
                    theme::text_dim()
                },
            )),
        )
        .into_any_element()
    }

    /// The tasks/agents panel, anchored under the header toggle (Concept 1).
    ///
    /// Open tasks and live agents share one `Active` list in a scrollable
    /// upper region; finished tasks and `Done` agents sit apart in a docked,
    /// non-scrolling `Finished` drawer at the card's foot on a recessed `well`
    /// band. The card has no click-outside catcher: it stays open until the
    /// header toggle, Escape, or choosing an agent row closes it.
    fn render_flyout(
        &self,
        snap: &TileSnap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let mut flyout: gpui::AnyElement = div().into_any_element();
        if self.flyout_open && snap.has_tasks_or_agents {
            // Finished = Completed or Cancelled; everything else is still open.
            let open_tasks: Vec<usize> = snap
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| !matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled))
                .map(|(ix, _)| ix)
                .collect();
            let finished_tasks: Vec<usize> = snap
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled))
                .map(|(ix, _)| ix)
                .collect();
            // An agent still asking the person for an answer belongs in Active
            // even on the rare frame its turn dot is not spinning yet.
            let active_agents: Vec<&crate::store::RunningAgentItem> = snap
                .tile_agents
                .iter()
                .filter(|a| a.is_running || a.needs_attention)
                .collect();
            let finished_agents: Vec<&crate::store::RunningAgentItem> = snap
                .tile_agents
                .iter()
                .filter(|a| !a.is_running && !a.needs_attention)
                .collect();

            let has_active = !open_tasks.is_empty() || !active_agents.is_empty();
            let has_finished = !finished_tasks.is_empty() || !finished_agents.is_empty();

            let (x, y, w, h) = self.origin.get();
            let card_w = (w - 16.).clamp(180., 320.);
            let head_top_win = y + shell::scaled(snap.room.head_height()) + 4.;
            let card_max_h = (y + h - head_top_win - 16.).max(64.);
            let card_left = (x + w - card_w - 8.).max(x + 4.);

            // Outer card: popup surface, 1px line_strong edge, 8px radius, and
            // a hard overflow clip so the docked band's corners round with it.
            let mut card = div()
                .debug_selector(|| "tile-flyout".into())
                .rounded(px(8.))
                .border_1()
                .border_color(theme::line_strong())
                .bg(theme::popup())
                .shadow_lg()
                .id("flyout-body")
                .occlude()
                .w_full()
                .max_h(px(card_max_h))
                .flex()
                .flex_col()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    // presses inside the card are its own; they must
                    // not bubble to the tile root or close the card
                    cx.stop_propagation();
                });

            if has_active {
                let task_word = if open_tasks.len() == 1 {
                    "task"
                } else {
                    "tasks"
                };
                let agent_word = if active_agents.len() == 1 {
                    "agent"
                } else {
                    "agents"
                };
                let active_summary = match (open_tasks.is_empty(), active_agents.is_empty()) {
                    (false, false) => format!(
                        "{} {} · {} running {}",
                        open_tasks.len(),
                        task_word,
                        active_agents.len(),
                        agent_word
                    ),
                    (false, true) => format!("{} {}", open_tasks.len(), task_word),
                    (true, _) => format!("{} running {}", active_agents.len(), agent_word),
                };
                let mut active_rows = div().flex().flex_col();
                for &ix in &open_tasks {
                    active_rows =
                        active_rows.child(self.flyout_task_row(snap, ix, &snap.tasks[ix], cx));
                }
                if !active_agents.is_empty() {
                    let mut agent_list = div().flex().flex_col();
                    let shown = active_agents.len().min(FLYOUT_AGENT_CAP);
                    for agent in active_agents.iter().take(shown) {
                        agent_list = agent_list.child(self.flyout_agent_row(snap, agent, cx));
                    }
                    if active_agents.len() > shown {
                        agent_list = agent_list.child(
                            div()
                                .pt_1()
                                .text_size(px(fonts.font_meta))
                                .text_color(theme::text_muted())
                                .child(SharedString::from(format!(
                                    "+{} more",
                                    active_agents.len() - shown
                                ))),
                        );
                    }
                    // Live agents nest one tree step inside the unified Active
                    // list, matching the concept's task -> agent grouping.
                    active_rows = active_rows.child(
                        div()
                            .flex()
                            .flex_col()
                            .pl(px((fonts.font_meta * 0.9).round()))
                            .child(agent_list),
                    );
                }
                let flyout_scroll = self.flyout_scroll.clone();
                card = card.child(
                    div()
                        .id("flyout-active-scroll")
                        .debug_selector(|| "flyout-active-section".into())
                        .px_3()
                        .pt_3()
                        .pb(px(10.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&flyout_scroll)
                        // the flyout hangs over the transcript: its own wheel
                        // must not also move the list under it
                        .on_scroll(move |event, window, cx| {
                            warpui_kit_core::scroll::consume_wheel(
                                &flyout_scroll,
                                event,
                                window,
                                cx,
                            )
                        })
                        .child(section_header(
                            "Active",
                            active_summary,
                            fonts.font_brand,
                            fonts.font_meta,
                        ))
                        .child(active_rows),
                );
            }

            if has_finished {
                let done_total = finished_tasks.len() + finished_agents.len();
                let is_open = self.finished_open;
                let chevron = if is_open {
                    "icons/icon-chevron-down.svg"
                } else {
                    "icons/icon-chevron-right.svg"
                };
                let mut drawer = div()
                    .debug_selector(|| "flyout-finished-band".into())
                    .w_full()
                    .bg(theme::well())
                    .px_3()
                    .pt(px(10.))
                    .pb_3()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_2();
                if has_active {
                    drawer = drawer.border_t_1().border_color(theme::line_strong());
                }

                let header = div()
                    .id("flyout-finished-toggle")
                    .debug_selector(|| "flyout-finished-toggle".into())
                    .role(Role::Button)
                    .aria_label("Finished tasks and agents")
                    .aria_expanded(is_open)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(fonts.font_brand))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child("Finished"),
                            )
                            .child(crate::ui::icon(
                                chevron,
                                px(fonts.icon_tiny),
                                theme::text_muted(),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_muted())
                            .child(SharedString::from(format!(
                                "{} done · {}",
                                done_total,
                                if is_open { "Hide" } else { "Show" }
                            ))),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_finished_drawer(window, cx);
                    }))
                    .on_a11y_action(
                        AccessibleAction::Click,
                        TileView::a11y_activator(cx, TileView::toggle_finished_drawer),
                    );
                drawer = drawer.child(header);

                if is_open {
                    // Every finished task and agent lives in one scrollable
                    // list — never a capped preview with a dead "+N" footer.
                    // The band stays bounded to a third of the card's height
                    // (at least 96 px) so the Active list above keeps room.
                    let finished_max_h = (card_max_h / 3.).clamp(96., 260.);
                    let finished_scroll = self.finished_scroll.clone();
                    let mut rows = div().flex().flex_col().w_full();
                    for &ix in &finished_tasks {
                        rows = rows.child(self.flyout_task_row(snap, ix, &snap.tasks[ix], cx));
                    }
                    if !finished_tasks.is_empty() && !finished_agents.is_empty() {
                        rows = rows.child(div().h(px(1.)).bg(theme::border_light()).my(px(2.)));
                    }
                    for agent in &finished_agents {
                        rows = rows.child(self.flyout_agent_row(snap, agent, cx));
                    }
                    drawer = drawer.child(
                        div()
                            .id("flyout-finished-scroll")
                            .debug_selector(|| "flyout-finished-scroll".into())
                            .w_full()
                            .max_h(px(finished_max_h))
                            .overflow_y_scroll()
                            .track_scroll(&finished_scroll)
                            .on_scroll(move |event, window, cx| {
                                warpui_kit_core::scroll::consume_wheel(
                                    &finished_scroll,
                                    event,
                                    window,
                                    cx,
                                )
                            })
                            .child(rows),
                    );
                }
                card = card.child(drawer);
            }

            let card_layer = div()
                .absolute()
                .top(px(head_top_win))
                .left(px(card_left))
                .w(px(card_w))
                .flex()
                .flex_col()
                .child(card);
            let viewport = window.viewport_size();
            let hosted = deferred(
                div()
                    .absolute()
                    .left(px(-x))
                    .top(px(-y))
                    .w(viewport.width)
                    .h(viewport.height)
                    .child(card_layer),
            );
            flyout = hosted.into_any_element();
        }
        flyout
    }

    fn toggle_finished_drawer(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.finished_open = !self.finished_open;
        cx.notify();
    }

    /// One task row in the family's `TaskStatus` grammar: active text is
    /// brightest, finished icon green (`SUCCESS_BRIGHT`) and text `text_dim`,
    /// spinner `BEHIND` for a live task.
    fn flyout_task_row(
        &self,
        snap: &TileSnap,
        task_ix: usize,
        task: &crate::store::TaskItem,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let (icon, text) = match task.status {
            TaskStatus::Completed => (
                crate::ui::icon(
                    "icons/icon-circle-check.svg",
                    px(fonts.icon_small),
                    theme::SUCCESS_BRIGHT,
                )
                .into_any_element(),
                theme::text_dim(),
            ),
            TaskStatus::InProgress => (
                tip(
                    div()
                        .id(SharedString::from(format!("task-status-{task_ix}")))
                        .role(Role::Status)
                        .aria_label("Running task")
                        .flex()
                        .items_center()
                        .child(motion::spinner(
                            "task-spinner",
                            "icons/icon-spinner.svg",
                            px(fonts.icon_small),
                            theme::BEHIND,
                        )),
                    "Running task",
                )
                .into_any_element(),
                theme::text(),
            ),
            TaskStatus::Cancelled => (
                crate::ui::icon(
                    "icons/icon-dash.svg",
                    px(fonts.icon_small),
                    theme::text_muted(),
                )
                .into_any_element(),
                theme::text_muted(),
            ),
            TaskStatus::Pending => (
                crate::ui::icon(
                    "icons/icon-clock.svg",
                    px(fonts.icon_small),
                    theme::text_muted(),
                )
                .into_any_element(),
                theme::text_dim(),
            ),
        };
        let fold_key = format!("flyout-task-{task_ix}");
        let expanded = self.expanded.contains(&fold_key);
        let mut label = div()
            .flex_1()
            .min_w_0()
            .text_size(px(fonts.font_body))
            .text_color(text)
            .child(SharedString::from(task.content.clone()));
        if !expanded {
            label = label.truncate();
        }
        div()
            .id(SharedString::from(format!("flyout-task-row-{task_ix}")))
            .debug_selector(|| "flyout-task-row".into())
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "Task {} — click to {}",
                task.content,
                if expanded { "collapse" } else { "expand" }
            )))
            .flex()
            .items_start()
            .gap_2()
            .py_1()
            .min_w_0()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme::HOVER))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if !this.expanded.remove(&fold_key) {
                    this.expanded.insert(fold_key.clone());
                }
                cx.notify();
            }))
            .child(
                div()
                    .h(px(fonts.font_body))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(icon),
            )
            .child(label)
            .into_any_element()
    }

    /// One agent row: opens the agent's chat, keeps the family's 6 px dot,
    /// `status_word()` line, chevron and live-only stop button.
    fn flyout_agent_row(
        &self,
        snap: &TileSnap,
        agent: &crate::store::RunningAgentItem,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let accent = snap.accent;
        let accent_text = snap.accent_text;
        let sid_open = agent.session_id.clone();
        let sid_stop = agent.session_id.clone();
        let is_subagent = agent.is_subagent;
        div()
            .id(gpui::ElementId::NamedInteger(
                "open-agent".into(),
                TileView::hash(&sid_open),
            ))
            .debug_selector(|| "flyout-agent-row".into())
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "Open agent {}, {}, under {}",
                agent.title,
                agent.status_word(),
                if agent.parent_title.is_empty() {
                    "this chat"
                } else {
                    agent.parent_title.as_str()
                },
            )))
            .flex()
            .items_center()
            .gap_2()
            .py_1()
            .min_w_0()
            .pl(px((fonts.font_meta * 0.9 * agent.depth as f32).min(48.)))
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme::HOVER))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                // the row opened the chat the flyout belongs to:
                // leaving the flyout up would cover its transcript
                this.flyout_open = false;
                let store = this.store.clone();
                store.update(cx, |s, cx| {
                    if is_subagent {
                        s.open_subagent_session(&sid_open, cx);
                    } else {
                        s.open_running(&sid_open, cx);
                    }
                });
                cx.notify();
            }))
            .child(
                div()
                    .id(gpui::ElementId::NamedInteger(
                        "agent-status".into(),
                        TileView::hash(agent.title.as_str()),
                    ))
                    .role(Role::Status)
                    .aria_label(SharedString::from(format!(
                        "{} is {}",
                        agent.title,
                        agent.status_word()
                    )))
                    .size(px(6.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(if agent.is_running {
                        accent
                    } else {
                        theme::text_muted()
                    }),
            )
            .when(agent.is_subagent, |d| {
                d.child(crate::ui::icon(
                    "icons/icon-play.svg",
                    px(fonts.icon_nano),
                    if agent.is_running {
                        accent
                    } else {
                        theme::text_muted()
                    },
                ))
            })
            .when(agent.needs_attention, |d| {
                d.child(crate::ui::icon(
                    "icons/icon-warn.svg",
                    px(fonts.icon_medium),
                    theme::WARN,
                ))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text())
                            .truncate()
                            .child(SharedString::from(agent.title.clone())),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(fonts.font_meta))
                            .text_color(if agent.needs_attention {
                                theme::WARN
                            } else if agent.is_running {
                                accent_text
                            } else {
                                theme::text_muted()
                            })
                            .child(SharedString::from(agent.status_word())),
                    )
                    .when(snap.multiple_workspaces, |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(fonts.font_meta))
                                .text_color(theme::text_muted())
                                .child(SharedString::from(agent.workspace.clone())),
                        )
                    }),
            )
            .child(crate::ui::icon(
                "icons/icon-chevron-right.svg",
                px(fonts.icon_tiny),
                theme::text_muted(),
            ))
            .when(agent.is_running, |d| {
                d.child(
                    div()
                        .id(gpui::ElementId::NamedInteger(
                            "stop-agent".into(),
                            TileView::hash(&sid_stop),
                        ))
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!("Stop agent {}", agent.title)))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .p_1()
                        .rounded_sm()
                        .hover(|s| s.bg(theme::HOVER))
                        .on_click({
                            let store = self.store.clone();
                            move |_, _, cx| {
                                cx.stop_propagation(); // the row under this button must not open
                                store.update(cx, |s, cx| s.stop_running(&sid_stop, cx));
                            }
                        })
                        .child(crate::ui::icon(
                            "icons/icon-stop.svg",
                            px(fonts.icon_small),
                            theme::text_muted(),
                        )),
                )
            })
            .into_any_element()
    }

    /// Create (once) the filtered model dropdown for the composer pill. It
    /// applies picks and closes itself through these callbacks; the tile is
    /// held weakly so picker ↔ tile can't keep each other alive.
    fn ensure_model_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<FilteredPicker> {
        if let Some(picker) = &self.model_picker {
            return picker.clone();
        }
        let store = self.store.clone();
        let key = self.key.clone();
        let tile = cx.entity().downgrade();
        let selected = {
            let store = store.clone();
            let key = key.clone();
            Box::new(move |cx: &App| {
                store
                    .read(cx)
                    .tile_by_key(&key)
                    .and_then(|t| t.selected_model.clone())
                    .filter(|m| m != DEFAULT_MODEL_ENTRY)
                    .unwrap_or_default()
            }) as Box<dyn Fn(&App) -> String>
        };
        let pick = {
            let store = store.clone();
            let key = key.clone();
            let tile = tile.clone();
            Box::new(move |value: &str, cx: &mut App| {
                let model = if value.is_empty() {
                    Some(DEFAULT_MODEL_ENTRY.into())
                } else {
                    Some(value.to_string())
                };
                store.update(cx, |s, _| s.set_tile_model(&key, model));
                if let Some(tile) = tile.upgrade() {
                    tile.update(cx, |tv, cx| {
                        tv.picker = None;
                        cx.notify();
                    });
                }
            }) as Box<dyn Fn(&str, &mut App)>
        };
        let close = {
            let tile = tile.clone();
            Box::new(move |cx: &mut App| {
                if let Some(tile) = tile.upgrade() {
                    tile.update(cx, |tv, cx| {
                        tv.picker = None;
                        cx.notify();
                    });
                }
            }) as Box<dyn Fn(&mut App)>
        };
        let picker = composer_model_picker(&store, key.clone(), selected, pick, close, window, cx);
        self.model_picker = Some(picker.clone());
        picker
    }

    /// Model/variant/agent dropdown, anchored to the composer's own pill.
    /// Model is the filtered picker entity (filter typing repaints only it);
    /// variant and agent stay flat server lists. Every card mounts in a
    /// window-level deferred layer so the tile's `overflow_hidden` neither
    /// clips the card above a short tile nor shrinks its click-outside catcher
    /// to one tile.
    fn render_picker(
        &mut self,
        snap: &TileSnap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let origin = self.origin.get();
        let viewport = window.viewport_size();
        let mut picker_el: gpui::AnyElement = div().into_any_element();
        if let Some(kind) = self.picker {
            match kind {
                PickerKind::Model => {
                    let picker = self.ensure_model_picker(window, cx);
                    picker_el = popup_window_host(origin, viewport, picker.into_any_element());
                }
                PickerKind::Variant | PickerKind::Agent => {
                    let entries: Vec<String> = match kind {
                        PickerKind::Variant => {
                            let store = self.store.read(cx);
                            store
                                .tile_by_key(&self.key)
                                .map(|t| t.variants.clone())
                                .unwrap_or_default()
                        }
                        PickerKind::Agent => {
                            let store = self.store.read(cx);
                            store.agents.clone()
                        }
                        PickerKind::Model => unreachable!(),
                    };
                    let selected_now = match kind {
                        PickerKind::Variant => snap.selected_variant.clone(),
                        PickerKind::Agent => {
                            if snap.selected_agent.is_empty() {
                                crate::store::DEFAULT_AGENT_ENTRY.to_string()
                            } else {
                                snap.selected_agent.clone()
                            }
                        }
                        PickerKind::Model => unreachable!(),
                    };
                    let kind_tag = match kind {
                        PickerKind::Model => 0u64,
                        PickerKind::Variant => 1,
                        PickerKind::Agent => 2,
                    };
                    let mut menu = div()
                        .id("picker-list")
                        .flex()
                        .flex_col()
                        .w(px(240.))
                        .max_h(px(260.))
                        .overflow_y_scroll();
                    for entry in &entries {
                        let value = entry.clone();
                        let is_sentinel = value.starts_with('(');
                        let is_selected = *entry == selected_now;
                        let key = format!("pk{kind_tag}{value}");
                        let row_selector = format!(
                            "pkopt{kind_tag}-{}",
                            entry.replace(['/', ' ', '(', ')'], "-")
                        );
                        menu = menu.child(
                            div()
                                .id(gpui::ElementId::NamedInteger(
                                    "pkrow".into(),
                                    TileView::hash(&key),
                                ))
                                .debug_selector(move || row_selector.clone())
                                .role(Role::ListBoxOption)
                                .aria_label(SharedString::from(value.clone()))
                                .aria_selected(is_selected)
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .text_size(px(fonts.font_body))
                                .text_color(if is_selected {
                                    theme::accent_ink()
                                } else {
                                    theme::text()
                                })
                                .when(is_selected, |d| d.bg(theme::HOVER))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::HOVER))
                                .on_click({
                                    let value = value.clone();
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        let kind = this.picker.take();
                                        this.picker_trigger = None;
                                        let key = this.key.clone();
                                        let store = this.store.clone();
                                        let value = value.clone();
                                        store.update(cx, move |s, _| match kind {
                                            Some(PickerKind::Model) => {
                                                s.set_tile_model(
                                                    &key,
                                                    if is_sentinel {
                                                        Some("(server default)".into())
                                                    } else {
                                                        Some(value)
                                                    },
                                                );
                                            }
                                            Some(PickerKind::Variant) => {
                                                s.set_tile_variant(
                                                    &key,
                                                    if is_sentinel {
                                                        Some("(default)".into())
                                                    } else {
                                                        Some(value)
                                                    },
                                                );
                                            }
                                            Some(PickerKind::Agent) => {
                                                s.set_tile_agent(
                                                    &key,
                                                    if is_sentinel {
                                                        Some("(default build)".into())
                                                    } else {
                                                        Some(value)
                                                    },
                                                );
                                            }
                                            None => {}
                                        });
                                        cx.notify();
                                    })
                                })
                                .child(
                                    div()
                                        .size(px(fonts.icon_small))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(is_selected, |marker| {
                                            marker.child(crate::ui::icon(
                                                "icons/icon-check.svg",
                                                px(fonts.icon_small),
                                                theme::accent_ink(),
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(SharedString::from(value)),
                                ),
                        );
                    }
                    let menu_card = popover_card()
                        .debug_selector(|| "tile-picker-card".into())
                        .child(menu);
                    let card = match self.picker_trigger {
                        // Above the pill, left-aligned with it; `anchored`
                        // flips below when the window top has no room and
                        // snaps to the window's edges.
                        Some(trigger) => anchored()
                            .anchor(Anchor::BottomLeft)
                            .attach(trigger, Anchor::TopLeft)
                            .offset(gpui::point(px(0.), px(-8.)))
                            .snap_to_window_with_margin(px(8.))
                            .child(menu_card)
                            .into_any_element(),
                        None => div()
                            .absolute()
                            .bottom_10()
                            .right_8()
                            .child(menu_card)
                            .into_any_element(),
                    };
                    let catcher = div()
                        .id("picker-catcher")
                        .debug_selector(|| "picker-catcher".into())
                        .absolute()
                        .inset_0()
                        // hitbox hover is geometric in gpui: without occlusion the
                        // composer/transcript under the dropdown keeps receiving clicks
                        .occlude()
                        // click-elsewhere dismiss; menu rows are children, so they
                        // stay above the catcher and keep working
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.picker = None;
                            this.picker_trigger = None;
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape" {
                                this.picker = None;
                                this.picker_trigger = None;
                                cx.notify();
                                cx.stop_propagation();
                            }
                        }))
                        .child(card);
                    picker_el = popup_window_host(origin, viewport, catcher.into_any_element());
                }
            }
        }
        picker_el
    }

    /// The right-click context menu over transcript items.
    fn render_menu(&mut self, snap: &TileSnap, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let tile_entity = cx.entity();
        let mut menu_el: gpui::AnyElement = div().into_any_element();
        if let Some(menu) = self.menu.clone() {
            // click-elsewhere catcher closes the menu. Must close on full click,
            // not mouse-down: a down-handler unmounts the menu rows before
            // their on_click (mouse-up) can run, so actions never fire.
            let close_entity = tile_entity.clone();
            let mut rows = div().flex().flex_col();
            for (ix, item) in menu.items.iter().enumerate() {
                // The tile menu is the image menu now: a user message's
                // actions live in its markdown editor's host menu.
                let label = "Copy image";
                let tile_entity = tile_entity.clone();
                let png = match item {
                    ContextMenu::CopyImage { png } => png.clone(),
                };
                let row_selector: &'static str = if ix == 0 {
                    "tile-menu-row-0"
                } else {
                    "tile-menu-row-more"
                };
                rows = rows.child(div().debug_selector(move || row_selector.into()).child(
                    menu_row(
                        gpui::ElementId::NamedInteger("menu-row".into(), ix as u64),
                        label,
                        // the image menu has no keyboard shortcut
                        None,
                        false,
                        fonts.font_body,
                        move |_, _, cx| {
                            let image = gpui::Image {
                                format: ImageFormat::Png,
                                bytes: png.as_ref().clone(),
                                id: 0,
                            };
                            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image));
                            tile_entity.update(cx, |tv, cx| {
                                tv.menu = None;
                                cx.notify();
                            });
                        },
                    ),
                ));
            }
            menu_el = div()
                .id("menu-catcher")
                .absolute()
                .inset_0()
                // hitbox hover is geometric in gpui: without occlusion the
                // message/composer under a menu item receives the same click
                .occlude()
                .on_click(move |_, _, cx| {
                    close_entity.update(cx, |tv, cx| {
                        tv.menu = None;
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .absolute()
                        .left(px(menu.x))
                        .top(px(menu.y))
                        .debug_selector(|| "tile-menu".into())
                        .child(popover_card().min_w(px(180.)).child(rows)),
                )
                .into_any_element();
        }
        menu_el
    }

    /// The composer frame: attachment strip, textarea, bottom row, and the
    /// slash/fill popovers anchored above it.
    fn render_composer_frame(
        &mut self,
        snap: &TileSnap,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = snap.fonts;
        let accent = snap.accent;
        let accent_text = snap.accent_text;
        let attachments_el = self.render_attachments(snap);
        let pills = self.render_pills(snap, cx);
        let prompt_action = if snap.prompt_optimizing {
            Some(self.render_prompt_wand(snap, cx))
        } else if snap.prompt_optimize_undo {
            Some(self.render_prompt_undo(snap, cx))
        } else if snap.prompt_optimizer_enabled {
            Some(self.render_prompt_wand(snap, cx))
        } else {
            None
        };
        let composer_focus_is = self.composer_focused;
        // (pad top, pad bottom, field height, field pad) — the room's ladder,
        // so a short pane closes the composer up before the transcript pays
        let room = snap.room.composer();

        let bottom_row = div()
            .debug_selector(|| "composer-row".into())
            .flex()
            .items_center()
            .min_w_0()
            .gap_1p5()
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    // A row this tight cannot pay for the air between four
                    // glyph controls, and the pills beside them are what the
                    // room is for: they close up rather than push the effort
                    // out of the row.
                    .when(snap.density.toggle_words(), |d| d.gap_0p5())
                    .child(
                        tip(
                            div()
                                .id("attach")
                                .role(Role::Button)
                                .aria_label("Attach files")
                                .cursor_pointer()
                                .p_1()
                                .rounded(px(4.))
                                .text_color(theme::text_muted())
                                .hover(|s| s.bg(theme::raised()).text_color(accent_text))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_files(window, cx);
                                })),
                            "Attach files",
                        )
                        .child(crate::ui::icon(
                            // a clip, not a plus: "+" is the app's *new chat*
                            "icons/icon-paperclip.svg",
                            px(fonts.icon_small),
                            theme::text_muted(),
                        )),
                    )
                    .child(
                        tip(
                            div()
                                .id("allow-toggle")
                                .debug_selector(|| "allow-toggle".into())
                                // icon and its word share one line: the row
                                // is the control, and a word under it made
                                // the button taller than its neighbour
                                .flex()
                                .items_center()
                                .gap_0p5()
                                .role(Role::Button)
                                .aria_label("Auto-allow tool permissions")
                                .aria_toggled(if snap.allow_on {
                                    Toggled::True
                                } else {
                                    Toggled::False
                                })
                                .cursor_pointer()
                                .p_1()
                                .rounded(px(4.))
                                .hover(|s| s.bg(theme::raised()))
                                .on_click({
                                    let store = self.store.clone();
                                    move |_, _, cx| {
                                        store.update(cx, |s, cx| {
                                            s.set_auto_allow(!s.auto_allow, cx);
                                        });
                                    }
                                }),
                            "Auto-allow tool permissions",
                        )
                        .child(if snap.allow_on {
                            crate::ui::icon(
                                "icons/icon-shield-filled.svg",
                                px(fonts.icon_small),
                                theme::WARN,
                            )
                        } else {
                            crate::ui::icon(
                                "icons/icon-shield.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )
                        }), // The shield says it alone: filled and in WARN when
                            // auto-allow is armed, outline and muted when it is
                            // not. The word beside it spent 78 px of the composer
                            // row on a state the glyph already carries, and it was
                            // the first thing a narrow pane had to drop anyway.
                    )
                    .child(
                        tip(
                            div()
                                .id("mcp-toggle")
                                .debug_selector(|| "mcp-toggle".into())
                                .flex()
                                .items_center()
                                .gap_0p5()
                                .role(Role::Button)
                                .aria_label("Toggle MCP servers")
                                .aria_toggled(if snap.mcp_on {
                                    Toggled::True
                                } else {
                                    Toggled::False
                                })
                                .when(!snap.has_mcp, |d| d.opacity(0.4))
                                .cursor_pointer()
                                .p_1()
                                .rounded(px(4.))
                                .hover(|s| s.bg(theme::raised()))
                                .on_click({
                                    let store = self.store.clone();
                                    let key = self.key.clone();
                                    move |_, _, cx| {
                                        store.update(cx, |s, cx| s.toggle_mcp(&key, cx));
                                    }
                                }),
                            "Toggle MCP servers",
                        )
                        // the lit plug gets its own hue like the shield's
                        // WARN: teal, unused elsewhere in this app, so the
                        // three composer toggles read apart at a glance
                        .child(if snap.mcp_on {
                            crate::ui::icon(
                                "icons/icon-plug.svg",
                                px(fonts.icon_small),
                                theme::BRANCH,
                            )
                        } else {
                            crate::ui::icon(
                                "icons/icon-plug.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )
                        })
                        .when(snap.has_mcp, |d| {
                            d.child(toggle_word(snap.mcp_on, "MCP", fonts, snap.density))
                        }),
                    )
                    // the worktree toggle is a sibling of the other toggles,
                    // never a child of one: nesting it put the branch under
                    // the plug and made the whole cluster two rows tall
                    .when(snap.worktree_visible, |toggles| {
                        toggles.child(
                            tip(
                                div()
                                    .id("worktree-toggle")
                                    .debug_selector(|| "worktree-toggle".into())
                                    .flex()
                                    .items_center()
                                    .gap_0p5()
                                    .role(Role::Button)
                                    .aria_label(if snap.worktree_creating {
                                        "Creating the worktree"
                                    } else {
                                        "Worktree — give this chat its own checkout"
                                    })
                                    .aria_toggled(if snap.worktree_on {
                                        Toggled::True
                                    } else {
                                        Toggled::False
                                    })
                                    .when(snap.worktree_locked, |d| d.opacity(0.5))
                                    .cursor_pointer()
                                    .p_1()
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(theme::raised()))
                                    .on_click({
                                        let store = self.store.clone();
                                        let key = self.key.clone();
                                        move |_, _, cx| {
                                            store.update(cx, |s, cx| {
                                                s.toggle_worktree(&key, cx);
                                            });
                                        }
                                    }),
                                if snap.worktree_creating {
                                    "Creating the worktree"
                                } else if snap.worktree_on {
                                    "Worktree on — this chat has its own checkout"
                                } else {
                                    "Worktree — give this chat its own checkout"
                                },
                            )
                            .child(if snap.worktree_creating {
                                motion::spinner(
                                    "worktree-spinner",
                                    "icons/icon-spinner.svg",
                                    px(fonts.icon_small),
                                    theme::text_muted(),
                                )
                            } else if snap.worktree_on {
                                crate::ui::icon(
                                    "icons/icon-branch.svg",
                                    px(fonts.icon_small),
                                    theme::BRANCH,
                                )
                                .into_any_element()
                            } else {
                                crate::ui::icon(
                                    "icons/icon-branch.svg",
                                    px(fonts.icon_small),
                                    theme::text_muted(),
                                )
                                .into_any_element()
                            })
                            .child(toggle_word(
                                snap.worktree_on,
                                "worktree",
                                fonts,
                                snap.density,
                            )),
                        )
                    }),
            )
            .child(pills)
            .child(self.render_send_button(snap));

        // slash-menu / fill-in popovers hover above the composer frame; the
        // menu is its own leaf — keystrokes re-filter it without touching
        // this tile (see SuggestMenu)
        let slash_el = self.suggest.clone();

        // the composer is the tile's foot, not a box inside it: a quiet
        // hairline, the well field, then the pill row on the tile itself
        div()
            // anchors the popovers and scopes the slash-menu key
            // bindings ("Composer > Input") to this frame only
            .relative()
            .key_context("Composer")
            .flex_shrink_0()
            // Concept 1's composer is the tile's foot, not a box inside it: the
            // tile's own 20 sides, and the air around the field from the room's
            // ladder — a short pane closes it up before the transcript pays.
            .px(px(shell::scaled(TILE_PAD_X)))
            .pt(px(shell::scaled(room.0)))
            .pb(px(shell::scaled(room.1)))
            .border_t_1()
            .border_color(theme::border_light())
            .flex()
            .flex_col()
            .gap_2()
            .child(attachments_el)
            .child(
                div()
                    // The family's field radius and the accent ink while it
                    // holds focus; its height is the room's, 42 at full.
                    .relative()
                    .debug_selector(|| "composer-well".into())
                    .min_h(px(shell::scaled(room.2)))
                    .rounded(px(6.))
                    .border_1()
                    // the design's `textarea.area`: the default `line`, the
                    // accent ink while it holds focus
                    .when(composer_focus_is, |d| d.border_color(accent_text))
                    .when(!composer_focus_is, |d| d.border_color(theme::hairline()))
                    .bg(theme::well())
                    .py(px(shell::scaled(room.3)))
                    .px(px(shell::scaled(12.)))
                    .flex()
                    // files dragged from the file manager land here as attachments
                    .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| {
                        style.border_color(accent)
                    })
                    .on_drop({
                        let store = self.store.clone();
                        let key = self.key.clone();
                        move |paths: &gpui::ExternalPaths, _, cx| {
                            let paths: Vec<std::path::PathBuf> = paths.paths().to_vec();
                            let key = key.clone();
                            store.update(cx, move |s, cx| s.attach_paths(&key, &paths, cx));
                        }
                    })
                    .on_mouse_down(MouseButton::Left, {
                        let composer = self.composer.clone();
                        move |_, window, cx| {
                            let handle = composer.read(cx).focus_handle(cx).clone();
                            window.focus(&handle, cx);
                        }
                    })
                    // The leaf view owns the kit element: keystrokes re-render
                    // it alone, never this tile (see ComposerField). The wand
                    // floats over the well's top-right corner instead of
                    // claiming a column beside the text.
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(prompt_action.is_some(), |row| row.pr_8())
                            .child(div().flex_1().min_h_0().child(self.composer_field.clone())),
                    )
                    .when_some(prompt_action, |well, action| {
                        well.child(
                            div()
                                .debug_selector(|| "prompt-wand-float".into())
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .rounded(px(6.))
                                .bg(theme::well())
                                .child(action),
                        )
                    }),
            )
            .child(bottom_row)
            .child(slash_el)
            .into_any_element()
    }

    fn action_composer_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.composer.clone();
        if !state.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let before = state.read(cx).cursor();
        let focus = state.read(cx).focus_handle(cx).clone();
        focus.dispatch_action(&MoveUp, window, cx);
        let moved = state.read(cx).cursor() != before;
        if !moved {
            let key = self.key.clone();
            self.store
                .update(cx, |s, _| s.cycle_prompt_history(&key, true));
        }
    }

    fn action_composer_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.composer.clone();
        if !state.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let before = state.read(cx).cursor();
        let focus = state.read(cx).focus_handle(cx).clone();
        focus.dispatch_action(&MoveDown, window, cx);
        let moved = state.read(cx).cursor() != before;
        if !moved {
            let key = self.key.clone();
            self.store
                .update(cx, |s, _| s.cycle_prompt_history(&key, false));
        }
    }

    fn action_focus_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_prev(cx);
    }

    fn action_slash_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // the menu leaf owns the selection; moving it notifies only the leaf
        if self.suggest.read(cx).open {
            self.suggest
                .update(cx, |menu, cx| menu.move_selection(-1, cx));
            return;
        }
        // stock composer up-key: caret move, else per-tile history
        self.action_composer_up(window, cx);
    }

    fn action_slash_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.suggest.read(cx).open {
            self.suggest
                .update(cx, |menu, cx| menu.move_selection(1, cx));
            return;
        }
        self.action_composer_down(window, cx);
    }

    fn action_slash_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.suggest.read(cx).open {
            // split acceptance: compute + close in the leaf, composer
            // write-back here — re-entering TileView from inside its own
            // action context would panic (entity already being updated).
            if let Some(text) = self.suggest.read(cx).compute_acceptance(cx) {
                self.suggest
                    .update(cx, |menu, cx| menu.close_after_accept(cx));
                self.insert_composer_text(text, window, cx);
                return;
            }
            // Nothing to accept: the menu steps aside and Enter sends, so a
            // message ending in an unknown `/word` or `@word` is not stuck.
            self.suggest.update(cx, |menu, cx| {
                menu.open = false;
                menu.dismissed = true;
                cx.notify();
            });
        }
        let state = self.composer.clone();
        if state.read(cx).focus_handle(cx).is_focused(window) {
            let focus = state.read(cx).focus_handle(cx).clone();
            focus.dispatch_action(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
        }
    }

    fn action_slash_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.suggest.read(cx).open {
            // close and leave the typed text as-is; the menu stays closed
            // until the text changes, and the inserted-body case re-arms via
            // acceptance the same way
            self.suggest.update(cx, |menu, cx| {
                menu.open = false;
                menu.dismissed = true;
                cx.notify();
            });
            return;
        }
        let state = self.composer.clone();
        if state.read(cx).focus_handle(cx).is_focused(window) {
            let focus = state.read(cx).focus_handle(cx).clone();
            focus.dispatch_action(&Escape, window, cx);
        }
    }
    /// A cheap content fingerprint for the cache-prune key set: row keys, the
    /// tool/question sub-keys derived from them, attachments and the fold
    /// revision. Text changes under the same ids do not move it (the prune
    /// set is about which keys exist, not their contents).
    fn live_fingerprint(
        rows: &[Row],
        items: &[Arc<ChatItem>],
        attachments: &[crate::store::AttachmentItem],
        fold_rev: u64,
    ) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for row in rows {
            row.key().hash(&mut hasher);
            match row {
                Row::Item { index, .. } => {
                    if let Some(item) = items.get(*index) {
                        Self::item_state_fingerprint(item, &mut hasher);
                    }
                }
                // the beat owns no cache slot: its text is the picture
                Row::Thinking { .. } | Row::DayBoundary { .. } => {}
                // an open group adds its members' title/details slots, which
                // is what `fold_rev` also moves; a fold that adds a sub-key
                // without changing the shape moves the fold revision
                Row::ToolGroup { open, members, .. } => {
                    open.hash(&mut hasher);
                    for (index, _) in members {
                        if *open && let Some(item) = items.get(*index) {
                            Self::item_state_fingerprint(item, &mut hasher);
                        }
                    }
                }
            }
        }
        attachments.len().hash(&mut hasher);
        for attachment in attachments {
            attachment.key.hash(&mut hasher);
        }
        fold_rev.hash(&mut hasher);
        hasher.finish()
    }

    /// The cache keys `rows` may keep: every item id, the tool sub-surfaces
    /// the transcript actually draws (a folded group hides its members'
    /// title/details), question input keys and attachments.
    fn live_keys(
        rows: &[Row],
        items: &[Arc<ChatItem>],
        attachments: &[crate::store::AttachmentItem],
    ) -> (HashSet<String>, HashSet<String>) {
        let mut live = HashSet::new();
        let mut questions = HashSet::new();
        for row in rows {
            match row {
                Row::Item { index, id, .. } => {
                    live.insert(id.clone());
                    let Some(item) = items.get(*index) else {
                        continue;
                    };
                    Self::item_sub_keys(id, item, &mut live);
                    if let ChatItem::Question(question) = item.as_ref() {
                        for qi in 0..question.questions.len() {
                            questions.insert(format!("{}#{qi}", question.id));
                        }
                    }
                }
                Row::ToolGroup { members, open, .. } => {
                    for (index, id) in members {
                        live.insert(id.clone());
                        if *open && let Some(item) = items.get(*index) {
                            Self::item_sub_keys(id, item, &mut live);
                        }
                    }
                }
                Row::Thinking { .. } | Row::DayBoundary { .. } => {}
            }
        }
        live.extend(attachments.iter().map(|a| format!("att{}", a.key)));
        (live, questions)
    }

    /// The derived cache keys of one item: the text slots a tool row or a
    /// question card owns besides its own id.
    fn item_sub_keys(id: &str, item: &ChatItem, live: &mut HashSet<String>) {
        match item {
            ChatItem::UserMessage { attachments, .. } => {
                for index in 0..attachments.len() {
                    live.insert(format!("{id}:att{index}"));
                }
            }
            ChatItem::Tool(tool) => {
                live.insert(format!("{id}:title"));
                if tool.has_details() {
                    live.insert(format!("{id}:details"));
                }
            }
            ChatItem::Question(question) => {
                for qi in 0..question.questions.len() {
                    live.insert(format!("{id}#{qi}"));
                }
                if question.resolution.is_some() {
                    live.insert(format!("{id}:res"));
                }
            }
            _ => {}
        }
    }

    /// The state bits of one item that decide which cache keys exist: a tool's
    /// details slot, a question's input and resolution slots. The item's id is
    /// hashed by the caller.
    fn item_state_fingerprint(item: &ChatItem, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash as _;
        match item {
            ChatItem::Tool(tool) => {
                true.hash(hasher);
                tool.has_details().hash(hasher);
            }
            ChatItem::Question(question) => {
                false.hash(hasher);
                question.questions.len().hash(hasher);
                question.resolution.is_some().hash(hasher);
            }
            ChatItem::UserMessage { attachments, .. } => {
                1u8.hash(hasher);
                attachments.len().hash(hasher);
                for attachment in attachments {
                    attachment.key.hash(hasher);
                    attachment.data.len().hash(hasher);
                }
            }
            _ => 0u8.hash(hasher),
        }
    }
}

impl Render for TileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let mut snap = {
            let store = self.store.read(cx);
            let Some(tile) = store.tile_by_key(&self.key) else {
                return div().into_any_element();
            };
            let (has_mcp, mcp_on) = store.mcp_state(&self.key);
            let worktree = store.worktree_view(&self.key);
            // A chat that waits on a person is not working, even when the run
            // that asked is still live: the card is what the next move is, and
            // an animated beat beside "Needs approval" says two things at once.
            // Every surface that turns on "the agent is working" reads this one
            // answer — the beat, its row, and the transcript's rebuild.
            let working = tile.is_busy(store) && !tile.is_waiting();
            let is_connected = store.tile_connected(tile);
            let prompt_optimizing = store.prompt_optimizing(&self.key);
            let optimizer = store.prompt_optimizer_ready();
            let prompt_optimizer_enabled = store.settings.prompt_optimizer.enabled;
            let prompt_optimize_undo = tile.prompt_optimize_undo_available();
            let draft_empty = tile.input.trim().is_empty();
            let prompt_optimize_ready =
                !draft_empty && is_connected && !prompt_optimizing && optimizer.is_ok();
            let prompt_optimize_tooltip = if prompt_optimizing {
                "Cancel prompt optimization".to_string()
            } else if draft_empty {
                "Optimize prompt — write something first".to_string()
            } else if !is_connected {
                "Optimize prompt — not connected to the runtime".to_string()
            } else {
                match &optimizer {
                    Ok(_) => {
                        let model = tile.selected_model_short();
                        let model = if model.is_empty() || model == DEFAULT_MODEL_ENTRY {
                            "server default".to_string()
                        } else {
                            model
                        };
                        format!(
                            "Optimize prompt for {model} · {} · effort off",
                            tile.harness.label()
                        )
                    }
                    Err(reason) => (*reason).to_string(),
                }
            };
            TileSnap {
                fonts: store.fonts,
                accent: store.accent.accent,
                accent_text: store.accent.text,
                input: tile.input.clone(),
                is_busy: tile.is_busy(store),
                working,
                is_connected,
                prompt_optimizing,
                prompt_optimizer_enabled,
                prompt_optimize_ready,
                prompt_optimize_tooltip,
                prompt_optimize_undo,
                is_reconnecting: store.stream_reconnecting(tile.session_id.as_deref()),
                is_stream_down: store.stream_down(tile.session_id.as_deref()),
                is_focused: tile.is_focused,
                title: tile.title.clone(),
                workspace: store.tile_workspace_name(&self.key),
                workspace_branch: store.tile_workspace_branch(&self.key),
                worktree: store.tile_worktree_identity(&self.key),
                ctx: tile.context_text.clone().unwrap_or_default(),
                ctx_frac: tile.context_frac,
                has_ctx: tile.has_context(),
                // built only when the items or the folds moved: a scroll
                // repaint reuses the rows (see rows_match)
                rows: (!self.rows_match(&tile.items, working))
                    .then(|| transcript_rows(&tile.items, &self.expanded, working)),
                queue_keys: tile.queue_rows.clone(),
                // Only the entries this tile draws. The store's queue is
                // every chat's, so cloning it here copied every other chat's
                // messages — text, attachment bytes and all — per frame.
                queue: tile
                    .queue_rows
                    .iter()
                    .filter_map(|key| store.queue.iter().find(|entry| entry.key == *key))
                    .cloned()
                    .collect(),
                attachments: tile.attachments.clone(),
                has_queue: tile.has_queue_rows(),
                has_messages: tile.has_messages(),
                watched: store.is_watched_session(tile.session_id.as_deref()),
                has_variants: tile.has_variants(),
                selected_variant: tile.selected_variant.clone().unwrap_or_default(),
                selected_model_short: tile.selected_model_short(),
                selected_agent: tile.selected_agent.clone().unwrap_or_default(),
                has_agents: store.has_agents(),
                harness: tile.harness.clone(),
                harness_label: tile.harness.label(),
                harness_name_hidden: store.harness_label_redundant(&tile.harness),
                harness_locked: tile.session_id.is_some(),
                has_tasks_or_agents: tile.has_tasks_or_agents(),
                tasks: tile.tasks.clone(),
                tile_agents: tile.tile_agents.clone(),
                multiple_workspaces: store.multiple_workspaces(),
                waiting: waiting_word(tile.items.iter().map(Arc::as_ref)),
                last_activity_ms: tile.last_activity_ms(),
                density: self.density,
                room: self.room,
                overlay_epoch: store.overlay_epoch,
                allow_on: store.auto_allow,
                spring_seq: tile.flyout_spring,
                has_mcp,
                mcp_on,
                worktree_visible: worktree.visible,
                worktree_on: worktree.enabled,
                worktree_locked: worktree.locked,
                worktree_creating: worktree.creating,
                worktree_missing: worktree.missing,
            }
        };
        let fonts = snap.fonts;
        let accent = snap.accent;

        // external input changes (history, edit-queued) sync into the field;
        // the field's own text arrives via Change events (set_value emits
        // none), so the mirrored copy replaces a render-time entity read
        let composer_text_changed = snap.input != self.last_composer_text;
        if composer_text_changed && self.last_field_text != snap.input {
            let text = snap.input.clone();
            self.composer
                .update(cx, |field, cx| field.set_value(text, window, cx));
            self.last_field_text = snap.input.clone();
            // set_value emits no Change: nudge the suggest menu's filter to
            // the externally inserted text (the recompute is dismiss-safe)
            let text = snap.input.clone();
            self.suggest
                .update(cx, |menu, cx| menu.recompute(&text, true, cx));
        }
        self.last_composer_text = snap.input.clone();
        // Settings can change the active harness count while a tile is open:
        // re-sync the placeholder so a sole enabled harness stops naming
        // itself (and starts again when another harness is enabled).
        let placeholder = if snap.harness_name_hidden {
            "Ask…".to_string()
        } else {
            format!("Ask {}…", snap.harness_label)
        };
        if self.composer_placeholder != placeholder {
            self.composer_placeholder = placeholder.clone();
            self.composer.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx);
            });
        }

        // Another tile or the running panel opened its popover: only one
        // transient overlay belongs on screen at a time.
        if self.seen_overlay_epoch != snap.overlay_epoch {
            self.seen_overlay_epoch = snap.overlay_epoch;
            self.picker = None;
            self.picker_trigger = None;
            self.menu = None;
        }

        // A newly arrived task list or subagent springs the flyout open once;
        // once open it stays open until the user closes it themselves.
        if self.last_spring_seq != snap.spring_seq {
            self.last_spring_seq = snap.spring_seq;
            self.flyout_open = true;
        }

        // the transcript's rows: matched against the last render's, so a
        // streaming append splices one row into the list instead of rebuilding
        // the rows above it
        if let Some(rows) = snap.rows.take() {
            self.rows_fold_rev = self.fold_rev;
            self.sync_rows(rows);
        }
        // a text-size change moves every line; the list only invalidates its
        // cached heights on a width change, so drop them explicitly
        if self.last_font_body != fonts.font_body {
            self.last_font_body = fonts.font_body;
            self.list_state.remeasure();
        }

        // Cache entries only live as long as the transcript rows that serve
        // them; question inputs die with their question. Building the key set
        // costs a String per item plus a format! per sub-surface, so it is
        // rebuilt only when the content fingerprint moves — caret blinks,
        // scrolling and resizes reuse it.
        let fingerprint = {
            let store = self.store.read(cx);
            store.tile_by_key(&self.key).map(|tile| {
                Self::live_fingerprint(&self.rows, &tile.items, &snap.attachments, self.fold_rev)
            })
        };
        if let Some(fingerprint) = fingerprint
            && self.live_fingerprint != Some(fingerprint)
        {
            let (live, questions) = {
                let store = self.store.read(cx);
                let Some(tile) = store.tile_by_key(&self.key) else {
                    return div().into_any_element();
                };
                Self::live_keys(&self.rows, &tile.items, &snap.attachments)
            };
            self.live_keys = live;
            self.question_keys = questions;
            self.live_fingerprint = Some(fingerprint);
            // prune only when the set can have changed; `live_keys` is taken
            // out so the &mut self call does not see it borrowed
            let live = std::mem::take(&mut self.live_keys);
            self.prune_caches(&live, window, cx);
            self.live_keys = live;
        }
        self.question_inputs
            .retain(|k, _| self.question_keys.contains(k));

        // Concept 1's transcript: the list scrolls the tile's full width, and
        // every row keeps the 600 reading column centred inside it, so a wide
        // tile is used for more tiles rather than for longer lines. The list
        // builds only the rows its viewport (plus overdraw) covers.
        let rows = self.rows.clone();
        let tile = cx.entity().downgrade();
        let transcript = div()
            .id("transcript")
            .debug_selector(|| "transcript".into())
            .role(Role::Log)
            .aria_label("Transcript")
            // the transcript owns the keys after a click: arrows scroll it,
            // and the composer or a folded body keeps its own
            .track_focus(&self.transcript_focus)
            .on_key_down(cx.listener(|this, event, window, cx| {
                // The scroll keys keep the transcript: only a key this handler
                // leaves alone is a pane move, so `↑`/`↓`/`Home`/`End` never
                // hand the keyboard away mid-scroll.
                if this.handle_transcript_key(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                // The window registered the sidebar (when drawn) and every
                // mounted tile in grid order, so no wrapping and a hidden
                // neighbour simply has no stop.
                if let Some(dir) = pane_nav::direction(event)
                    && this
                        .pane_nav
                        .move_from(&this.transcript_focus, dir, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    // A press that a field inside the transcript already took
                    // must not be stolen back: bubble-phase listeners fire
                    // outside-in, so this handler runs *after* the field
                    // focused itself, and refocusing here pulled the caret out
                    // of the custom-answer box the person just pressed. A press
                    // is the transcript's only when nothing inside wants it.
                    if !this.transcript_focus.within_focused(window, cx) {
                        return;
                    }
                    if !this.transcript_focus.is_focused(window) {
                        window.focus(&this.transcript_focus, cx);
                    }
                }),
            )
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .px(px(shell::scaled(TILE_PAD_X)))
            .py(px(shell::scaled(TRANSCRIPT_PAD_Y)))
            .flex()
            .flex_col()
            .child(
                list(self.list_state.clone(), move |ix, window, cx| {
                    tile.update(cx, |this, cx| {
                        let Some(row) = rows.get(ix) else {
                            return div().into_any_element();
                        };
                        this.render_row(row, fonts, accent, window, cx)
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                })
                .flex_1()
                .min_h_0()
                .w_full(),
            );
        let transcript_empty = self.rows.is_empty();

        // mirrored for the button: a scroll event repaints the tile when the
        // follow state turns, and the render below reads the settled value
        self.following = self.list_state.is_following_tail();
        let jump_visible = !self.following && snap.has_messages;

        let header = self.render_header(&snap, cx);
        let queue_el = self.render_queue_strip(&snap, cx);
        if self.flyout_open && !self.flyout_was_open {
            self.flyout_scroll.set_offset(gpui::point(px(0.), px(0.)));
            self.finished_scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        self.flyout_was_open = self.flyout_open;
        let flyout = self.render_flyout(&snap, window, cx);
        let picker_el = self.render_picker(&snap, window, cx);
        let menu_el = self.render_menu(&snap, cx);
        let composer_frame = if snap.watched {
            div()
                .debug_selector(|| "tile-watched".into())
                .flex_shrink_0()
                .px_3()
                .py_2()
                .text_size(px(snap.fonts.font_meta))
                .text_color(theme::text_muted())
                .child("Another app runs this chat. Follow it here and answer it when it asks.")
                .into_any_element()
        } else {
            self.render_composer_frame(&snap, window, cx)
        };

        // an opened chat with no messages yet explains itself; the hint is a
        // plain overlay (no handlers), so wheel events reach the transcript
        // list underneath. A first turn that is already running is not empty:
        // its beat row is the transcript, so this overlay only speaks for a
        // chat with nothing to do.
        let empty_overlay = div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(crate::ui::icon(
                "icons/icon-spark.svg",
                px(32.),
                theme::text_muted(),
            ))
            .child(
                div()
                    .text_size(px(fonts.font_body))
                    .text_color(theme::text_muted())
                    .child("Nothing here yet — say hello, or / for commands · @ for files"),
            );
        let transcript_area = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(transcript)
            .when(transcript_empty, |d| d.child(empty_overlay));

        let root =
            div()
                .id(gpui::ElementId::NamedInteger(
                    "tile".into(),
                    TileView::hash(&self.key),
                ))
                .role(Role::Group)
                .aria_label(SharedString::from(format!("Chat: {}", snap.title)))
                // the a11y Click action (AT "press") lands here: same effect as
                // the mouse-down focus path below, and it makes the tile
                // discoverable/clickable by name in accessibility tooling
                .on_click(cx.listener({
                    let store = self.store.clone();
                    let key = self.key.clone();
                    move |_, _, _, cx| {
                        store.update(cx, |s, cx| s.focus_tile(&key, cx));
                    }
                }))
                // Concept 1's edge is drawn inside the tile: a hover ring, the
                // waiting amber, the focused copper — one inset box shadow, so
                // no state of the tile ever moves its neighbours.
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    if this.hovered != *hovered {
                        this.hovered = *hovered;
                        cx.notify();
                    }
                }))
                .relative()
                .size_full()
                // let the grid track shrink below long-word min-content
                .min_w_0()
                .flex()
                .flex_col()
                // Concept 1: a tile is square and flush with its neighbours.
                // Its own edge is not a border, because gpui paints a border
                // *after* the children — a border here would sit on top of the
                // state ring and cut two of its sides. The seam and the ring
                // are overlays painted last instead (see the two children at
                // the end of this node).
                .rounded(px(0.))
                .bg(theme::surface())
                .overflow_hidden()
                // composer-only key overrides (bound over the kit's "Input" context)
                .on_action(cx.listener(|this, _: &ComposerUp, window, cx| {
                    this.action_composer_up(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ComposerDown, window, cx| {
                    this.action_composer_down(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ComposerFocusPrev, window, cx| {
                    this.action_focus_prev(window, cx)
                }))
                // slash-menu keys (bound over "Composer > Input", see main.rs): while
                // the menu is open they own up/down/enter/escape; closed they fall
                // through to the exact stock behavior
                .on_action(cx.listener(|this, _: &ComposerSlashUp, window, cx| {
                    this.action_slash_up(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ComposerSlashDown, window, cx| {
                    this.action_slash_down(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ComposerSlashEnter, window, cx| {
                    this.action_slash_enter(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ComposerSlashEscape, window, cx| {
                    this.action_slash_escape(window, cx)
                }))
                .on_mouse_down(MouseButton::Left, {
                    let store = self.store.clone();
                    let key = self.key.clone();
                    move |_, _, cx| {
                        store.update(cx, |s, cx| s.focus_tile(&key, cx));
                    }
                })
                // The flyout stays open until explicitly closed; only the
                // transient image menu closes on a press outside the tile.
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    let mut closed = false;
                    if this.menu.is_some() {
                        this.menu = None;
                        closed = true;
                    }
                    if closed {
                        cx.notify();
                    }
                }))
                // paint-phase capture of the tile's window bounds, so right-click
                // positions can be turned into tile-local context-menu anchors
                // (same paint-listener pattern as the sidebar splitter)
                .child({
                    let origin = self.origin.clone();
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, _, _| {
                            origin.set((
                                bounds.origin.x.as_f32(),
                                bounds.origin.y.as_f32(),
                                bounds.size.width.as_f32(),
                                bounds.size.height.as_f32(),
                            ));
                        },
                    )
                    .absolute()
                    .size_full()
                })
                .child(header)
                .child(transcript_area)
                .when(jump_visible, |d| {
                    d.child(
                        tip(
                            div()
                                .absolute()
                                .bottom(px(150.))
                                .right_2()
                                .id("jump")
                                .role(Role::Button)
                                .aria_label("Jump to latest")
                                .rounded_full()
                                .border_1()
                                .border_color(theme::hairline())
                                .bg(theme::raised())
                                .p_2()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    // re-arm following: the list scrolls to the
                                    // end and stays there as the reply streams
                                    this.list_state.set_follow_mode(FollowMode::Tail);
                                    cx.notify();
                                })),
                            "Jump to latest",
                        )
                        .child(crate::ui::icon(
                            "icons/icon-arrow-down.svg",
                            px(fonts.icon_medium),
                            theme::text(),
                        )),
                    )
                })
                .when(snap.has_queue, |d| {
                    d.child(
                        div()
                            .id("queue-strip")
                            .debug_selector(|| "queue-strip-host".into())
                            // A cap in the tile's own units, not a fixed 150:
                            // the strip shares the tile with the transcript,
                            // and at 172 px of tile there is no 150 to give it.
                            // The share is the room's (see TileRoom).
                            .max_h(relative(snap.room.queue_share()))
                            .mx_2()
                            .mt_1p5()
                            .overflow_y_scroll()
                            .child(queue_el),
                    )
                })
                .child(composer_frame)
                .child(flyout)
                .child(picker_el)
                .child(menu_el)
                // The tile's two edges, painted last so nothing in the tile
                // (and no border of its own) can cover them.
                //
                // The seam first: a flush tile's right/bottom hairline is the
                // line the grid's top/left edge completes, so the pair draws
                // one shared line instead of a gap. Then the state ring: the
                // focused tile takes copper, a waiting one amber, a hovered one
                // `line-strong`. Both are overlays inside the bounds, so no
                // state of a tile ever moves its neighbour.
                .child(
                    div()
                        .debug_selector(|| "tile-seam".into())
                        .absolute()
                        .inset_0()
                        .border_r_1()
                        .border_b_1()
                        .border_color(theme::hairline()),
                )
                // Waiting outranks focus. An ask is the one state a person
                // must notice from across the screen, and a focused chat that
                // is blocked on them would otherwise spend the ring on copper
                // and say nothing about the card inside it.
                .child(state_ring(if snap.waiting.is_some() {
                    theme::CHANGES
                } else if snap.is_focused {
                    accent
                } else if self.hovered {
                    theme::line_strong()
                } else {
                    theme::hairline().opacity(0.)
                }));

        root.into_any_element()
    }
}

/// The slash/@ suggestion menu as its own leaf view, subscribed to the
/// composer's InputState directly: the filter re-evaluates on every
/// keystroke and repaints only this popup. The render-time state machine
/// it replaced could only run when some unrelated event repainted the
/// tile — since the composer leaf fix removed per-keystroke tile
/// repaints, the slash menu had gone stale mid-typing and the @ menu
/// lagged a network round-trip behind. The @-file search is debounced so
/// typing also stops firing one GET /find/file per character.
struct SuggestMenu {
    composer: Entity<TextareaState>,
    store: Entity<Store>,
    tile: Entity<TileView>,
    tile_key: String,
    /// focus mirror: reading the live focus handle in render would re-create
    /// the per-keystroke dependency
    focused: bool,
    /// open while the text is a bare `/command` name (server commands) or
    /// holds an active `@token` (file mentions); `selected` indexes the rows
    open: bool,
    mode: SuggestMode,
    selected: usize,
    /// Escape-closed menu: stays closed until the text changes (or the field
    /// blurs), so it doesn't spring back on its own
    dismissed: bool,
    /// byte offset of the `@` the file menu hangs from, and the query typed
    /// after it (the key file results are matched against)
    at_start: usize,
    at_query: String,
    /// the query a /find/file request last went out for, so repeats of the
    /// same token don't re-ask the server
    find_requested: Option<String>,
    /// query waiting out the debounce; replaced (and the timer restarted) by
    /// every keystroke
    pending_search: Option<String>,
    /// the in-flight debounce timer; dropping it cancels the wait
    search_task: Option<gpui::Task<()>>,
}

impl SuggestMenu {
    /// Server commands filtered by the text after the leading `/`
    /// (case-insensitive substring on the name; empty prefix lists all).
    fn command_matches(&self, text: &str, cx: &App) -> Vec<CommandInfo> {
        let prefix = text.get(1..).unwrap_or("");
        // the typed part is `/name` — cut at the first space so args don't
        // narrow the list away
        let prefix = prefix
            .split(char::is_whitespace)
            .next()
            .unwrap_or("")
            .to_lowercase();
        self.store
            .read(cx)
            .tile_commands(&self.tile_key)
            .iter()
            .filter(|c| prefix.is_empty() || c.name_lower.contains(&prefix))
            .cloned()
            .collect()
    }

    /// Visible row count of the live menu: commands match the typed prefix,
    /// files are the stored answer for the active @query (0 while in flight).
    fn visible(&self, text: &str, cx: &App) -> usize {
        match self.mode {
            SuggestMode::Commands => self.command_matches(text, cx).len().min(SLASH_MENU_VISIBLE),
            SuggestMode::Files => self
                .store
                .read(cx)
                .file_results_for(&self.tile_key, &self.at_query)
                .map(|p| p.len().min(SLASH_MENU_VISIBLE))
                .unwrap_or(0),
        }
    }

    /// Menu state machine: a leading `/` (still naming the command — once a
    /// space follows, args are being typed and the picker is done) opens the
    /// command menu, an active `@token` anywhere opens the file menu. No
    /// trigger, an escaped menu (until the text changes: `allow_reopen`), or
    /// an unfocused composer keeps both closed. A fresh open refreshes the
    /// command list; a changed @query re-arms the debounced file search.
    fn recompute(&mut self, text: &str, allow_reopen: bool, cx: &mut Context<Self>) {
        let at = at_token_start(text);
        let naming_command = text.starts_with('/') && !text[1..].contains(char::is_whitespace);
        let want = if naming_command {
            Some(SuggestMode::Commands)
        } else if at.is_some() {
            Some(SuggestMode::Files)
        } else {
            None
        };
        let menu_wanted = match want {
            Some(mode) if self.focused && (!self.dismissed || allow_reopen) => Some(mode),
            _ => None,
        };
        match (menu_wanted, want) {
            (Some(mode), _) => {
                if !self.open || self.mode != mode {
                    self.open = true;
                    self.mode = mode;
                    self.selected = 0;
                    self.find_requested = None;
                    if mode == SuggestMode::Commands {
                        let key = self.tile_key.clone();
                        self.store.update(cx, |s, cx| s.refresh_commands(&key, cx));
                    }
                }
                self.dismissed = false;
                if mode == SuggestMode::Files {
                    let (start, query) = at.unwrap();
                    self.at_start = start;
                    if self.at_query != query {
                        self.at_query = query.clone();
                        self.selected = 0;
                        self.arm_search(query, cx);
                    }
                }
            }
            _ => {
                self.open = false;
                self.find_requested = None;
                self.pending_search = None;
            }
        }
        cx.notify();
    }

    /// Restart the debounce for a changed @query: ~200 ms of quiet before
    /// the request leaves, so typing a path fires one search instead of one
    /// per character.
    fn arm_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.pending_search = Some(query);
        self.search_task = Some(cx.spawn(async move |menu, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(200))
                .await;
            let _ = menu.update(cx, |menu, cx| menu.fire_search(cx));
        }));
    }

    /// Debounce elapsed: send the pending query unless typing moved on (the
    /// task was replaced, so a stale timer never reaches here).
    fn fire_search(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.pending_search.take() else {
            return;
        };
        if self.open
            && self.mode == SuggestMode::Files
            && self.find_requested.as_deref() != Some(query.as_str())
        {
            self.find_requested = Some(query.clone());
            let key = self.tile_key.clone();
            self.store.update(cx, |s, _| s.search_files(&key, &query));
        }
    }

    /// Arrow keys: move the row selection, wrapping on the ends like the
    /// history cycle does.
    fn move_selection(&mut self, dir: i32, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().to_string();
        let count = self.visible(&text, cx);
        if count > 0 {
            self.selected = if dir < 0 {
                if self.selected == 0 {
                    count - 1
                } else {
                    self.selected - 1
                }
            } else {
                (self.selected + 1) % count
            };
            cx.notify();
        }
    }

    /// Pure half of acceptance: the text that WOULD land in the composer.
    /// Commands keep their short `/name args` form — the server expands the
    /// template at send time; file mentions replace the `@token` with
    /// `@path `.
    fn compute_acceptance(&self, cx: &App) -> Option<String> {
        let text = self.composer.read(cx).value().to_string();
        match self.mode {
            SuggestMode::Commands => {
                let matches = self.command_matches(&text, cx);
                let cmd = matches.get(self.selected).cloned()?;
                // whatever follows the typed `/name` rides in as the arguments
                let args = text
                    .get(1..)
                    .and_then(|rest| rest.split_once(char::is_whitespace))
                    .map(|(_, args)| args.trim())
                    .unwrap_or("");
                Some(if args.is_empty() {
                    format!("/{} ", cmd.name)
                } else {
                    format!("/{} {}", cmd.name, args)
                })
            }
            SuggestMode::Files => {
                let paths = self
                    .store
                    .read(cx)
                    .file_results_for(&self.tile_key, &self.at_query)?;
                let path = paths.get(self.selected).cloned()?;
                let start = self.at_start.min(text.len());
                if !text.is_char_boundary(start) {
                    return None;
                }
                Some(format!("{}@{} ", &text[..start], path))
            }
        }
    }

    /// Close after an acceptance; the composer write-back is the caller's
    /// job (the tile owns the mirrors, and re-entering the tile entity from
    /// inside its own action context would panic).
    fn close_after_accept(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.dismissed = true;
        cx.notify();
    }

    /// Row click: same acceptance as Enter — a click does not run inside the
    /// tile's update, so driving the tile entity from here is safe.
    fn accept_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.compute_acceptance(cx) else {
            return;
        };
        self.close_after_accept(cx);
        self.tile
            .update(cx, |tile, cx| tile.insert_composer_text(text, window, cx));
    }
}

impl Render for SuggestMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }
        let (fonts, accent_text) = {
            let store = self.store.read(cx);
            (store.fonts, store.accent.text)
        };
        // reading the composer value here is the point: the leaf re-renders
        // on every keystroke and the filter follows
        let input = self.composer.read(cx).value().to_string();
        let muted_row = |label: String| {
            div()
                .px_2()
                .py_1()
                .text_size(px(fonts.font_meta))
                .italic()
                .text_color(theme::text_muted())
                .child(label)
        };
        let mut rows = div().flex().flex_col();
        let mut count = 0usize;
        match self.mode {
            SuggestMode::Commands => {
                let matches = self.command_matches(&input, cx);
                count = matches.len();
                if count == 0 {
                    let store = self.store.read(cx);
                    rows = rows.child(muted_row(if store.tile_commands_loading(&self.tile_key) {
                        "loading commands…".into()
                    } else if store.tile_commands(&self.tile_key).is_empty() {
                        "no server commands".into()
                    } else {
                        "no matching command".into()
                    }));
                }
                for (ix, cmd) in matches.iter().enumerate() {
                    if ix == SLASH_MENU_VISIBLE {
                        rows = rows.child(muted_row(format!(
                            "+{} more — keep typing",
                            count - SLASH_MENU_VISIBLE
                        )));
                        break;
                    }
                    let selected = ix == self.selected;
                    rows = rows.child(
                        div()
                            .id(gpui::ElementId::NamedInteger(
                                "suggest-row".into(),
                                ix as u64,
                            ))
                            .role(Role::ListBoxOption)
                            .aria_label(SharedString::from(format!(
                                "/{} — {}",
                                cmd.name,
                                cmd.description.lines().next().unwrap_or("")
                            )))
                            .aria_selected(selected)
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .when(selected, |d| d.bg(theme::HOVER))
                            .hover(|s| s.bg(theme::HOVER))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.selected = ix;
                                this.accept_row(window, cx);
                            }))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(fonts.font_body))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(accent_text)
                                    .child(SharedString::from(format!("/{}", cmd.name))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(fonts.font_meta))
                                    .text_color(theme::text_muted())
                                    .truncate()
                                    .child({
                                        let desc = cmd
                                            .description
                                            .lines()
                                            .next()
                                            .unwrap_or("")
                                            .to_string();
                                        SharedString::from(desc)
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(fonts.font_control))
                                    .text_color(theme::text_muted())
                                    .child(if cmd.source == "skill" {
                                        "skill"
                                    } else {
                                        "cmd"
                                    }),
                            ),
                    );
                }
            }
            SuggestMode::Files => {
                let results = self
                    .store
                    .read(cx)
                    .file_results_for(&self.tile_key, &self.at_query)
                    .cloned();
                match results {
                    None => rows = rows.child(muted_row("searching files…".into())),
                    Some(paths) if paths.is_empty() => {
                        rows = rows.child(muted_row("no matching file".into()))
                    }
                    Some(paths) => {
                        count = paths.len();
                        for (ix, path) in paths.iter().enumerate() {
                            if ix == SLASH_MENU_VISIBLE {
                                rows = rows.child(muted_row(format!(
                                    "+{} more — keep typing",
                                    count - SLASH_MENU_VISIBLE
                                )));
                                break;
                            }
                            let selected = ix == self.selected;
                            let path = path.clone();
                            rows = rows.child(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "suggest-row".into(),
                                        ix as u64,
                                    ))
                                    .role(Role::ListBoxOption)
                                    .aria_label(SharedString::from(path.clone()))
                                    .aria_selected(selected)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(selected, |d| d.bg(theme::HOVER))
                                    .hover(|s| s.bg(theme::HOVER))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.selected = ix;
                                        this.accept_row(window, cx);
                                    }))
                                    .child(crate::ui::icon(
                                        "icons/icon-doc.svg",
                                        px(fonts.icon_small),
                                        theme::text_muted(),
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(fonts.font_meta))
                                            .font_family(theme::code_font())
                                            .text_color(theme::text_dim())
                                            .truncate()
                                            .child(SharedString::from(path)),
                                    ),
                            );
                        }
                    }
                }
            }
        }
        // keyboard selection follows whichever list is live; wrap on the ends
        // like the history cycle does
        let visible = count.min(SLASH_MENU_VISIBLE);
        if visible > 0 && self.selected >= visible {
            self.selected = 0;
        }
        div()
            .absolute()
            .left_2()
            .right_2()
            .bottom(relative(1.))
            .pb_1()
            .child(popover_card().child(rows))
            .into_any_element()
    }
}

/// Leaf view for one question's custom-answer input (same shape as
/// ComposerField): every keystroke notifies the InputState, and GPUI
/// re-renders every view that read that entity during its own render —
/// embedding the Input in TileView made each keypress re-layout the whole
/// transcript. The typed text write-throughs into the store without
/// notifying anyone; the tile is nudged only when the answer's filled
/// state flips, because that is the only keystroke consequence outside
/// this field (the Answer button's can_submit).
struct QuestionField {
    state: Entity<InputState>,
    store: Entity<Store>,
    tile: Entity<TileView>,
    tile_key: String,
    question_id: String,
    qi: usize,
    filled: bool,
}

impl Render for QuestionField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let qi = self.qi;
        // the kit Input has no a11y of its own — the wrapper carries the role;
        // an AT click lands at the wrapper's center, the input itself
        // the field box owns the focus/a11y node; this wrapper only names it
        // (a second track_focus here made two nodes claim a11y focus in one
        // frame)
        div()
            .id(gpui::ElementId::NamedInteger(
                "qfield".into(),
                TileView::hash(&format!("{}#{}", self.question_id, self.qi)),
            ))
            .debug_selector(move || format!("question-field-{qi}"))
            .role(Role::TextInput)
            .aria_label("Custom answer")
            .aria_placeholder("custom answer…")
            // A custom answer is prose, so it takes the family's text field
            // rather than the mono machine-value face.
            .child(warpui_kit_core::field::text(
                // One id per field: the kit's box uses its id as its debug
                // selector, so two questions sharing "field-state" left the
                // *last* box addressable and the first one unreadable by any
                // probe (and unpainted as its own node in a11y).
                gpui::ElementId::Name(format!("field-{}#{}", self.question_id, self.qi).into()),
                &self.state,
                window,
                cx,
            ))
    }
}

/// Leaf view around the kit Textarea. Every keystroke notifies
/// `TextareaState`, and GPUI re-renders every view that read that entity
/// during its own render — embedding the element straight in TileView made
/// each keypress re-render and re-layout the whole transcript. This view is
/// the state's only renderer, so typing repaints one input field.
struct ComposerField {
    state: Entity<TextareaState>,
    store: Entity<Store>,
    key: String,
}

impl Render for ComposerField {
    fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.clone();
        let key = self.key.clone();
        // chrome-less inside: the composer frame (border/bg) is the tile's,
        // the textarea only edits. The kit field owns the focus/a11y node;
        // the wrapper stays a plain layout box — tracking the same focus
        // handle here made both nodes claim a11y focus in one frame, which
        // panicked ("set_focus called more than once") on the first click.
        // image paste → attachment instead of text insertion
        div()
            .id("composer-field")
            .debug_selector(|| "composer-field".into())
            .self_start()
            .w_full()
            .child(
                // the same chrome-less area the kit's own box seats, so the
                // composer's text sits on the design's 10/9 padding
                warpui_kit_core::field::bare_area(&self.state)
                    .aria_label("Message composer")
                    .on_paste(move |item: &gpui::ClipboardItem, _, cx| {
                        let image = item.entries().iter().find_map(|entry| match entry {
                            gpui::ClipboardEntry::Image(image) => Some(image),
                            _ => None,
                        });
                        if let Some(image) = image {
                            let data = image.bytes.clone();
                            let mime = image.format.mime_type();
                            let key = key.clone();
                            store.update(cx, move |s, cx| s.attach_image(&key, mime, data, cx));
                            true
                        } else {
                            false
                        }
                    }),
            )
            .into_any_element()
    }
}

// ---- the composer model picker ---------------------------------------------

/// The app's icon paths for the shared picker shell.
const PICKER_ICONS: PickerIcons = PickerIcons {
    check: "icons/icon-check.svg",
    chevron_down: "icons/icon-chevron-down.svg",
    trash: "icons/icon-trash.svg",
    refresh: "icons/icon-refresh.svg",
};

/// The composer's model dropdown: a shared FilteredPicker mounted by the tile
/// only while the model pill is open. Picks and dismissal land through these
/// callbacks; the catalog comes from the store.
fn composer_model_picker(
    store: &Entity<Store>,
    key: String,
    selected: Box<dyn Fn(&App) -> String>,
    pick: ModelPick,
    close: DismissFn,
    window: &mut Window,
    cx: &mut Context<TileView>,
) -> Entity<FilteredPicker> {
    let spec = PickerSpec {
        key: "composer",
        trigger_label: "Model",
        filter_placeholder: "Filter models",
        icons: PICKER_ICONS,
        trigger_icon: None,
        provider_badge: false,
        refresh: false,
        refresh_label: "",
        stop_trigger_mousedown: false,
        visible_rows: 7,
        selected_accent: false,
        overlay: true,
        anchor: OverlayAnchor::Composer,
        trigger_scale: TriggerScale::Regular,
        trigger_rounded_lg: true,
        trigger_min_h: None,
        panel_chrome: PanelChrome::Cards,
        trigger_id: None,
        panel_id: None,
        filter_selector: Some("model-dd-filter"),
        list_id: Some("model-dd-list"),
    };
    cx.new(|cx| {
        let data = {
            let store = store.clone();
            let key = key.clone();
            // the selected readout is not clonable through the box — wrap it
            let selected: std::rc::Rc<dyn Fn(&App) -> String> = std::rc::Rc::from(selected);
            Box::new(move |filter: &str, _window: &Window, cx: &App| {
                composer_model_data(&store, &key, &selected, filter, cx)
            }) as Box<dyn Fn(&str, &Window, &App) -> PickerData>
        };
        let mut picker = FilteredPicker::new(
            spec,
            PickerTarget::Callback(Box::new(move |value, _window, cx| {
                pick(value, cx);
            })),
            data,
            window,
            cx,
        );
        picker.set_on_dismiss(close);
        picker.observe_entity(store, cx);
        picker
    })
}

/// One render's worth of the model catalog: the server-default row, provider
/// groups and the filtered, deduped models.
fn composer_model_data(
    store: &Entity<Store>,
    key: &str,
    selected: &std::rc::Rc<dyn Fn(&App) -> String>,
    filter: &str,
    cx: &App,
) -> PickerData {
    let fonts = store.read(cx).fonts;
    let accent = store.read(cx).accent.accent;
    let selected_value = selected(cx);
    let filter = filter.to_lowercase();
    // the draft's own harness scopes the rows: the two catalogs overlap on
    // names, and a model key means nothing to a server that did not list it
    let harness = store
        .read(cx)
        .tile_by_key(key)
        .map(|tile| tile.harness.clone())
        .unwrap_or_default();
    let models: Vec<String> = store
        .read(cx)
        .model_choices_for(&harness)
        .into_iter()
        .filter(|model| filter.is_empty() || model.to_lowercase().contains(&filter))
        .collect();

    let mut rows = Vec::with_capacity(models.len() + 4);
    rows.push(PickerRow::Item(PickerItem {
        id: "model-default".into(),
        selector: "model-default".into(),
        value: String::new(),
        label: "Server default".to_string(),
        selected: selected_value.is_empty(),
        muted: false,
        trailing_delete: None,
    }));
    if models.is_empty() {
        rows.push(PickerRow::Message {
            id: "model-message".into(),
            label: "No models yet. Start a workspace to load models.".to_string(),
        });
    } else {
        let mut last_provider = String::new();
        for model in models {
            let provider = model_provider(&model).to_string();
            if !provider.is_empty() && provider != last_provider {
                rows.push(PickerRow::Group {
                    id: format!("model-provider-{provider}"),
                    label: provider.to_uppercase(),
                    selector: None,
                });
                last_provider = provider;
            }
            rows.push(PickerRow::Item(PickerItem {
                id: format!("model-{model}"),
                selector: format!("model-{model}"),
                value: model.clone(),
                label: model_name(&model).to_string(),
                selected: model.eq_ignore_ascii_case(&selected_value),
                muted: false,
                trailing_delete: None,
            }));
        }
    }

    PickerData {
        body: PickerBody::Rows(rows),
        selected: Selection {
            badge: None,
            label: if selected_value.is_empty() {
                "Server default".to_string()
            } else {
                model_name(&selected_value).to_string()
            },
            value: selected_value,
        },
        footer: None,
        fonts,
        accent,
        show_tooltips: false,
        // the composer has no refresh button; the settings card owns that
        refreshing: false,
    }
}

#[cfg(test)]
mod bidi_tests {
    use super::strip_bidi_overrides;

    #[test]
    fn strips_bidi_overrides_and_keeps_rtl_text() {
        let raw = "a\u{202e}b\u{202d}c\u{2067}d";
        assert_eq!(strip_bidi_overrides(raw).as_ref(), "abcd");
        let rtl = "مرحبا بالعالم";
        assert_eq!(strip_bidi_overrides(rtl).as_ref(), rtl);
        let marks = "a\u{200b}\u{200e}b";
        assert_eq!(strip_bidi_overrides(marks).as_ref(), marks);
    }
}

#[cfg(test)]
mod transcript_row_tests {
    use super::{Row, THINKING_ROW_KEY, row_splice, transcript_rows};
    use crate::store::{ChatItem, ToolItem};
    use std::collections::HashSet;
    use std::sync::Arc;

    /// The day key the generator would mint for a stamp, so a test names the
    /// row it expects without re-implementing the format.
    fn day_key(ms: i64) -> String {
        crate::store::local_day(ms).expect("a stamp names a day")
    }

    /// A prompt made at `created_ms`, for the day rule: the rows group by the
    /// stamps the items carry.
    fn prompt_at(key: usize, created_ms: i64) -> Arc<ChatItem> {
        Arc::new(ChatItem::UserMessage {
            key,
            text: format!("prompt {key}"),
            created_ms,
            attachments: Vec::new(),
        })
    }

    fn user(key: usize) -> Arc<ChatItem> {
        Arc::new(ChatItem::UserMessage {
            key,
            text: format!("prompt {key}"),
            created_ms: 0,
            attachments: Vec::new(),
        })
    }

    fn reply(key: &str) -> Arc<ChatItem> {
        Arc::new(ChatItem::AssistantText {
            key: key.into(),
            text: format!("reply {key}"),
            meta_label: String::new(),
            created_ms: 0,
        })
    }

    fn tool(id: &str) -> Arc<ChatItem> {
        Arc::new(ChatItem::Tool(ToolItem::stub(id)))
    }

    fn keys(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(Row::key).collect()
    }

    #[test]
    fn a_tool_run_collapses_into_one_row() {
        let items = [user(1), tool("a"), tool("b"), tool("c"), reply("p1")];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        assert_eq!(keys(&rows), ["u1", "toolgroup:ta", "ap1"]);
        let Row::ToolGroup { members, open, .. } = &rows[1] else {
            panic!("a run of three tool calls is one group row");
        };
        assert_eq!(members.len(), 3);
        assert!(!open, "a group starts folded");
    }

    #[test]
    fn a_lone_tool_call_keeps_its_own_row() {
        let items = [tool("a"), user(1), tool("b")];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        assert_eq!(keys(&rows), ["ta", "u1", "tb"]);
    }

    #[test]
    fn a_non_tool_item_splits_two_runs() {
        let items = [tool("a"), tool("b"), reply("p1"), tool("c"), tool("d")];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        assert_eq!(keys(&rows), ["toolgroup:ta", "ap1", "toolgroup:tc"]);
    }

    /// Reading a call's details is not interrupted by the next call; folding
    /// the group still folds it.
    #[test]
    fn a_group_opens_around_details_being_read() {
        let items = [tool("a"), tool("b")];
        let open = |expanded: &HashSet<String>| {
            let rows = transcript_rows(&items, expanded, false);
            matches!(&rows[0], Row::ToolGroup { open: true, .. })
        };
        let mut expanded = HashSet::from([format!("{}:details", items[0].id())]);
        assert!(open(&expanded));
        expanded.insert(super::folded_key("toolgroup:ta"));
        assert!(!open(&expanded));
    }

    #[test]
    fn a_folded_open_run_marks_its_group() {
        let mut expanded = HashSet::new();
        expanded.insert("toolgroup:ta".to_string());
        let rows = transcript_rows(&[tool("a"), tool("b")], &expanded, false);
        assert!(matches!(&rows[0], Row::ToolGroup { open: true, .. }));
    }

    /// The beat is a row, not a footer: a working chat's rows end with it, so
    /// it follows the newest message however short the chat is.
    #[test]
    fn a_working_chat_ends_with_the_beat_row() {
        let rows = transcript_rows(&[user(1), reply("p1")], &HashSet::new(), true);
        assert_eq!(keys(&rows), ["u1", "ap1", THINKING_ROW_KEY]);
        assert!(matches!(rows.last(), Some(Row::Thinking { .. })));
        // and a chat that stopped working has no such row
        let idle = transcript_rows(&[user(1), reply("p1")], &HashSet::new(), false);
        assert!(!idle.iter().any(|row| matches!(row, Row::Thinking { .. })));
    }

    /// A long chat opens each calendar day with its own rule: the day is said
    /// once, instead of on every row's timestamp.
    #[test]
    fn a_new_calendar_day_opens_with_a_rule() {
        // Two days, in order: the 8th then the 9th of one month.
        let day_one = 1_733_000_000_000;
        let day_two = day_one + 86_400_000;
        let items = [
            prompt_at(1, day_one),
            reply("p1"),
            prompt_at(2, day_two),
            reply("p2"),
        ];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        // The rule sits before the day's first message, and the first day has
        // no rule above it: the transcript opens on its own first row.
        let rule_key = format!("day:{}", day_key(day_two));
        assert_eq!(
            keys(&rows),
            ["u1", "ap1", rule_key.as_str(), "u2", "ap2"],
            "the rule opens the second day, not the first",
        );
        assert!(matches!(rows[0], Row::Item { .. }));
        let Row::DayBoundary { stamp, .. } = &rows[2] else {
            panic!("a day rule is a boundary row")
        };
        assert_eq!(*stamp, day_two, "the rule carries its day's first stamp");
    }

    /// One rule per day, never one per message: a chat of five messages on one
    /// day is five rows and no rule.
    #[test]
    fn a_single_day_draws_no_rule() {
        let base = 1_733_000_000_000;
        let items = [
            prompt_at(1, base),
            reply("p1"),
            prompt_at(2, base + 1_000),
            prompt_at(3, base + 2_000),
        ];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row, Row::DayBoundary { .. })),
            "a chat inside one day draws no rule: {:?}",
            keys(&rows),
        );
    }

    /// An unstamped item never opens a day: a tool row and a note belong to the
    /// message above them, so a boundary can only ever follow a message.
    #[test]
    fn an_unstamped_row_never_opens_a_day() {
        let day_one = 1_733_000_000_000;
        let day_two = day_one + 86_400_000;
        let items = [
            prompt_at(1, day_one),
            tool("t1"),
            reply("p1"),
            prompt_at(2, day_two),
        ];
        let rows = transcript_rows(&items, &HashSet::new(), false);
        let rule = rows
            .iter()
            .position(|row| matches!(row, Row::DayBoundary { .. }))
            .expect("a second day opens a rule");
        assert!(
            matches!(rows[rule + 1], Row::Item { .. }),
            "a rule is followed by the message that opens the day",
        );
    }

    /// The beat starts and stops as the last row, so a live append above it
    /// still splices one row rather than resetting the list.
    #[test]
    fn the_beat_row_keeps_a_streaming_splice_append_only() {
        let old = transcript_rows(&[user(1), reply("p1")], &HashSet::new(), true);
        let new = transcript_rows(&[user(1), reply("p1"), reply("p2")], &HashSet::new(), true);
        assert_eq!(keys(&new), ["u1", "ap1", "ap2", THINKING_ROW_KEY]);
        // the beat is the shared suffix; the new reply is the one-row insert
        assert_eq!(row_splice(&old, &new), Some((2..2, 1)));
    }

    #[test]
    fn a_streaming_append_splices_only_the_tail() {
        let old = transcript_rows(&[user(1), reply("p1")], &HashSet::new(), false);
        let new = transcript_rows(&[user(1), reply("p1"), tool("a")], &HashSet::new(), false);
        assert_eq!(row_splice(&old, &new), Some((2..2, 1)));
    }

    #[test]
    fn a_growing_tool_run_is_the_same_row() {
        // the group is keyed by its first call, so a run that grows reuses the
        // row (and re-measures when the list lays it out)
        let old = transcript_rows(&[tool("a"), tool("b")], &HashSet::new(), false);
        let new = transcript_rows(&[tool("a"), tool("b"), tool("c")], &HashSet::new(), false);
        assert_eq!(row_splice(&old, &new), None);
    }

    #[test]
    fn a_replaced_item_splices_its_own_range() {
        let old = transcript_rows(&[user(1), reply("p1"), user(2)], &HashSet::new(), false);
        let new = transcript_rows(&[user(1), reply("p2"), user(2)], &HashSet::new(), false);
        assert_eq!(row_splice(&old, &new), Some((1..2, 1)));
    }

    #[test]
    fn a_cleared_transcript_removes_every_row() {
        let old = transcript_rows(&[user(1)], &HashSet::new(), false);
        assert_eq!(row_splice(&old, &[]), Some((0..1, 0)));
        assert_eq!(row_splice(&[], &old), Some((0..0, 1)));
        assert_eq!(row_splice(&[], &[]), None);
        assert_eq!(row_splice(&old, &old), None);
    }
}

#[cfg(test)]
mod context_readout_tests {
    use super::{TileDensity, context_readout_text};

    #[test]
    fn the_percentage_survives_every_width_ladder_step() {
        let full = "42% · 84.0k / 200k";
        assert_eq!(context_readout_text(full, TileDensity::Full), full);
        assert_eq!(
            context_readout_text(full, TileDensity::Compact),
            "42% · 84.0k"
        );
        assert_eq!(context_readout_text(full, TileDensity::Tight), "42%");
        assert_eq!(context_readout_text(full, TileDensity::Narrow), "42%");

        let unknown = "169.5k tok";
        assert_eq!(context_readout_text(unknown, TileDensity::Full), unknown);
        assert_eq!(context_readout_text(unknown, TileDensity::Compact), unknown);
        assert_eq!(context_readout_text(unknown, TileDensity::Tight), "169.5k");
    }
}
