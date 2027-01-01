//! The main window: titlebar, resizable sidebar with workspace/chat trees, the
//! shared tile grid, the settings page and the restore banner.

use crate::settings::ChatLayout;
use crate::store::{ChatState, Store, WorkspaceItem};
use crate::theme;
use crate::ui::settings::SettingsBuffers;
use crate::ui::tile::{TileDensity, TileRoom, TileView};
use crate::ui::tooltip::{self, tip};
use crate::ui::{BtnKind, menu_row, popover_card};
use gpui::prelude::*;
use gpui::{
    App, ClipboardItem, Context, Entity, FocusHandle, Focusable, MouseButton, Render, Role,
    ScrollStrategy, SharedString, StyleRefinement, UniformListScrollHandle, Window,
    WindowControlArea, canvas, div, img, px, uniform_list,
};
use gpui_kit::component::input::{EditorState, InputEvent, InputState};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use warpui_kit_core::A11y as _;
use warpui_kit_core::about;
use warpui_kit_core::list_nav;
use warpui_kit_core::pane_nav::{self, PaneNav};
use warpui_kit_core::prompt_template::{PromptTemplateAction, PromptTemplateManager};
use warpui_kit_core::settings as kit;
use warpui_kit_core::shell;
use warpui_kit_core::text_menu::{self, TextMenuAnchor};
use warpui_kit_picker::{
    FilteredPicker, OverlayAnchor, PanelChrome, PickerBody, PickerData, PickerIcons, PickerItem,
    PickerRow, PickerSpec, PickerTarget, Selection, TriggerScale, model_name, model_provider,
};

/// The air a lone stage strip keeps around itself — the banner rows' gutter,
/// not a grid gutter.
///
/// The grid draws flush (concept 1: tiles touch, one hairline between them),
/// so this number no longer budgets tracks: it is what a banner or the restore
/// prompt is inset by, and what the focus layout keeps at the stage's edge.
///
/// `pub` only so `tests/grid_columns_probe.rs` measures a track the way the
/// node draws it instead of copying the number.
#[doc(hidden)]
pub const GRID_GAP: f32 = 12.;

/// One folder workspace the section draws: the row, the chats the filter and
/// the scope kept, its worktree groups, and whether a chat title match has to
/// override the folder's own folded state (a match must never hide behind a
/// closed folder; a name match keeps the folder's state as it is).
struct SectionWorkspace<'a> {
    ws: &'a crate::store::WorkspaceItem,
    matched: Vec<crate::store::SessionItem>,
    groups: Vec<(crate::store::WorktreeEntry, Vec<crate::store::SessionItem>)>,
    bypass_collapsed: bool,
}

/// How long a chat row's trash stays armed for its confirming click.
const DELETE_ARM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// One sidebar row's pitch: a workspace or a chat, both one fixed line, so the
/// virtualized list can size itself without measuring.
const SIDEBAR_ROW_HEIGHT: f32 = 40.;

/// The right-hand slot a sidebar row's hover actions occupy: two 24 px
/// buttons, their 2 px gap and the 8 px inset. A row's title and metadata stay
/// left of it, so an action never paints over a name.
const SIDEBAR_ROW_ACTIONS_WIDTH: f32 = 58.;

/// The sidebar filter's placeholder, and the accessible name of its field.
///
/// The field sits on the title bar, over the list it searches — the family's
/// one search — so the same sentence names it for a person, a screen reader
/// and the chord that focuses it.
const SIDEBAR_FILTER_PLACEHOLDER: &str = "Search chats and workspaces";

/// The weight the title bar's field takes: the family draws its title-bar
/// fields 460 wide with a 160 floor, so a narrow window shrinks the field
/// before it pushes the brand or the window controls off the bar.
const TITLEBAR_FIELD_WIDTH: f32 = 460.;
const TITLEBAR_FIELD_MIN_WIDTH: f32 = 160.;

/// The chats the All list renders under one workspace or worktree: the store's
/// pinned-then-recent order, capped at the Settings page's limit. Scoped lists
/// (Needs attention, Running) keep every match.
///
/// `filter` is the already-lowercased sidebar query. While it is typing the
/// cap lifts: a chat whose title matches may be older than the cap, and a
/// capped list would hide the exact row the filter was typed to find.
fn visible_chats<'a>(
    chats: &'a [crate::store::SessionItem],
    limit: usize,
    filter: &str,
) -> &'a [crate::store::SessionItem] {
    if filter.is_empty() {
        &chats[..chats.len().min(limit.max(1))]
    } else {
        chats
    }
}

/// Whether one chat's title answers the filter (already lowercased). The empty
/// filter matches nothing by title: it keeps every row by name instead.
fn title_matches(chat: &crate::store::SessionItem, filter: &str) -> bool {
    !filter.is_empty() && chat.title.to_lowercase().contains(filter)
}

/// Whether a row's title draws at the selected row's weight: the filter
/// highlights the chat it found, and a selected row is already semibold.
fn emphasize_title(chat: &crate::store::SessionItem, filter: &str) -> bool {
    !chat.is_selected && title_matches(chat, &filter.to_lowercase())
}

/// One flattened sidebar row: the virtualized list renders these by index.
#[derive(Clone)]
enum SidebarRow {
    Workspace(crate::store::WorkspaceItem),
    Chat(crate::store::SessionItem),
    /// A linked worktree under its repository: a branch header over that
    /// checkout's chats.
    WorktreeHeader {
        folder: String,
        branch: String,
    },
    /// The italic hint under a running workspace with no chats.
    Placeholder(&'static str),
    /// The quiet header over the folder workspaces; Tasks sits above it
    /// outside the section.
    SectionLabel(&'static str),
}

/// The row the sidebar's keyboard is on. A folder path or a chat id, so a
/// filter or a scope change can drop the cursor without confusing two rows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SidebarCursor {
    Workspace(String),
    Chat(String),
}

/// The sidebar's scope chips: which rows the list keeps once a chip is active.
/// All keeps the whole tree; the others narrow it to the chats (and starred
/// workspaces, for Favorites) that match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarScope {
    All,
    NeedsYou,
    Favorites,
    Running,
}

impl SidebarScope {
    fn label(self) -> &'static str {
        match self {
            SidebarScope::All => "All",
            SidebarScope::NeedsYou => "Needs attention",
            SidebarScope::Favorites => "Favorites",
            SidebarScope::Running => "Running",
        }
    }

    fn key(self) -> &'static str {
        match self {
            SidebarScope::All => "all",
            SidebarScope::NeedsYou => "needs-you",
            SidebarScope::Favorites => "favorites",
            SidebarScope::Running => "running",
        }
    }

    /// The under-the-label line for a scope with nothing in it. All never
    /// needs one (Tasks always leads), but the match keeps the call total.
    fn empty_hint(self) -> &'static str {
        match self {
            SidebarScope::All => "No workspaces yet",
            SidebarScope::NeedsYou => "Nothing needs attention",
            SidebarScope::Favorites => "No favorites yet",
            SidebarScope::Running => "Nothing running",
        }
    }
}

/// Whether one chat row belongs to a scope. `waiting` is the store's answer,
/// passed in so the rule stays pure and testable. Favorites is a
/// workspace-level scope, so every chat of a favorite workspace belongs.
fn chat_in_scope(chat: &crate::store::SessionItem, scope: SidebarScope, waiting: bool) -> bool {
    match scope {
        SidebarScope::All | SidebarScope::Favorites => true,
        SidebarScope::NeedsYou => waiting,
        SidebarScope::Running => chat.is_running,
    }
}

/// A workspace row stays in a scoped list when it matches the scope itself
/// (Favorites) or as the parent of matching chats (Needs attention / Running).
fn workspace_in_scope(
    ws: &crate::store::WorkspaceItem,
    scope: SidebarScope,
    matched_chats: usize,
) -> bool {
    match scope {
        SidebarScope::All => true,
        SidebarScope::NeedsYou | SidebarScope::Running => matched_chats > 0,
        SidebarScope::Favorites => ws.is_favorite,
    }
}

/// The counts on the scope chips: every row for All, the favorite workspaces,
/// and the chats each status scope keeps.
fn sidebar_scope_counts(store: &Store) -> [(SidebarScope, usize); 4] {
    let mut all = store.workspaces.len();
    let mut need = 0;
    let mut favorites = 0;
    let mut running = 0;
    for ws in &store.workspaces {
        if ws.is_favorite {
            favorites += 1;
        }
        all += ws.chats.len();
        for chat in &ws.chats {
            if store.session_waiting(&chat.id) {
                need += 1;
            }
            if chat.is_running {
                running += 1;
            }
        }
    }
    [
        (SidebarScope::All, all),
        (SidebarScope::NeedsYou, need),
        (SidebarScope::Favorites, favorites),
        (SidebarScope::Running, running),
    ]
}

/// The list's summary line: the counts that are non-zero, separated by a dot,
/// or one sentence when there is nothing to count.
///
/// `"0 open"` on a fresh install is a count with nothing to count — it reads
/// as a pane that failed rather than one that is empty. Parts that are zero are
/// dropped for the same reason: `"0 open · 2 running"` describes neither.
fn summary_words(need: usize, running: usize, open: usize) -> Vec<String> {
    let mut words = Vec::new();
    if need > 0 {
        words.push(if need == 1 {
            "1 needs attention".to_string()
        } else {
            format!("{need} need attention")
        });
    }
    if running > 0 {
        words.push(format!("{running} running"));
    }
    if open > 0 {
        words.push(format!("{open} open"));
    }
    if words.is_empty() {
        words.push("No chats yet".to_string());
    }
    words
}

/// The Settings page's sections: the design's list of four, each with its own
/// group of rows in the pane beside it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SettingsSection {
    Appearance,
    ChatDefaults,
    PromptOptimizer,
    Permissions,
    Notifications,
    Server,
}

impl SettingsSection {
    const ALL: [SettingsSection; 6] = [
        SettingsSection::Appearance,
        SettingsSection::ChatDefaults,
        SettingsSection::PromptOptimizer,
        SettingsSection::Permissions,
        SettingsSection::Notifications,
        SettingsSection::Server,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Appearance",
            SettingsSection::ChatDefaults => "Chat defaults",
            SettingsSection::PromptOptimizer => "Prompt optimizer",
            SettingsSection::Permissions => "Permissions",
            SettingsSection::Notifications => "Notifications",
            SettingsSection::Server => "Server",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Palette, type and text size",
            SettingsSection::ChatDefaults => "Harness, model and variant",
            SettingsSection::PromptOptimizer => "Enable, model and skill",
            SettingsSection::Permissions => "Auto-allow and working hours",
            SettingsSection::Notifications => "Alerts for a silent agent",
            SettingsSection::Server => "Executables and idle stop",
        }
    }
}

/// The Chat defaults harness control: the key is the wire id (the callback
/// and the button's element id use it), the label is the product name the
/// button draws. Keeping this separate from the render is what the unit test
/// pins: a display label must never leak into the key.
fn harness_choices(
    current: crate::harness::HarnessId,
    enabled: &[crate::harness::HarnessId],
) -> Vec<kit::Choice> {
    crate::harness::HarnessId::all()
        .into_iter()
        .filter(|harness| enabled.contains(harness))
        .map(|harness| {
            kit::Choice::new(harness.as_str(), harness.option_label(), harness == current)
        })
        .collect()
}

/// The width a tile draws at in a flush grid of `columns`: the whole pane,
/// split evenly, minus the grid's own leading hairline.
///
/// The column rule no longer consults this — tracks come from the chat count —
/// but the caller still measures density here, because this is the room a tile
/// really gets: concept 1's grid draws no gutters, so counting a gutter per
/// track would call a tile Compact for space it never lost.
/// `pub` only for `tests/grid_columns_probe.rs`, which sweeps it against the
/// density ladder.
#[doc(hidden)]
pub fn tile_track_width(grid_width: f32, columns: usize) -> f32 {
    let columns = columns.max(1) as f32;
    (grid_width - GRID_GAP) / columns
}

/// The focus layout's strip widths, widest first, with the stage width each
/// one needs before it may shrink to the next.
///
/// The strip is a column, never a row under the chat: a narrow stage narrows
/// it instead of stacking it, which is the whole point of the layout. The last
/// tier is a status rail — a column of badges — and the focus pane keeps its
/// column at every one of them.
pub const STRIP_TIERS: [f32; 4] = [288., 224., 180., 60.];

/// The stage width below which the strip takes its next tier down.
const STRIP_BREAKS: [f32; 3] = [1080., 900., 760.];

/// The tier that draws the strip as a column of status badges: no title, no
/// preview, no age — the state icon and its accessible name.
pub const STRIP_STATUS_RAIL: usize = 3;

/// How many characters of a chat's last line the strip shows before it
/// ellipsises. Two lines of the widest tier fit roughly this many.
const STRIP_PREVIEW_CHARS: usize = 120;

/// The tier the strip draws at: 0 is the full card, 3 the status rail.
///
/// Exponent-free on purpose: three comparisons, in the order a narrowing stage
/// meets them, so a probe can walk the same ladder without a copy.
pub fn strip_tier(stage_width: f32) -> usize {
    STRIP_BREAKS
        .iter()
        .filter(|break_width| stage_width <= **break_width)
        .count()
}

/// The strip's width at a stage width, from [`STRIP_TIERS`].
pub fn strip_width_for(stage_width: f32) -> f32 {
    STRIP_TIERS[strip_tier(stage_width)]
}

/// The width the focus pane draws at: the stage minus the strip, minus the tuple
/// hairline the strip draws on its own edge.
///
/// Density is measured here for the focus layout, the way
/// [`tile_drawn_width`] does it for the grid, so one chat at reading measure is
/// never called Compact for room the strip took.
pub fn focus_pane_width(stage_width: f32) -> f32 {
    (stage_width - strip_width_for(stage_width) - 1.).max(0.)
}

/// One row of the focus layout's strip: the chat it draws, its title, its
/// workspace, its state, a preview line and the timestamp the order reads.
///
/// A named type because the order is a rule of its own ([`sort_strip_rows`])
/// and a probe calls it with rows no window was needed to build.
pub type StripRow = (String, String, String, ChatState, String, i64);

/// Where a state ranks in the strip: the chat that needs a person leads, the
/// work in flight follows, history last.
///
/// Exhaustive on purpose — a new state must decide where it draws before it
/// compiles, instead of silently sorting to the end of the list.
fn strip_state_rank(state: ChatState) -> u8 {
    match state {
        ChatState::NeedsYou => 0,
        ChatState::Running => 1,
        ChatState::Idle => 2,
    }
}

/// Orders the strip so the chats that need a person lead.
///
/// The strip used to draw in the order the chats were opened, which put a chat
/// blocked on an approval under every idle one opened before it — the one row
/// a person must see was the one row the order could hide. State leads, then
/// the newest activity inside a group, then the tile key: the last comparison
/// is what makes the order total, so two frames cannot flip a tie and make the
/// strip twitch.
///
/// `pub` only for `tests/stage_layout_probe.rs`, which drives it directly to
/// reach the tie no pair of seeded timestamps can express.
#[doc(hidden)]
pub fn sort_strip_rows(rows: &mut [StripRow]) {
    rows.sort_by(|a, b| {
        strip_state_rank(a.3)
            .cmp(&strip_state_rank(b.3))
            // newest first: a later stamp is a smaller row
            .then_with(|| b.5.cmp(&a.5))
            // a full tie still has one order
            .then_with(|| a.0.cmp(&b.0))
    });
}

/// The glyph a strip card leads with: a running chat turns, the rest hold
/// still.
///
/// The strip repeats the sidebar's state, so it repeats the sidebar's motion
/// too: the sidebar's running row is the family's spinner, and the same chat
/// frozen as a refresh arrow in the strip read as a second, different fact.
/// The id is the chat's key, so a redraw keeps the frame the turn was on
/// instead of restarting it every paint; reduced motion leaves the arc standing
/// and the card's word still says "running".
fn strip_state_glyph(
    key: &str,
    state: ChatState,
    size: gpui::Pixels,
    ink: impl Into<gpui::Hsla>,
) -> gpui::AnyElement {
    let ink = ink.into();
    if state != ChatState::Running {
        return crate::ui::icon(state.icon(), size, ink).into_any_element();
    }
    // the sidebar's running row, verbatim: the family's spinner, named for a
    // screen reader, with the word beside it carrying the state when motion is
    // off
    tip(
        div()
            .id(SharedString::from(format!("strip-status-{key}")))
            .debug_selector(|| "strip-running-spin".into())
            .role(Role::Status)
            .aria_label("Running")
            .flex()
            .items_center()
            .child(warpui_kit_core::motion::spinner(
                SharedString::from(format!("strip-spin-{key}")),
                "icons/icon-spinner.svg",
                size,
                ink,
            )),
        "Running",
    )
    .into_any_element()
}

/// One card in the focus layout's strip.
///
/// The three tiers draw the same chat three ways: the full card (title,
/// workspace, a two-line preview, state and age), the compact card (title and
/// one preview line), and the badge (the state icon alone, with the title as
/// its accessible name and tooltip). The chat identity never changes, so a
/// click means the same thing at every tier.
#[expect(
    clippy::too_many_arguments,
    reason = "a chat row's identity and its four readouts are read off one \
              snapshot at one call site; a struct would only move the list"
)]
fn strip_card(
    key: &str,
    title: &str,
    workspace: &str,
    state: ChatState,
    last: &str,
    created_ms: i64,
    tier: usize,
    fonts: &theme::FontTokens,
) -> gpui::Stateful<gpui::Div> {
    let (ink, glow) = match state {
        ChatState::NeedsYou => (theme::CHANGES, Some(theme::CHANGES)),
        ChatState::Running => (theme::BEHIND, None),
        ChatState::Idle => (theme::text_dim(), None),
    };
    let age = crate::store::relative_time_label(created_ms);
    let mut card = div()
        .id(gpui::ElementId::Name(format!("strip-{key}").into()))
        .debug_selector({
            let key = key.to_string();
            move || format!("strip-card-{key}")
        })
        .role(Role::Button)
        .aria_label(SharedString::from(format!(
            "{title} — {}{}",
            state.word(),
            if workspace.is_empty() {
                String::new()
            } else {
                format!(", {workspace}")
            }
        )))
        .cursor_pointer()
        .flex()
        .flex_col()
        .rounded(px(8.))
        .border_1()
        .border_color(glow.map_or_else(theme::hairline, |_| theme::CHANGES))
        .bg(theme::panel())
        .hover(|d| d.bg(theme::raised()));
    if tier == STRIP_STATUS_RAIL {
        return card
            .size(px(shell::scaled(40.)))
            .items_center()
            .justify_center()
            .child(strip_state_glyph(key, state, px(fonts.icon_small), ink));
    }
    card = card.p_2p5().gap_1();
    let head = div()
        .flex()
        .items_center()
        .gap_1p5()
        .child(strip_state_glyph(key, state, px(fonts.icon_tiny), ink))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_size(px(fonts.font_body))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(SharedString::from(title.to_string())),
        );
    card = card.child(head);
    if tier == 0 && !workspace.is_empty() {
        card = card.child(
            div()
                .text_size(px(fonts.font_row_meta))
                .text_color(theme::text_dim())
                .child(SharedString::from(workspace.to_string())),
        );
    }
    if tier <= 1 && !last.is_empty() {
        card = card.child(
            div()
                .when(tier == 0, |d| d.max_h(px(shell::scaled(36.))))
                .overflow_hidden()
                .text_size(px(fonts.font_row_meta))
                .text_color(theme::text_muted())
                .child(SharedString::from(last.to_string())),
        );
    }
    card.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(fonts.font_micro))
            .text_color(ink)
            .child(SharedString::from(if tier == 0 {
                state.word().to_string()
            } else {
                String::new()
            }))
            .child(
                div()
                    .ml_auto()
                    .text_color(theme::text_dim())
                    .child(SharedString::from(age)),
            ),
    )
}

/// The width a tile actually draws at in a flush grid of `columns`: the whole
/// pane, split evenly, minus the grid's own leading hairline.
///
/// Density is measured here rather than on a guttered budget: concept 1's grid
/// draws its seam on the edge, so the tiles keep the gutter the old rule
/// reserved. A tile must never be called Compact for room the grid does not
/// take from it.
fn tile_drawn_width(grid_width: f32, columns: usize) -> f32 {
    let columns = columns.max(1) as f32;
    (grid_width - 1.).max(0.) / columns
}

/// The height a tile actually draws at in a flush grid of `columns` tracks and
/// `chats` panes: the stage split over its rows, less the one leading hairline
/// the grid spends.
///
/// The twin of [`tile_drawn_width`], and the half a width ladder cannot see:
/// `ceil(n / columns)` rows of a fixed stage, so opening more chats shortens
/// every pane without narrowing one. `pub` only for
/// `tests/tile_density_probe.rs`, which sweeps it against the room ladder.
#[doc(hidden)]
pub fn tile_drawn_height(stage_height: f32, chats: usize, columns: usize) -> f32 {
    let columns = columns.max(1);
    let rows = chats.max(1).div_ceil(columns).max(1) as f32;
    (stage_height - 1.).max(0.) / rows
}

#[derive(Clone)]
pub enum SideMenuAction {
    OpenFolder(String),
    RemoveWorkspace(String),
    FavoriteWorkspace(String),
    UnfavoriteWorkspace(String),
    PinChat(String),
    UnpinChat(String),
    RenameChat(String),
    DeleteChat(String),
}

impl SideMenuAction {
    fn label(&self) -> &'static str {
        match self {
            SideMenuAction::OpenFolder(_) => "Open folder",
            SideMenuAction::RemoveWorkspace(_) => "Remove workspace",
            SideMenuAction::FavoriteWorkspace(_) => "Add to favorites",
            SideMenuAction::UnfavoriteWorkspace(_) => "Remove from favorites",
            SideMenuAction::PinChat(_) => "Pin",
            SideMenuAction::UnpinChat(_) => "Unpin",
            SideMenuAction::RenameChat(_) => "Rename",
            SideMenuAction::DeleteChat(_) => "Delete",
        }
    }
}

/// A context menu request produced by row closures (App-only context) and
/// consumed by the window render through a channel.
#[derive(Clone)]
pub struct MenuState {
    pub x: f32,
    pub y: f32,
    pub rows: Vec<SideMenuAction>,
}

/// Shaped width of one line in the UI face. The sidebar uses it to decide
/// whether a row still has room for its optional harness label before the
/// title has to truncate.
fn line_width(window: &Window, text: &str, font_size: f32, weight: gpui::FontWeight) -> f32 {
    // layout_line only lays out one line; a server title that slipped a
    // newline in is measured up to that break (the row clips it anyway)
    let text = text.split(['\n', '\r']).next().unwrap_or(text);
    if text.is_empty() {
        return 0.;
    }
    let mut font = gpui::font(theme::ui_font());
    font.weight = weight;
    let run = gpui::TextRun {
        len: text.len(),
        font,
        color: gpui::Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(text, px(font_size), &[run], None)
        .width
        .as_f32()
}

/// The star of the station repos list, in a sidebar row's hover actions:
/// filled in the accent when the item is a favorite, hidden until the row is
/// hovered otherwise. The click must stop propagation — the press is not on
/// the row.
fn star_toggle(
    id: gpui::ElementId,
    favorite: bool,
    icon_px: f32,
    row_group: &'static str,
    on_toggle: impl Fn(&mut gpui::App) + 'static,
) -> gpui::AnyElement {
    let label = if favorite {
        "Remove from favorites"
    } else {
        "Add to favorites"
    };
    tip(
        div()
            .id(id)
            .a11y_toggle(label, favorite)
            .cursor_pointer()
            .p_1()
            .rounded_sm()
            .hover(|s| s.bg(theme::HOVER))
            .when(!favorite, |star| {
                star.invisible().group_hover(row_group, |s| s.visible())
            })
            .on_click(move |_, _, cx| {
                // the star is not a press on the row
                cx.stop_propagation();
                on_toggle(cx);
            })
            .child(crate::ui::icon(
                if favorite {
                    "icons/icon-star-filled.svg"
                } else {
                    "icons/icon-star.svg"
                },
                px(icon_px),
                if favorite {
                    theme::accent_ink()
                } else {
                    theme::text_muted()
                },
            )),
        label,
    )
    .into_any_element()
}

/// Harness-independent workspace menu: servers are auto-managed (expanding a
/// workspace connects them), so the entries are the star and the folder.
/// Only folder rows open it — Tasks carries no menu — and the guard below
/// keeps the built-in workspace unremovable should a caller slip through.
fn ws_menu_rows(store: &Store, path: &str) -> Vec<SideMenuAction> {
    let Some(ws) = store.workspaces.iter().find(|w| w.folder_path() == path) else {
        return Vec::new();
    };
    let mut rows = vec![
        if ws.is_favorite {
            SideMenuAction::UnfavoriteWorkspace(path.into())
        } else {
            SideMenuAction::FavoriteWorkspace(path.into())
        },
        SideMenuAction::OpenFolder(path.to_string()),
    ];
    if !ws.is_general() {
        rows.push(SideMenuAction::RemoveWorkspace(path.to_string()));
    }
    rows
}

/// The second click's words: what removing the folder deletes for good.
fn removal_label((chats, pinned, running): (usize, usize, usize)) -> SharedString {
    if chats == 0 {
        return "Confirm".into();
    }
    let mut detail = Vec::new();
    if pinned > 0 {
        detail.push(format!("{pinned} pinned"));
    }
    if running > 0 {
        detail.push(format!("{running} still working"));
    }
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({})", detail.join(", "))
    };
    let plural = if chats == 1 { "" } else { "s" };
    format!("Delete {chats} chat{plural}{detail} for good").into()
}

fn chat_menu_rows(store: &Store, id: &str) -> Vec<SideMenuAction> {
    let pinned = store.ui.pins.contains_key(id);
    vec![
        if pinned {
            SideMenuAction::UnpinChat(id.into())
        } else {
            SideMenuAction::PinChat(id.into())
        },
        SideMenuAction::RenameChat(id.into()),
        SideMenuAction::DeleteChat(id.into()),
    ]
}

/// A transcript picture held open over the window: the file it came from and
/// the window's own decoded copy of it.
struct ImagePreview {
    name: String,
    image: Arc<gpui::RenderImage>,
}

pub struct WarpWindow {
    pub store: Entity<Store>,
    tile_views: HashMap<String, Entity<TileView>>,
    /// the app's tooltip overlay (also reachable via the TooltipHost global);
    /// rendered as the last child so popups paint above everything
    tooltip_overlay: Entity<gpui_kit::base::TooltipOverlay>,
    /// the read-only text menu's action anchor; rendered once at the root
    text_menu: Entity<TextMenuAnchor>,
    menu_sender_cell: async_channel::Sender<MenuState>,
    menu_receiver: async_channel::Receiver<MenuState>,
    menu: Option<MenuState>,
    add_folder_sender: async_channel::Sender<String>,
    add_folder_receiver: async_channel::Receiver<String>,
    settings_buffers: SettingsBuffers,
    /// What the open page last showed as saved: only values that differ from
    /// it are the person's edits (see [`SettingsBuffers::rebased`]).
    settings_baseline: SettingsBuffers,
    /// The harness whose disable is waiting for the second click because a
    /// turn is running.
    harness_disable_arm: Option<String>,
    /// The Start/Stop row's own confirmation. It is a second field on purpose:
    /// sharing `harness_disable_arm` with the disable switch painted BOTH rows
    /// as "Confirm …" from one click, so each row now owns the arm it draws.
    harness_stop_arm: Option<String>,
    /// The Settings page's open section.
    settings_section: SettingsSection,
    /// About: which suite member the detail shows; the app you are in until
    /// another is picked.
    pub(crate) about_selected: warpui_kit_core::about::AppId,
    /// The installed members the About list renders: the running app from its
    /// own build facts, then the siblings the one background scan finds.
    pub(crate) about_members: Vec<warpui_kit_core::about::Member>,
    /// The family scan has been started; reopening About keeps the list it
    /// landed instead of probing again.
    pub(crate) about_scan_started: bool,
    /// The license card is up over the About screen.
    pub(crate) about_license_open: bool,
    /// The license document, built the first time the card opens: read-only
    /// markdown, so the GPL reads as prose and its text is selectable.
    pub(crate) about_license: Option<gpui::Entity<warpui_kit_markdown::LiveEditorState>>,
    /// The harness the Chat defaults page is configuring: the segmented
    /// control writes it and the model picker scopes its catalog to it.
    settings_harness: Entity<crate::ui::settings::HarnessChoice>,
    /// The Prompt optimizer section's harness scope (separate from Chat
    /// defaults so the two pickers can show different catalogs).
    optimizer_harness: Entity<crate::ui::settings::HarnessChoice>,
    /// E2E hook: WARP_AGENT_PAGE=settings[-chat|-permissions|-server] opens
    /// the rail's Settings section after the first window exists (the pointer
    /// cannot reach a hidden window, and probes need the page).
    open_settings_on_first_render: Option<SettingsSection>,
    /// E2E hook: WARP_AGENT_PAGE=about opens the rail's About section, for the
    /// same reason.
    open_about_on_first_render: bool,
    settings_fields: Vec<(String, Entity<InputState>)>,
    /// The pending debounced settings commit: every field keystroke bumps it,
    /// the task that fired for an older sequence stands down.
    settings_commit_seq: usize,
    /// The last sequence a commit actually landed for: leaving the settings
    /// page flushes only a commit that is still pending.
    settings_committed_seq: usize,
    /// leaf renderers for the plain settings fields — keystrokes repaint
    /// only the field, never the window (see InputLeaf below)
    settings_leafs: Vec<(String, Entity<InputLeaf>)>,
    /// the Model field + its standalone picker component
    settings_model_picker: Option<Entity<FilteredPicker>>,
    /// the Variant field + its standalone picker component; scoped to the
    /// selected model's variants
    settings_variant_picker: Option<Entity<FilteredPicker>>,
    /// The Chat defaults page's agent (preset) picker; present only while the
    /// page is open, like the model and variant pickers.
    settings_agent_picker: Option<Entity<FilteredPicker>>,
    /// The Prompt optimizer section's model picker.
    optimizer_model_picker: Option<Entity<FilteredPicker>>,
    /// The shared prompt-template manager for the optimizer skill.
    prompt_template_manager: Option<Entity<PromptTemplateManager>>,
    /// The last settled template state fed to the manager (id, content,
    /// customized), so a render does not re-seed the editor every frame.
    last_prompt_template_loaded: Option<(String, String, bool)>,
    /// session being renamed + its edit field (state for the Enter
    /// subscription, leaf for the per-keystroke renderer)
    rename: Option<(String, Entity<InputState>, Entity<InputLeaf>)>,
    /// workspace-name filter text; keystrokes land in the sidebar filter
    /// leaf (InputLeaf) and only a Change event copies the text out and
    /// nudges the window to refilter the list
    sidebar_filter: String,
    /// the scope chip under the filter field: All, Needs attention, Favorites or
    /// Running. Kept in the window, like the filter text, so it is a view
    /// state and never touches the saved layout.
    sidebar_scope: SidebarScope,
    /// the filter input isolated in a leaf so typing doesn't repaint the
    /// whole window (created on first sidebar render — InputState needs
    /// the window)
    sidebar_filter_leaf: Option<Entity<InputLeaf>>,
    /// sidebar relative-time labels cached per chat (updated_ms → label);
    /// entries older than the current minute bucket are rebuilt wholesale —
    /// the label text changes at most once a minute, so the store's
    /// chrono-format runs once per minute per chat instead of per repaint
    sidebar_labels: HashMap<String, (i64, SharedString)>,
    sidebar_labels_minute: i64,
    /// active sidebar resize: (start pointer x, start sidebar width); shared with
    /// the paint-phase listener registration because window.on_mouse_event may
    /// only be called during paint in this gpui rev
    splitter_drag: std::rc::Rc<std::cell::Cell<Option<(gpui::Pixels, f32)>>>,
    /// the chat row's trash button that is one click from deleting: its chat
    /// id. First click arms (the icon turns red), the second deletes — the
    /// same arm-then-run dance the ⋯ menu's Delete row plays.
    delete_armed: Option<String>,
    /// Counts the arms, so an old arm's timeout leaves a newer one alone.
    delete_arm_seq: u64,
    /// A chat this window just opened for typing; its view does not exist
    /// before the next frame.
    focus_new_chat: bool,
    /// The note the store could not place in a tile (no chat was open), held
    /// here so the strip under the title bar can draw it. `(text, is_error)`.
    /// The store hands it over once; the strip stays until it is dismissed,
    /// because a message that vanishes on the next repaint is a message nobody
    /// read — the same reason a tile's own note is not a toast.
    banner: Option<(String, bool)>,
    /// A transcript picture opened at full size, over every pane. The decoded
    /// copy is the window's own: the tile may close (and drop its atlas
    /// entries) while the overlay is still up.
    image_preview: Option<ImagePreview>,
    /// The overlay takes the keys while it is up, so a keystroke does not fall
    /// through to the composer behind it.
    image_preview_focus: FocusHandle,
    /// The sidebar's keyboard cursor and focus, and the offset that keeps a
    /// stepped row in view.
    sidebar_cursor: Option<SidebarCursor>,
    sidebar_focus: FocusHandle,
    sidebar_scroll: UniformListScrollHandle,
    /// The OS title the last frame set: the same activity line as the
    /// titlebar chip, written only when it changes.
    window_title: String,
    /// A left press landed on the title bar and no motion has started the
    /// window move yet. Linux starts the move on the first motion (a plain
    /// click never drags), Windows answers the same press through the bar's
    /// `HTCAPTION` hitbox, so this flag is only read on the move path.
    titlebar_should_move: bool,
    /// A retry frame was asked for while the answer is unknown.
    zoom_retry: bool,
    /// The title-bar running panel is open: every live chat, in the order it
    /// started. Closed by a press outside, Escape, or the last chat settling.
    running_open: bool,
    /// The window root's focus. The body is not made of text fields, so
    /// without a root handle Escape, `?` and Ctrl+\ only fire after an input
    /// has been clicked.
    root_focus: FocusHandle,
    /// The keyboard sheet is up over everything.
    shortcuts_open: bool,
    /// The sheet's focus, tracked by the card so the list underneath stops
    /// taking keys while it is open.
    shortcuts_focus: FocusHandle,
    /// E2E hook: WARP_AGENT_SHORTCUTS=1 opens the sheet on launch (a hidden
    /// window takes no pointer, so a capture needs the card to open itself).
    open_shortcuts_on_first_render: bool,
    /// The window has no `Window` at construction, so the root takes the
    /// keyboard on the first frame instead.
    root_focus_pending: bool,
    /// The focusable panes drawn this frame, left to right: the sidebar and
    /// then each mounted tile's transcript. Cleared at the top of the frame
    /// and shared with the views that draw them.
    pane_nav: Rc<PaneNav>,
    /// warp-flow's Flow sheet: the runs that wait on a person and the ones
    /// that move. The sheet owns its focus and cursor; the window owns whether
    /// it is up, so a close can hand the keyboard back to the root.
    flow: Entity<crate::ui::flow::FlowSheet>,
    /// E2E hook: WARP_AGENT_FLOW=1 raises the Flow sheet on launch (a hidden
    /// window takes no pointer, so a capture needs the card to open itself).
    open_flow_on_first_render: bool,
}

impl WarpWindow {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, move |this, _, cx| {
            // a door command (Warp Station's Chat here, Open in Warp, a second
            // launch) asks the app to come forward; activate the window itself,
            // not the app, because App::activate is a Linux no-op
            if this.store.update(cx, |s, _| s.take_focus_request()) {
                // defer: this observer already holds WarpWindow's lease, and
                // update_window re-enters the same root view
                if let Some(handle) = cx.windows().into_iter().next() {
                    cx.defer(move |cx| {
                        if let Err(err) = cx.update_window(handle, |_, window, _| {
                            window.activate_window();
                        }) {
                            tracing::warn!("focus request could not activate the window: {err}");
                        }
                    });
                }
            }
        })
        .detach();
        let (menu_tx, menu_rx) = async_channel::unbounded::<MenuState>();
        let (folder_tx, folder_rx) = async_channel::unbounded::<String>();
        let settings_buffers = SettingsBuffers::from_settings(&store.read(cx).settings);
        let settings_harness =
            cx.new(|_| crate::ui::settings::HarnessChoice(settings_buffers.harness()));
        let optimizer_harness = cx.new(|_| {
            crate::ui::settings::HarnessChoice(settings_buffers.optimizer_harness.clone())
        });
        let font_meta = store.read(cx).fonts.font_meta;
        let tooltip_overlay = tooltip::install(cx, font_meta);
        let text_menu = text_menu::install(cx);
        // E2E hook: WARP_AGENT_SHORTCUTS=1 opens the sheet on launch (a hidden
        // window takes no pointer, so a capture needs the card to open itself).
        let open_shortcuts = matches!(std::env::var("WARP_AGENT_SHORTCUTS").as_deref(), Ok("1"));
        // E2E hook: WARP_AGENT_FLOW=1 raises the Flow sheet on launch, for the
        // same reason.
        let open_flow = matches!(std::env::var("WARP_AGENT_FLOW").as_deref(), Ok("1"));
        // the root's handle and the sheet's return target are one handle: the
        // sheet hands the keys back here when it closes
        let root_focus = cx.focus_handle();
        let flow =
            cx.new(|cx| crate::ui::flow::FlowSheet::new(store.clone(), root_focus.clone(), cx));
        Self {
            store,
            tile_views: HashMap::new(),
            tooltip_overlay,
            text_menu,
            menu_sender_cell: menu_tx,
            menu_receiver: menu_rx,
            menu: None,
            add_folder_sender: folder_tx,
            add_folder_receiver: folder_rx,
            settings_baseline: settings_buffers.clone(),
            settings_buffers,
            harness_disable_arm: None,
            harness_stop_arm: None,
            settings_section: SettingsSection::Appearance,
            about_selected: about::AppId::Agent,
            // the screen never renders empty: the running app needs no probe,
            // the siblings land from the one background scan
            about_members: vec![warpui_kit_core::about::current_member(
                about::AppId::Agent,
                &warpui_kit_core::build_info!(),
            )],
            about_scan_started: false,
            about_license_open: false,
            about_license: None,
            settings_harness,
            optimizer_harness,
            open_settings_on_first_render: match std::env::var("WARP_AGENT_PAGE").as_deref() {
                Ok("settings") => Some(SettingsSection::Appearance),
                Ok("settings-chat") => Some(SettingsSection::ChatDefaults),
                Ok("settings-optimizer") => Some(SettingsSection::PromptOptimizer),
                Ok("settings-permissions") => Some(SettingsSection::Permissions),
                Ok("settings-notifications") => Some(SettingsSection::Notifications),
                Ok("settings-server") => Some(SettingsSection::Server),
                _ => None,
            },
            open_about_on_first_render: matches!(
                std::env::var("WARP_AGENT_PAGE").as_deref(),
                Ok("about")
            ),
            settings_fields: Vec::new(),
            settings_commit_seq: 0,
            settings_committed_seq: 0,
            settings_leafs: Vec::new(),
            settings_model_picker: None,
            settings_variant_picker: None,
            settings_agent_picker: None,
            optimizer_model_picker: None,
            prompt_template_manager: None,
            last_prompt_template_loaded: None,
            rename: None,
            sidebar_filter: String::new(),
            sidebar_scope: SidebarScope::All,
            sidebar_filter_leaf: None,
            sidebar_labels: HashMap::new(),
            sidebar_labels_minute: -1,
            splitter_drag: std::rc::Rc::new(std::cell::Cell::new(None)),
            delete_armed: None,
            delete_arm_seq: 0,
            focus_new_chat: false,
            banner: None,
            image_preview: None,
            image_preview_focus: cx.focus_handle(),
            sidebar_cursor: None,
            sidebar_focus: cx.focus_handle(),
            sidebar_scroll: UniformListScrollHandle::default(),
            window_title: String::new(),
            titlebar_should_move: false,
            zoom_retry: false,
            running_open: false,
            root_focus,
            shortcuts_open: false,
            shortcuts_focus: cx.focus_handle(),
            open_shortcuts_on_first_render: open_shortcuts,
            root_focus_pending: true,
            pane_nav: Rc::new(PaneNav::new()),
            flow,
            open_flow_on_first_render: open_flow,
        }
    }
}

/// The sentence an empty grid says, chosen from the store's workspace facts.
/// One function so the frame and the probe's accessor can only agree: a branch
/// added here is a branch both of them read.
///
/// There is no "start the server" branch. Starting a server is not a job the
/// window asks a person to do: opening a chat starts its workspace's server,
/// opening a folder starts it (to fill the list), and the restore banner starts
/// it for the chats it reopens. A sentence telling someone to start one and a
/// button under it were the app asking for a step it performs itself on the
/// next click it already offers — so the empty state names that click instead.
fn empty_state_hint(has_no_ws: bool) -> Option<&'static str> {
    if has_no_ws {
        Some("Add a workspace folder to begin.")
    } else {
        // A workspace exists and nothing is open. Its server may be down: that
        // is why the sidebar can read "No chats yet" over a folder that has
        // chats. Both the + and the folder row start it, which is what the
        // sentence points at rather than asking for a separate step.
        Some("Open a chat from the sidebar, or start a new one with the + next to a workspace.")
    }
}

/// One stable key per menu action, so arming a destructive row survives the
/// re-render that shows Confirm.
fn menu_action_key(action: &SideMenuAction) -> String {
    match action {
        SideMenuAction::OpenFolder(path) => format!("open-folder:{path}"),
        SideMenuAction::RemoveWorkspace(path) => format!("remove-workspace:{path}"),
        SideMenuAction::FavoriteWorkspace(path) => format!("favorite-ws:{path}"),
        SideMenuAction::UnfavoriteWorkspace(path) => format!("unfavorite-ws:{path}"),
        SideMenuAction::PinChat(id) | SideMenuAction::UnpinChat(id) => format!("pin:{id}"),
        SideMenuAction::RenameChat(id) => format!("rename:{id}"),
        SideMenuAction::DeleteChat(id) => format!("delete-chat:{id}"),
    }
}

fn execute_menu_action(store: &Entity<Store>, action: &SideMenuAction, cx: &mut App) {
    store.update(cx, |s, cx| match action {
        SideMenuAction::OpenFolder(path) => {
            if let Err(err) = crate::services::open_folder(path) {
                tracing::warn!("open folder failed: {err}");
            }
        }
        SideMenuAction::RemoveWorkspace(path) => s.remove_workspace(path, cx),
        SideMenuAction::FavoriteWorkspace(path) => s.toggle_workspace_favorite(path, cx),
        SideMenuAction::UnfavoriteWorkspace(path) => s.toggle_workspace_favorite(path, cx),
        SideMenuAction::PinChat(id) => s.toggle_pin(id, cx),
        SideMenuAction::UnpinChat(id) => s.toggle_pin(id, cx),
        SideMenuAction::RenameChat(id) => s.begin_rename(id, cx),
        SideMenuAction::DeleteChat(id) => s.delete_session(id, cx),
    });
}

/// A switch's mastered rows stay in place and dim while the master is off,
/// indented under it. The row keeps its real control and selector; only the
/// wrapper changes, so a flip never moves the page.
fn dim_child_rows(rows: &mut [gpui::AnyElement], indent: f32, dim: bool) {
    for row in rows {
        let child = std::mem::replace(row, gpui::div().into_any_element());
        *row = gpui::div()
            .w_full()
            .min_w_0()
            .when(indent > 0., |line| line.pl(px(indent)))
            .when(dim, |line| line.opacity(0.55))
            .child(child)
            .into_any_element();
    }
}

impl Render for WarpWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        // the chip and the OS title read the same job list the running panel
        // draws — a closed tile keeps its chat running, so the open tiles
        // alone would say nothing runs while work does
        let activity = self.store.read(cx).activity();
        let title = warpui_kit_core::activity::activity_title("Warp Agent", activity.as_deref());
        if self.window_title != title {
            window.set_window_title(&title);
            self.window_title = title;
        }
        // The pane order is rebuilt every frame: a list that is not drawn this
        // time stops being a `←`/`→` stop.
        self.pane_nav.begin_frame();
        // The window has no focus until the first frame; without this root the
        // window-level chords only fire after an input has been clicked.
        if self.root_focus_pending {
            self.root_focus_pending = false;
            window.focus(&self.root_focus, cx);
        }
        if self.open_shortcuts_on_first_render {
            self.open_shortcuts_on_first_render = false;
            self.open_shortcuts(window, cx);
        }
        // The card owns the keyboard while it is up: if a node that took focus
        // left the tree, keep the sheet's focus instead of handing the keys
        // back to the lists behind it.
        if self.shortcuts_open && !self.shortcuts_focus.is_focused(window) {
            window.focus(&self.shortcuts_focus, cx);
        }
        if self.open_flow_on_first_render {
            self.open_flow_on_first_render = false;
            self.open_flow(window, cx);
        }
        if let Some(section) = self.open_settings_on_first_render.take() {
            self.open_settings(window, cx);
            self.settings_section = section;
        }
        if self.open_about_on_first_render {
            self.open_about_on_first_render = false;
            self.open_about(cx);
        }
        // pending folder picks + menu requests from App-only closures
        while let Ok(path) = self.add_folder_receiver.try_recv() {
            self.store.update(cx, |s, cx| s.add_workspace(&path, cx));
        }
        while let Ok(menu) = self.menu_receiver.try_recv() {
            self.menu = Some(menu);
            // a fresh menu starts unarmed: an old Confirm state belongs to a
            // menu that is no longer on screen. The row trash's arm resets
            // with it — an armed button behind an open menu is a trap.
            self.delete_armed = None;
            self.store.update(cx, |s, _| s.menu_armed = None);
        }

        // rename field lifecycle: create when a row enters edit, drop when it leaves
        let (editing, draft) = {
            let store = self.store.read(cx);
            store
                .workspaces
                .iter()
                .flat_map(|w| w.chats.iter())
                .find(|c| c.is_editing)
                .map(|c| (Some(c.id.clone()), Some(c.draft_title.clone())))
                .unwrap_or((None, None))
        };
        self.sync_rename_field(editing, draft, window, cx);

        // A note the store could not place in a tile (no chat was open) waits
        // there; take it once and hold it here until it is dismissed, so the
        // strip does not blink out on the next repaint.
        if self.banner.is_none()
            && let Some(taken) = self.store.update(cx, |store, _| store.take_banner())
        {
            self.banner = Some(taken);
        }

        // a press on a transcript picture asks for the full view; the window
        // decodes its own copy once, so a chat closing behind the overlay
        // cannot free what it paints
        if let Some((name, png)) = self.store.update(cx, |store, _| store.take_image_preview()) {
            self.open_image_preview(name, &png, window, cx);
        }

        let fonts = self.store.read(cx).fonts;
        let sidebar_visible = self.store.read(cx).sidebar_visible;
        // Settings brings its own section list; the chat tree steps aside
        let settings_open = self.store.read(cx).is_settings_open;
        let page_open = settings_open || self.store.read(cx).is_about_open;

        let list_shown = sidebar_visible && !page_open && !self.grid_takes_the_list(window, cx);
        let mut content = shell::panes().child(self.render_rail(window, cx));
        if list_shown {
            content = content.child(self.render_sidebar(window, cx));
            content = content.child(self.render_splitter());
        }
        content = content.child(self.render_main(list_shown, window, cx));

        let mut root = div()
            .id("app-root")
            .role(Role::Application)
            .aria_label("Warp Agent")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::window_chrome())
            .text_color(theme::text())
            .font_family(theme::ui_font())
            // the window root answers the chords no list owns: `?`/Ctrl+/ for
            // the shortcut sheet, Ctrl+\ for the list, Ctrl+C for a read-only
            // selection, Ctrl+W for the focused chat (Shift: every open chat)
            // and Ctrl+N for a new chat (Shift: in the focused chat's
            // workspace). The sheet is modal: while it is up only Escape and
            // the help chord answer.
            .track_focus(&self.root_focus)
            // any press outside the running panel takes it down; the chip and
            // the panel itself stop the press from reaching this handler
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.running_open {
                        this.running_open = false;
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let key = event.keystroke.key.as_str();
                // `?` and Ctrl+/ are the keyboard sheet; neither fires while a
                // field owns the keys, so typing a question mark stays typing.
                let in_field = window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("Input"));
                let help_key = !modifiers.alt
                    && !modifiers.platform
                    && (event.keystroke.key_char.as_deref() == Some("?")
                        || key == "?"
                        || (key == "/" && (modifiers.shift || modifiers.control)));
                // The full-size picture is modal: Escape closes it, and no
                // other chord reaches the panes behind it.
                if this.image_preview.is_some() {
                    if key == "escape" {
                        this.close_image_preview(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.shortcuts_open {
                    if key == "escape" || help_key {
                        this.close_shortcuts(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                // The Flow sheet is modal too: Ctrl+Shift+F toggles it, and
                // while it is up only read-only Copy belongs to the window —
                // every other chord must not reach the lists behind the card.
                let flow_open = this.flow.read(cx).is_open();
                if modifiers.control && modifiers.shift && key == "f" {
                    if flow_open {
                        this.close_flow(window, cx);
                    } else {
                        this.open_flow(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                if flow_open && !(modifiers.control && !modifiers.shift && key == "c") {
                    cx.stop_propagation();
                    return;
                }
                if help_key && !in_field {
                    this.open_shortcuts(window, cx);
                    cx.stop_propagation();
                    return;
                }
                // Escape dismisses the open overlay before anything under it
                // answers: first the title bar's running panel, then each
                // tile's own popovers (flyout, composer pickers, image menu).
                if key == "escape" {
                    if let Some((id, _, _)) = &this.rename {
                        let id = id.clone();
                        this.store.update(cx, |s, cx| s.cancel_rename(&id, cx));
                        cx.stop_propagation();
                        return;
                    }
                    if this.running_open {
                        this.running_open = false;
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    let views: Vec<_> = this.tile_views.values().cloned().collect();
                    let mut closed = false;
                    for view in views {
                        if view.update(cx, |tile, cx| tile.dismiss_overlays(cx)) {
                            closed = true;
                        }
                    }
                    if closed {
                        cx.stop_propagation();
                        return;
                    }
                }
                // Copy for the read-only text: the transcript's markdown
                // surfaces and the guard's `TextView` take no focus, so their
                // own Copy action never dispatches. Hand the selection (the
                // window's, or the document's) to the clipboard here; a
                // focused field keeps its own Copy.
                if modifiers.control && !modifiers.shift && key == "c" && !in_field {
                    let selected = {
                        let text = gpui_kit::base::TextSelection::selected_text(window, cx);
                        (!text.is_empty())
                            .then_some(text)
                            .or_else(|| warpui_kit_markdown::read_only_selection_text(cx))
                    };
                    if let Some(text) = selected.filter(|text| !text.is_empty()) {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.stop_propagation();
                        return;
                    }
                }
                if modifiers.control && !modifiers.shift && key == "\\" {
                    let visible = this.store.read(cx).sidebar_visible;
                    this.store
                        .update(cx, |s, cx| s.set_sidebar_visible(!visible, cx));
                    cx.stop_propagation();
                    cx.notify();
                }
                // The stage's arrangement, on the same keys as the title bar's
                // cycle button: one press moves between the layouts the
                // Settings page names. A field keeps its own Ctrl Shift L.
                if modifiers.control
                    && modifiers.shift
                    && !modifiers.alt
                    && !modifiers.platform
                    && key == "l"
                    && !in_field
                {
                    this.store.update(cx, |s, cx| s.cycle_chat_layout(cx));
                    cx.stop_propagation();
                    cx.notify();
                }
                // The title bar carries one search over the list under it, so
                // the family's chord for it applies here too: `Ctrl K` focuses
                // the filter and selects the previous term, so typing starts a
                // new one instead of appending. `Ctrl F` is the same verb — a
                // person who learned search as "find" should not have to learn
                // this window spells it `K`.
                if modifiers.control
                    && !modifiers.shift
                    && !modifiers.alt
                    && !modifiers.platform
                    && matches!(key, "k" | "f")
                    && !in_field
                {
                    // A hidden list has no field to focus, and searching a
                    // list nobody can see is not the verb: bring the tree
                    // back first, the way opening a search implies.
                    if !this.store.read(cx).sidebar_visible {
                        this.store
                            .update(cx, |s, cx| s.set_sidebar_visible(true, cx));
                    }
                    if this.store.read(cx).is_settings_open {
                        this.close_settings(cx);
                    }
                    this.close_about(cx);
                    // `Ctrl F` inside a field stays the field's own chord — a
                    // focused input keeps both, as it keeps `Ctrl W`.
                    this.focus_sidebar_filter(window, cx);
                    cx.stop_propagation();
                    return;
                }
                // Closing a chat: the focused one, or every open one with
                // Shift. The store owns the close (it re-parks pending cards,
                // re-focuses and persists), so the chord only names the keys —
                // and it keeps its hands off while a field owns them, so a
                // Ctrl+W typed in the composer stays the editor's word-delete.
                if modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && key == "w"
                    && !in_field
                {
                    // Settings covers the chats: nothing unseen is closed.
                    if this.store.read(cx).is_settings_open {
                        cx.stop_propagation();
                        return;
                    }
                    let keys: Vec<String> = if modifiers.shift {
                        // collected before the loop: a close re-focuses as it
                        // goes, and `open_tiles` is borrowed for the walk
                        this.store
                            .read(cx)
                            .open_tiles
                            .iter()
                            .filter(|tile| !tile.background)
                            .map(|tile| tile.key.clone())
                            .collect()
                    } else {
                        this.store.read(cx).focused_tile_key().into_iter().collect()
                    };
                    for key in keys {
                        this.store.update(cx, |s, cx| s.close_tile(&key, cx));
                    }
                    cx.stop_propagation();
                    return;
                }
                // A new chat in the selected workspace, or in the focused
                // chat's own workspace with Shift. `tile_ws_key` is the
                // store's one answer to "which workspace does this tile talk
                // to": the session's workspace, and the selected one for an
                // unsent draft (a draft has no session to map yet) — so a
                // focused draft lands where plain Ctrl+N would, instead of
                // inventing a workspace it could not name.
                if modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && key == "n"
                    && !in_field
                {
                    if this.store.read(cx).is_settings_open {
                        this.close_settings(cx);
                    }
                    this.close_about(cx);
                    let target = {
                        let store = this.store.read(cx);
                        if modifiers.shift {
                            store
                                .focused_tile_key()
                                .and_then(|key| store.tile_ws_key(&key))
                        } else {
                            None
                        }
                    };
                    match target {
                        Some(path) => this
                            .store
                            .update(cx, |s, cx| s.new_chat_for_workspace(&path, cx)),
                        None => this.store.update(cx, |s, cx| s.new_chat(cx)),
                    }
                    this.focus_new_chat = true;
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            // mounts the window's selection machinery: the diff bodies and
            // markdown views register with it for drag selection and copy
            .child(gpui_kit::base::TextSelectionLayer)
            .child(self.text_menu.clone())
            .child(self.render_titlebar(window, cx))
            .child(content);

        // the running panel hangs under the title bar's chip, above the panes
        if let Some(panel) = self.render_running_panel(window, cx) {
            root = root.child(panel);
        }

        // context menu overlay
        if let Some(menu) = self.menu.clone() {
            let store_handle = self.store.clone();
            let window_handle = cx.entity();
            let mut rows = div().flex().flex_col();
            for (i, row) in menu.rows.iter().enumerate() {
                let action = row.clone();
                let destructive = matches!(
                    action,
                    SideMenuAction::DeleteChat(_) | SideMenuAction::RemoveWorkspace(_)
                );
                let key = menu_action_key(&action);
                let armed = destructive
                    && self
                        .store
                        .read(cx)
                        .menu_armed
                        .as_deref()
                        .is_some_and(|k| k == key);
                let label = match &action {
                    SideMenuAction::RemoveWorkspace(path) if armed => {
                        removal_label(self.store.read(cx).workspace_removal(path))
                    }
                    _ if armed => "Confirm".into(),
                    _ => SharedString::from(action.label()),
                };
                rows = rows.child(menu_row(
                    gpui::ElementId::NamedInteger("menu".into(), i as u64),
                    label,
                    // the sidebar and chat menus have no keyboard shortcuts:
                    // a row prints no keycap rather than inventing one
                    None,
                    destructive,
                    fonts.font_body,
                    {
                        let store_handle = store_handle.clone();
                        let window_handle = window_handle.clone();
                        let key = key.clone();
                        move |_, _, cx| {
                            // the design's second click: a destructive row arms
                            // in place, the next click on it runs
                            let already = store_handle
                                .read(cx)
                                .menu_armed
                                .as_deref()
                                .is_some_and(|k| k == key);
                            if destructive && !already {
                                store_handle.update(cx, |s, cx| {
                                    s.menu_armed = Some(key.clone());
                                    cx.notify();
                                });
                                return;
                            }
                            store_handle.update(cx, |s, _| s.menu_armed = None);
                            execute_menu_action(&store_handle, &action, cx);
                            // menu rows stop the mouse-down, so the card's
                            // `on_click` never fires for a press on a row: a
                            // row that ran has to close the menu itself, or
                            // the stale menu stays up over the changed list
                            window_handle.update(cx, |this, cx| {
                                this.menu = None;
                                cx.notify();
                            });
                        }
                    },
                ));
            }
            root = root.child(
                div()
                    .id("menu-catcher")
                    .absolute()
                    .inset_0()
                    // hitbox hover is geometric in gpui: without occlusion the
                    // sidebar row under a menu item receives the same click
                    .occlude()
                    // dismiss on full click, not mouse-down: a down-handler here
                    // unmounts the menu rows before their on_click (mouse-up) runs
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu = None;
                        this.store.update(cx, |s, _| s.menu_armed = None);
                        cx.notify();
                    }))
                    .child(
                        div().absolute().left(px(menu.x)).top(px(menu.y)).child(
                            popover_card()
                                .id("menu-card")
                                .min_w(px(180.))
                                // A press on the card's own padding closes the
                                // menu. Row presses never reach this listener:
                                // menu rows stop the mouse-down, so their
                                // `on_click` is not paired and the row closes
                                // the menu itself once its action has run.
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.menu = None;
                                    this.store.update(cx, |s, _| s.menu_armed = None);
                                    cx.notify();
                                }))
                                .child(rows),
                        ),
                    ),
            );
        }

        if self.about_license_open {
            let editor = self.about_license.get_or_insert_with(|| {
                warpui_kit_markdown::read_only_document(
                    crate::ui::about::LICENSE.into(),
                    window,
                    cx,
                )
            });
            let body = warpui_kit_markdown::render_read_only_document_in_card(editor, cx);
            root = root.child(warpui_kit_core::about::license_dialog(
                "about-license",
                "GNU General Public License v3.0",
                body,
                cx.listener(|this, _, _, cx| {
                    this.about_license_open = false;
                    cx.notify();
                }),
            ));
        }

        if self.shortcuts_open {
            let groups = crate::shortcuts::groups();
            let owner = cx.entity();
            root = root.child(warpui_kit_core::shortcuts::dialog(
                "shortcut-sheet",
                "Keyboard shortcuts",
                &groups,
                &self.shortcuts_focus,
                move |_, window, cx| {
                    owner.update(cx, |this, cx| this.close_shortcuts(window, cx));
                },
            ));
        }

        // the Flow sheet hangs over the panes, under the tooltips
        root = root.child(self.flow.clone());

        // the alert toasts sit in the corner above the panes and the Flow
        // sheet: they report something that happened in a chat, so they must
        // not be buried under a page that happens to be open
        if let Some(toasts) = self.render_toasts(cx) {
            root = root.child(toasts);
        }

        // the full-size picture paints over every pane, under the tooltips
        if let Some(preview) = self.render_image_preview(window, cx) {
            root = root.child(preview);
        }

        // tooltips paint above everything, menus included
        root.child(self.tooltip_overlay.clone())
    }
}

/// The settings-page composer state: labeled buffers, labeled leaves and the
/// two catalog pickers (Model and its dependent Variant).
struct SettingsFields {
    fields: Vec<(String, Entity<InputState>)>,
    leafs: Vec<(String, Entity<InputLeaf>)>,
    model_picker: Option<Entity<FilteredPicker>>,
    optimizer_model_picker: Option<Entity<FilteredPicker>>,
    variant_picker: Option<Entity<FilteredPicker>>,
    agent_picker: Option<Entity<FilteredPicker>>,
}

impl WarpWindow {
    /// Arms one row's trash for a few seconds: a forgotten arm must not turn a
    /// later single click into a delete.
    fn arm_delete(&mut self, id: String, cx: &mut Context<Self>) {
        self.delete_armed = Some(id);
        self.delete_arm_seq += 1;
        let seq = self.delete_arm_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DELETE_ARM_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                if this.delete_arm_seq == seq && this.delete_armed.take().is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn sync_rename_field(
        &mut self,
        editing: Option<String>,
        draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (editing, &self.rename) {
            (Some(id), None) => {
                let entity = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(draft.clone().unwrap_or_default())
                });
                let store_handle = self.store.clone();
                let id_enter = id.clone();
                cx.subscribe(&entity, move |_, field, event: &InputEvent, cx| {
                    // Enter commits at once; losing focus commits too, so
                    // clicking another row does not throw the edit away
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let text = field.read(cx).value().to_string();
                        let id = id_enter.clone();
                        store_handle.update(cx, |s, cx| {
                            s.set_rename_draft(&id, text);
                            s.commit_rename(&id, cx);
                        });
                    }
                })
                .detach();
                // per-keystroke renderer as its own leaf: typing in the
                // rename field must not re-render the window
                let leaf = cx.new(|_| InputLeaf {
                    state: entity.clone(),
                    mono: false,
                    icon: None,
                    titlebar: false,
                });
                // editing starts focused: the row's ⋯ -> Rename should put the
                // caret in the title, not ask for a second click
                let focus = entity.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                self.rename = Some((id, entity, leaf));
            }
            (None, Some((_, entity, _))) => {
                // The field goes away with its focus; without a new owner the
                // window's shortcuts would be dead until the next click.
                if entity.read(cx).focus_handle(cx).is_focused(window) {
                    window.focus(&self.root_focus, cx);
                }
                self.rename = None;
            }
            _ => {}
        }
    }

    /// Below the compact width, a grid of two or more takes the list's room.
    fn grid_takes_the_list(&self, window: &Window, cx: &App) -> bool {
        window.viewport_size().width < px(shell::scaled(shell::COMPACT_WINDOW_WIDTH))
            && self
                .store
                .read(cx)
                .open_tiles
                .iter()
                .filter(|t| !t.background)
                .count()
                >= 2
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).is_settings_open {
            return;
        }
        self.close_about(cx);
        self.store.update(cx, |s, _| {
            s.is_settings_open = true;
        });
        self.settings_buffers = SettingsBuffers::from_settings(&self.store.read(cx).settings);
        self.settings_baseline = self.settings_buffers.clone();
        let harness = self.settings_buffers.harness();
        self.settings_harness.update(cx, |scope, cx| {
            scope.0 = harness.clone();
            cx.notify();
        });
        let optimizer_harness = self.settings_buffers.optimizer_harness.clone();
        self.optimizer_harness.update(cx, |scope, cx| {
            scope.0 = optimizer_harness;
            cx.notify();
        });
        let settings = self.make_settings_fields(window, cx);
        self.settings_fields = settings.fields;
        self.settings_leafs = settings.leafs;
        self.settings_model_picker = settings.model_picker;
        self.optimizer_model_picker = settings.optimizer_model_picker;
        self.settings_variant_picker = settings.variant_picker;
        self.settings_agent_picker = settings.agent_picker;
        self.store.update(cx, |s, _| s.refresh_prompt_template());
        cx.notify();
    }

    /// Opens the keyboard sheet and gives it the keys, so no list moves under
    /// the card.
    fn open_shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shortcuts_open {
            return;
        }
        self.shortcuts_open = true;
        window.focus(&self.shortcuts_focus, cx);
        cx.notify();
    }

    /// Closes the sheet and hands the keyboard back to the window root; a
    /// focused element that leaves the tree would otherwise leave the window's
    /// keys dead until the next click.
    fn close_shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.shortcuts_open {
            return;
        }
        self.shortcuts_open = false;
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// Raises the Flow sheet over the grid, the way the keyboard card rises:
    /// the card takes the keyboard, and opening it is also the retry — the
    /// store asks the door for a fresh board on the same click.
    pub(crate) fn open_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flow.read(cx).is_open() {
            return;
        }
        // the pages replace the grid; the sheet hangs over whatever is there
        self.close_settings(cx);
        self.close_about(cx);
        self.flow.update(cx, |sheet, cx| sheet.open(window, cx));
        self.store.update(cx, |store, cx| store.flow_refresh(cx));
        cx.notify();
    }

    /// Dismisses the Flow sheet; the sheet hands the keys back to the root.
    pub(crate) fn close_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flow.read(cx).is_open() {
            return;
        }
        self.flow.update(cx, |sheet, cx| sheet.close(window, cx));
        cx.notify();
    }

    /// The Flow sheet entity, for the real-view probe: its cursor, its focus
    /// and its open state are the sheet's, never a second copy in the window.
    #[doc(hidden)]
    pub fn flow_sheet_for_probe(&self) -> Entity<crate::ui::flow::FlowSheet> {
        self.flow.clone()
    }

    /// Leaving the page flushes a pending field commit — the page has no
    /// Save, so the debounced write must not be lost to the section switch.
    pub(crate) fn close_settings(&mut self, cx: &mut Context<Self>) {
        if !self.store.read(cx).is_settings_open {
            return;
        }
        if self.settings_commit_seq != self.settings_committed_seq {
            self.commit_settings(cx);
            self.settings_committed_seq = self.settings_commit_seq;
        }
        self.store.update(cx, |s, _| s.is_settings_open = false);
        cx.notify();
    }

    fn render_rail(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (in_settings, in_about, in_flow, ink, attention) = {
            let store = self.store.read(cx);
            (
                store.is_settings_open,
                store.is_about_open,
                self.flow.read(cx).is_open(),
                store.accent.text,
                store.has_attention_needed(),
            )
        };
        shell::rail()
            .debug_selector(|| "app-rail".into())
            .child(
                shell::rail_item_inked(
                    "rail-chats",
                    "icons/icon-chat-outline.svg",
                    "Chats",
                    !in_settings && !in_about,
                    ink,
                )
                .debug_selector(|| "rail-chats".into())
                .relative()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_settings(cx);
                    this.close_about(cx);
                }))
                .when(attention, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top_1p5()
                            .right(px(12.))
                            .size(px(8.))
                            .rounded_full()
                            .bg(theme::CHANGES),
                    )
                }),
            )
            .child(div().flex_1())
            .child(
                shell::rail_item_inked("open-flow", "icons/icon-flow.svg", "Flow", in_flow, ink)
                    .debug_selector(|| "rail-flow".into())
                    .on_click(cx.listener(|this, _, window, cx| this.open_flow(window, cx))),
            )
            .child(
                shell::rail_item_inked(
                    "open-about",
                    "icons/icon-about.svg",
                    "About",
                    in_about,
                    ink,
                )
                .debug_selector(|| "rail-about".into())
                .on_click(cx.listener(|this, _, _, cx| this.open_about(cx))),
            )
            .child(
                shell::rail_item_inked(
                    "open-settings",
                    "icons/icon-cog.svg",
                    "Settings",
                    in_settings,
                    ink,
                )
                .debug_selector(|| "rail-settings".into())
                .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
            .into_any_element()
    }

    /// The silent-agent alert toasts, bottom-right: the kind's glyph and tone,
    /// the chat's name, the one line under it and a close button. Newest last,
    /// so the stack grows up the screen and the newest card sits nearest the
    /// corner.
    ///
    /// The stack always lands; the desktop copy and the chime are what the
    /// settings gate (see [`crate::notices`]). That is why the card carries the
    /// whole message: a person who looks back at the window must be able to
    /// read what the bubble said.
    fn render_toasts(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let notices = self.store.read(cx).notices.list().to_vec();
        if notices.is_empty() {
            return None;
        }
        let fonts = self.store.read(cx).fonts;
        let mut stack = div()
            .id("toast-stack")
            .debug_selector(|| "toast-stack".into())
            .absolute()
            .bottom(px(12.))
            .right(px(12.))
            .flex()
            .flex_col()
            .items_end()
            .gap_2();
        for notice in notices {
            let (glyph, ink) = match notice.kind {
                crate::notices::AlertKind::TurnFinished => {
                    ("icons/icon-circle-check.svg", theme::SUCCESS_BRIGHT)
                }
                crate::notices::AlertKind::NeedsYou => ("icons/icon-warn.svg", theme::WARN),
            };
            let id = notice.id;
            let card = div()
                .id(("toast", id))
                .debug_selector(move || format!("toast-{id}"))
                // the card is a live region: a screen reader must read the
                // text a person who was elsewhere already heard
                .role(Role::Alert)
                .aria_label(SharedString::from(format!(
                    "{}: {} — {}",
                    notice.kind.label(),
                    notice.title,
                    notice.text
                )))
                .occlude()
                .max_w(px(420.))
                .flex()
                .flex_row()
                .items_start()
                .gap_2()
                .rounded_lg()
                .border_1()
                .border_color(theme::hairline())
                .bg(theme::popup())
                .shadow_lg()
                .p_2p5()
                .child(crate::ui::icon(glyph, px(fonts.icon_small), ink))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(fonts.font_label))
                                .text_color(theme::text_muted())
                                .child(SharedString::from(notice.kind.label())),
                        )
                        .child(
                            div()
                                .text_size(px(fonts.font_body))
                                .text_color(theme::text())
                                .child(SharedString::from(notice.title.clone())),
                        )
                        .child(
                            div()
                                .text_size(px(fonts.font_meta))
                                .text_color(theme::text_muted())
                                .child(SharedString::from(notice.text.clone())),
                        ),
                )
                .child(
                    div()
                        .id(("toast-close", id))
                        .debug_selector(move || format!("toast-close-{id}"))
                        .role(Role::Button)
                        .aria_label("Dismiss")
                        .cursor_pointer()
                        .p_0p5()
                        .rounded(px(6.))
                        .hover(|style| style.bg(theme::HOVER))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                // the press is the card's own: it must not reach
                                // the root's "close the running panel" handler
                                cx.stop_propagation();
                                this.store.update(cx, |store, cx| {
                                    if store.notices.dismiss(id) {
                                        cx.notify();
                                    }
                                });
                            }),
                        )
                        .child(crate::ui::icon(
                            "icons/icon-close.svg",
                            px(fonts.icon_nano),
                            theme::text_muted(),
                        )),
                );
            stack = stack.child(warpui_kit_core::motion::enter(("toast-enter", id), card));
        }
        Some(stack.into_any_element())
    }

    /// Decodes the pressed picture into the window's own copy and raises it.
    ///
    /// The tile hands over the bytes, not its decoded image: the tile may close
    /// while the overlay is up, and its cache eviction drops atlas entries.
    fn open_image_preview(
        &mut self,
        name: String,
        png: &[u8],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(image) = warpui_kit_core::decode_png_render(png) else {
            return;
        };
        if let Some(old) = self.image_preview.replace(ImagePreview { name, image }) {
            cx.drop_image(old.image, Some(window));
        }
        window.focus(&self.image_preview_focus, cx);
        cx.notify();
    }

    /// Takes the full view down and hands the keys back to the window root.
    fn close_image_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(preview) = self.image_preview.take() {
            cx.drop_image(preview.image, Some(window));
        }
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    /// The full view itself: the picture fitted to the window over a dimmed
    /// backdrop. A press anywhere, or Escape, closes it; the overlay's own
    /// focus keeps the keys from reaching the composer behind it.
    fn render_image_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let preview = self.image_preview.as_ref()?;
        let viewport = window.viewport_size();
        let margin = shell::scaled(32.);
        let free_w = (viewport.width.as_f32() - margin * 2.).max(1.);
        let free_h = (viewport.height.as_f32() - margin * 2.).max(1.);
        let intrinsic = preview.image.size(0);
        let image_w = u32::from(intrinsic.width).max(1) as f32;
        let image_h = u32::from(intrinsic.height).max(1) as f32;
        let scale = (free_w / image_w).min(free_h / image_h);
        let (width, height) = (image_w * scale, image_h * scale);
        let label = SharedString::from(format!("{} — full size", preview.name));
        Some(
            div()
                .id("image-preview")
                .debug_selector(|| "image-preview".into())
                .track_focus(&self.image_preview_focus)
                .role(Role::Dialog)
                .aria_label(label)
                .absolute()
                .inset_0()
                .occlude()
                .bg(theme::SCRIM)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_image_preview(window, cx);
                }))
                .child(
                    img(preview.image.clone())
                        .w(px(width))
                        .h(px(height))
                        .object_fit(gpui::ObjectFit::Contain),
                )
                .child(
                    warpui_kit_core::controls::icon_button("image-preview-close", "Close image")
                        .debug_selector(|| "image-preview-close".into())
                        .absolute()
                        .top(px(16.))
                        .right(px(16.))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_image_preview(window, cx);
                        }))
                        .child(crate::ui::icon(
                            "icons/icon-close.svg",
                            px(warpui_kit_core::fonts::icon_small()),
                            theme::text(),
                        )),
                )
                .into_any_element(),
        )
    }

    /// The running panel, hanging under the title bar's activity chip: every
    /// live chat, in the order it started, with its workspace. Closed by a
    /// press outside, Escape, a row press, or the last chat settling.
    fn render_running_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.running_open {
            return None;
        }
        let fonts = self.store.read(cx).fonts;
        let rows = self.store.read(cx).panel_rows();
        if rows.is_empty() {
            // the last chat settled while the panel was open: close instead of
            // flashing an empty card
            self.running_open = false;
            return None;
        }
        // the header counts chats, not runs: a chat and its whole tree are one
        // thing to a person watching the title bar
        let count = self.store.read(cx).running_chats();
        let width = 380_f32.min((window.viewport_size().width.as_f32() - 24.).max(160.));
        // The header stays put while the rows scroll: a scroller wrapping the
        // whole card used to carry the title and count off the top of a long
        // fan-out.
        let mut panel = div()
            .id("running-panel")
            .debug_selector(|| "running-panel".into())
            .absolute()
            .top(px(shell::scaled(shell::TITLE_BAR_HEIGHT)))
            .right(px(12.))
            .w(px(width))
            .occlude()
            .rounded_lg()
            .border_1()
            .border_color(theme::hairline())
            .bg(theme::popup())
            .shadow_lg()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .max_h(px(320.))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Running"),
                    )
                    .child(
                        div()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_muted())
                            .child(if count == 1 {
                                "1 chat".to_string()
                            } else {
                                format!("{count} chats")
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(fonts.font_meta))
                    .text_color(theme::text_muted())
                    .child("In the order they started."),
            );
        let mut list = div()
            .id("running-panel-rows")
            .flex()
            .flex_col()
            .gap_1()
            .min_h_0()
            .overflow_y_scroll();
        for (ix, row) in rows.into_iter().enumerate() {
            let key = row.key.clone();
            let open_id = format!("running-open-{key}");
            let store = self.store.clone();
            list = list.child(
                div()
                    .id(("running-row", ix))
                    .debug_selector(move || format!("running-row-{key}"))
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("{}, {}", row.title, row.status)))
                    .cursor_pointer()
                    .flex()
                    .items_start()
                    .gap_2()
                    .min_w_0()
                    // the row is a control-ish fill; 6 is the ladder's radius
                    .rounded(px(6.))
                    .px_1()
                    .py_1()
                    // runs hang under their chat by one step per level, so the
                    // panel and the flyout read the same tree
                    .pl(px((4. + fonts.font_meta * 0.9 * row.depth as f32).min(52.)))
                    .hover(|s| s.bg(theme::HOVER))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let session = row
                            .key
                            .split_once(':')
                            .map(|(_, id)| id.to_string())
                            .unwrap_or_default();
                        // Opening the chat from the panel is the end of the
                        // panel's job: keeping it up covered the chat it just
                        // took you to.
                        this.running_open = false;
                        store.update(cx, |store, cx| store.open_subagent_session(&session, cx));
                        cx.notify();
                    }))
                    .child(
                        div()
                            // the animated element carries its own name, so a
                            // screen reader hears the state without the word
                            // being the only carrier
                            .id(("running-row-spin", ix))
                            .role(gpui::Role::Status)
                            .aria_label(SharedString::from(format!(
                                "{} is {}",
                                row.title, row.status
                            )))
                            .size(px(fonts.icon_tiny))
                            .flex_shrink_0()
                            .child(warpui_kit_core::motion::spinner(
                                SharedString::from(format!("running-row-spin-{open_id}")),
                                "icons/icon-spinner.svg",
                                px(fonts.icon_tiny),
                                theme::BEHIND,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_size(px(fonts.font_meta))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme::text())
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(row.title),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(fonts.font_meta))
                                            .text_color(if row.needs_attention {
                                                theme::WARN
                                            } else {
                                                theme::text_muted()
                                            })
                                            .child(row.status),
                                    ),
                            )
                            .when_some(row.detail, |col, detail| {
                                col.child(
                                    div()
                                        .text_size(px(fonts.font_meta))
                                        .text_color(theme::text_muted())
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(detail),
                                )
                            }),
                    ),
            );
        }
        panel = panel.child(list);
        Some(panel.into_any_element())
    }

    fn render_titlebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        // the family's answer, with one retry while the compositor has not
        // listed the surface yet — see the kit helper
        let zoom_available = shell::zoom_control_in_render(window, &mut self.zoom_retry);
        let (fonts, visible, layout) = {
            let store = self.store.read(cx);
            (store.fonts, store.sidebar_visible, store.chat_layout())
        };
        // the title bar's one-button layout cycle: the icon names the live
        // arrangement, the tooltip names the one the next press picks
        let layout_icon = match layout {
            ChatLayout::Grid => "icons/icon-layout-grid.svg",
            ChatLayout::FocusStrip => "icons/icon-layout-focus.svg",
        };
        let layout_switch = format!(
            "Chat layout: {} — switch to {}",
            layout.label(),
            layout.next().label()
        );
        // gauge color: reconnecting beats unhealthy beats the neutral chrome;
        // healthy and unknown both stay muted, like the plain window glyph
        let gauge_color = {
            let store = self.store.read(cx);
            if store.any_stream_down() {
                // a dead event stream outranks the health answer: the server
                // may still pass its poll while no event can arrive
                theme::DANGER
            } else if store.any_stream_reconnecting() {
                theme::WARN
            } else if store.any_stream_unhealthy() {
                theme::DANGER
            } else {
                theme::text_muted()
            }
        };
        let store_handle = self.store.clone();
        // the layout cycle owns a second handle: the sidebar switch below
        // moves its own into its closure
        let layout_store = store_handle.clone();
        // the chip reads the same job list the running panel draws, so it
        // keeps naming work whose tile was closed
        let activity = self.store.read(cx).activity();
        // The field is one control island inside the bar's drag region: it
        // occludes the bar's press for the Windows hit test, and stops it on
        // Linux so pressing into the text never starts a window move.
        //
        // It is drawn only over a list that is: a rail page or a compact width
        // hides the chat tree, and a search over nothing would be a control
        // that promises a list it cannot narrow. `filter_slot` keeps the bar's
        // middle occupied either way, so hiding it cannot pull the field off
        // the window's centre when it comes back.
        let filter_shown = self.titlebar_filter_shown(window, cx);
        let filter_field = {
            self.ensure_sidebar_filter(window, cx);
            let leaf = self
                .sidebar_filter_leaf
                .clone()
                .expect("the filter leaf was just created");
            // The wrapper is the slot's probe and press-stopping handle; the
            // inner `Input` inside `leaf` owns the `SearchInput` role and its
            // accessible name. Putting the role here too gave a screen reader
            // two stacked SearchInput controls for one text field.
            div()
                .id("sidebar-filter")
                .debug_selector(|| "sidebar-filter".into())
                .occlude()
                .flex_shrink_1()
                .w(px(TITLEBAR_FIELD_WIDTH))
                .min_w(px(TITLEBAR_FIELD_MIN_WIDTH))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(leaf)
        };
        let filter_slot = div()
            .debug_selector(|| "titlebar-filter-slot".into())
            .flex_shrink_1()
            .w(px(TITLEBAR_FIELD_WIDTH))
            .min_w(px(TITLEBAR_FIELD_MIN_WIDTH))
            .when(filter_shown, |slot| slot.child(filter_field));
        // The bar is the window's one drag region, as in the rest of the
        // family. Windows turns its hitbox into HTCAPTION; every control on
        // the bar occludes it and stops the press so it stays clickable.
        // Linux has no such hit test, so a left press only arms the move and
        // the first motion with the button still down starts it — a plain
        // click never drags.
        shell::title_bar()
            .debug_selector(|| "titlebar".into())
            .window_control_area(WindowControlArea::Drag)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    gpui_kit::base::GlobalState::suppress_text_selection(cx);
                    this.titlebar_should_move = true;
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.titlebar_should_move = false),
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, _| {
                    if this.titlebar_should_move {
                        this.titlebar_should_move = false;
                        // a missed mouse-up (the OS move loop swallowed it)
                        // must not turn a later hover into a drag
                        if event.pressed_button == Some(MouseButton::Left) {
                            window.start_window_move();
                        }
                    }
                }),
            )
            .on_mouse_down_out(cx.listener(|this, _, _, _| this.titlebar_should_move = false))
            // the app's own mark, bare in the accent, then the family's
            // two-voice wordmark — both from `AppId::Agent`, so the bar cannot
            // name an app this is not
            .child(
                shell::title_bar_left()
                    .debug_selector(|| "titlebar-left".into())
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(about::glyph(
                                about::AppId::Agent,
                                px(fonts.icon_large),
                                theme::accent_ink(),
                            ))
                            .child(shell::wordmark(about::AppId::Agent)),
                    )
                    .child(shell::bar_separator())
                    // the family: the shared titlebar row, right after the
                    // app's own mark and name
                    .child(shell::family_links(
                        about::AppId::Agent,
                        self.store.read(cx).tool_tips_visible,
                    )),
            )
            // The search sits between the brand column and the controls, on
            // the window's centre line: two flexible columns either side of it
            // split the free space evenly, which is the only arrangement where
            // a fixed-width field also lands on the centre. It is the list's
            // filter, not a second search — one field, one behaviour, and the
            // list it narrows is right under it.
            .child(filter_slot)
            // the right column mirrors the left one: flexible, and justified
            // to the window's edge, so the field between them is centred and
            // the window cluster still meets that edge
            .child(
                div()
                    .debug_selector(|| "titlebar-right".into())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .when_some(activity, |d, label| {
                        d.child(tip(
                            div()
                                .id("activity-chip")
                                .debug_selector(|| "activity-chip".into())
                                .a11y_button(format!("{label} — show every running chat"))
                                // the bar is one drag region: a control on it
                                // occludes the Windows HTCAPTION hitbox, or a
                                // press on the chip would move the window
                                // instead of opening the panel
                                .occlude()
                                .cursor_pointer()
                                .flex_shrink_0()
                                .h(px(28.))
                                .px_2p5()
                                .rounded_full()
                                .bg(theme::panel())
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .text_size(px(fonts.font_meta))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme::BEHIND)
                                .whitespace_nowrap()
                                .hover(|s| s.bg(theme::raised()))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if !this.running_open {
                                        this.store.update(cx, |s, _| s.claim_overlay_epoch());
                                        for view in this.tile_views.values() {
                                            view.update(cx, |tile, cx| {
                                                tile.dismiss_overlays(cx);
                                            });
                                        }
                                    }
                                    this.running_open = !this.running_open;
                                    cx.notify();
                                }))
                                .child(warpui_kit_core::motion::spinner(
                                    "activity-spinner",
                                    "icons/icon-spinner.svg",
                                    px(fonts.icon_tiny),
                                    theme::BEHIND,
                                ))
                                .child(label.clone()),
                            format!("{label} — show every running chat"),
                        ))
                    })
                    // The stage's arrangement, beside the list's own switch:
                    // one press moves between the layouts the Settings page
                    // names, without opening that page.
                    .child(tip(
                        div()
                            .id("cycle-chat-layout")
                            .debug_selector(|| "cycle-chat-layout".into())
                            .role(Role::Button)
                            .aria_label(layout_switch.clone())
                            // a control island in the bar's drag region
                            .occlude()
                            .cursor_pointer()
                            .w(px(36.))
                            .h(px(shell::scaled(shell::TITLE_BAR_HEIGHT)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme::raised()))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                layout_store.update(cx, |s, cx| s.cycle_chat_layout(cx));
                            })
                            .child(crate::ui::icon(
                                layout_icon,
                                px(fonts.icon_medium),
                                theme::text_muted(),
                            )),
                        layout_switch,
                    ))
                    .child(
                        tip(
                            div()
                                .id("toggle-sidebar")
                                .debug_selector(|| "toggle-sidebar".into())
                                .role(Role::Button)
                                .aria_label(if visible {
                                    "Hide sidebar"
                                } else {
                                    "Show sidebar"
                                })
                                // a control island in the bar's drag region
                                .occlude()
                                .cursor_pointer()
                                .w(px(36.))
                                .h(px(shell::scaled(shell::TITLE_BAR_HEIGHT)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme::raised()))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    store_handle.update(cx, |s, cx| {
                                        s.set_sidebar_visible(!s.sidebar_visible, cx)
                                    });
                                }),
                            if visible {
                                "Hide sidebar"
                            } else {
                                "Show sidebar"
                            },
                        )
                        .child(if visible {
                            crate::ui::icon(
                                "icons/icon-panel-left-on.svg",
                                px(fonts.icon_medium),
                                theme::text_muted(),
                            )
                        } else {
                            crate::ui::icon(
                                "icons/icon-panel-left-off.svg",
                                px(fonts.icon_medium),
                                theme::text_muted(),
                            )
                        }),
                    )
                    .child(shell::bar_separator())
                    // The window controls go through the kit helpers: Agent was
                    // the last app copying their 36px geometry line by line, so
                    // its cluster could drift from the other four without
                    // anything noticing. The gauge colour still rides in as the
                    // zoom glyph's stroke — that is the one thing here the kit
                    // does not own.
                    .child(
                        shell::window_cluster()
                            .when(shell::minimize_control_visible(), |row| {
                                row.child(shell::window_button(
                                    "minimize-window",
                                    "Minimize",
                                    true,
                                    crate::ui::icon(
                                        "icons/icon-dash.svg",
                                        px(fonts.icon_medium),
                                        theme::text_muted(),
                                    )
                                    .into_any_element(),
                                    |_, window, _| window.minimize_window(),
                                ))
                            })
                            .when(zoom_available, |row| {
                                row.child(shell::window_button(
                                    "zoom",
                                    "Zoom · server health",
                                    true,
                                    // the family's window-state glyph; its
                                    // stroke doubles as the server-health gauge:
                                    // amber reconnecting, salmon unhealthy,
                                    // neutral otherwise
                                    shell::zoom_glyph(
                                        shell::is_window_maximized(window, cx),
                                        gauge_color,
                                    ),
                                    cx.listener(|_, _, window, cx| {
                                        window.zoom_window();
                                        // the compositor toggles asynchronously
                                        // — nudge a re-render so the
                                        // maximize/restore glyph keeps up
                                        cx.notify();
                                    }),
                                ))
                            })
                            .child(shell::window_close_button(
                                "close-window",
                                true,
                                crate::ui::icon(
                                    "icons/icon-close.svg",
                                    px(fonts.icon_medium),
                                    theme::text_muted(),
                                )
                                .into_any_element(),
                                |_, window, _| window.remove_window(),
                            )),
                    ),
            )
            .into_any_element()
    }

    /// The sidebar's focus handle, for the real-view probe.
    #[doc(hidden)]
    pub fn sidebar_focus_handle(&self) -> FocusHandle {
        self.sidebar_focus.clone()
    }

    /// Whether the keyboard sheet is up, for the real-view probe.
    #[doc(hidden)]
    pub fn shortcuts_open_for_probe(&self) -> bool {
        self.shortcuts_open
    }

    /// The sheet card's focus handle: the probe proves the card holds the
    /// keys while the lists underneath do not.
    #[doc(hidden)]
    pub fn shortcuts_focus_handle(&self) -> FocusHandle {
        self.shortcuts_focus.clone()
    }

    /// The window root's focus handle: every close path returns the keys to
    /// it.
    #[doc(hidden)]
    pub fn root_focus_handle(&self) -> FocusHandle {
        self.root_focus.clone()
    }

    /// `workspace:<path>` or `chat:<id>`: the private cursor enum stays
    /// private while a probe can still assert where the keyboard is.
    #[doc(hidden)]
    pub fn sidebar_cursor_for_probe(&self) -> Option<String> {
        self.sidebar_cursor.as_ref().map(|cursor| match cursor {
            SidebarCursor::Workspace(path) => format!("workspace:{path}"),
            SidebarCursor::Chat(id) => format!("chat:{id}"),
        })
    }

    /// The sidebar rows in render order — `workspace:<path>`,
    /// `worktree:<path>`, `chat:<id>` — so a probe can assert the nesting
    /// without reaching into the private row enum.
    #[doc(hidden)]
    pub fn sidebar_rows_for_probe(&self, cx: &App) -> Vec<String> {
        self.sidebar_rows(&self.sidebar_filter, self.sidebar_scope, cx)
            .iter()
            .map(|row| match row {
                SidebarRow::Workspace(ws) => format!("workspace:{}", ws.folder_path()),
                SidebarRow::WorktreeHeader { folder, .. } => format!("worktree:{folder}"),
                SidebarRow::Chat(chat) => format!("chat:{}", chat.id),
                SidebarRow::Placeholder(text) => format!("hint:{text}"),
                SidebarRow::SectionLabel(text) => format!("section:{text}"),
            })
            .collect()
    }

    /// The filter text the sidebar holds, so a probe proves the field's own
    /// string moved and not only the rows.
    #[doc(hidden)]
    pub fn sidebar_filter_for_probe(&self) -> String {
        self.sidebar_filter.clone()
    }

    /// The strip under the title bar, so a probe proves a note the store could
    /// not place in a tile reached the window and can be dismissed there.
    #[doc(hidden)]
    pub fn window_banner_for_probe(&self) -> Option<(String, bool)> {
        self.banner.clone()
    }

    /// Dismisses the strip the way its own button does.
    #[doc(hidden)]
    pub fn dismiss_window_banner_for_probe(&mut self, cx: &mut Context<Self>) {
        self.banner = None;
        cx.notify();
    }

    /// The sentence the empty state draws for a person who has no open chat,
    /// or `None` when the state draws no sentence at all.
    ///
    /// It recomputes the render branch's own predicate (`has_tiles`,
    /// `has_no_workspace`) through the frame's own chooser, so a probe can only
    /// see this answer when the drawn frame and the accessor agree. There is no
    /// control to report: the window starts a workspace's server itself — on
    /// the +, on the folder row, and behind the restore banner — so the empty
    /// state names one of those clicks instead of asking for a separate
    /// "start the server" step.
    #[doc(hidden)]
    pub fn empty_state_hint_for_probe(&self, cx: &App) -> Option<String> {
        let store = self.store.read(cx);
        if store.has_tiles() {
            return None;
        }
        // the frame's own chooser, not a copy of its strings
        empty_state_hint(store.has_no_workspace()).map(str::to_string)
    }

    /// The scope chip the list is on, by its key, so a probe can read a scoped
    /// list without reaching into the private scope enum.
    #[doc(hidden)]
    pub fn sidebar_scope_for_probe(&self) -> &'static str {
        self.sidebar_scope.key()
    }

    /// Clicks the scope chip with this key, the way a person does, so a probe
    /// proves a scoped list through the real control.
    #[doc(hidden)]
    pub fn click_sidebar_scope_for_probe(&mut self, key: &str, cx: &mut Context<Self>) {
        self.sidebar_scope = match key {
            "needs-you" => SidebarScope::NeedsYou,
            "favorites" => SidebarScope::Favorites,
            "running" => SidebarScope::Running,
            _ => SidebarScope::All,
        };
        cx.notify();
    }

    /// Sets the sidebar filter text and returns the rows it leaves, so a probe
    /// proves the filter against the real window instead of its own copy of
    /// the rule. The field's own `Change` event fills the same string.
    #[doc(hidden)]
    pub fn set_sidebar_filter_for_probe(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        self.sidebar_filter = text.to_string();
        cx.notify();
        self.sidebar_rows_for_probe(cx)
    }

    /// Whether the row for `id` draws its title at the selected weight under
    /// the current filter, from the same rule the row's render reads.
    #[doc(hidden)]
    pub fn sidebar_title_is_bold_for_probe(&self, id: &str, cx: &App) -> bool {
        self.store
            .read(cx)
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.chats.iter())
            .find(|chat| chat.id == id)
            .is_some_and(|chat| {
                chat.is_selected || emphasize_title(chat, &self.sidebar_filter.to_lowercase())
            })
    }

    /// The sidebar filter's focus handle, so the probe can prove the list
    /// cursor stays put while a field owns the keys.
    #[doc(hidden)]
    pub fn sidebar_filter_focus_for_probe(&self, cx: &App) -> Option<FocusHandle> {
        self.sidebar_filter_leaf.as_ref().map(|leaf| {
            let leaf = leaf.read(cx);
            leaf.state.read(cx).focus_handle(cx)
        })
    }

    /// One settings field's focus handle and current text: the probe types
    /// into the page's real input and reads what the commit path saves.
    #[doc(hidden)]
    pub fn settings_field_for_probe(&self, key: &str, cx: &App) -> Option<(FocusHandle, String)> {
        self.settings_fields
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, field)| {
                let field = field.read(cx);
                (field.focus_handle(cx), field.value().to_string())
            })
    }

    /// Whether the bar's own press handler armed a window move. The platform's
    /// `HTCAPTION` answer is Windows-only and unreachable from a headless
    /// probe, so this reads the app's half of the contract: a press on the bar
    /// arms, and only a control island inside it stops the press first.
    #[doc(hidden)]
    pub fn titlebar_should_move_for_probe(&self) -> bool {
        self.titlebar_should_move
    }

    /// Builds the sidebar filter's `InputState` and leaf on first use.
    ///
    /// `InputState` needs a `Window`, so the field is created from the first
    /// frame that draws the title bar; after that the state outlives every
    /// repaint and the leaf is only the renderer. Keystrokes repaint the leaf
    /// alone, and a `Change` event copies the text out and nudges the window
    /// to refilter the list — that is why the field is a leaf and not part of
    /// this view's own render.
    fn ensure_sidebar_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_filter_leaf.is_some() {
            return;
        }
        let state =
            cx.new(|cx| InputState::new(window, cx).placeholder(SIDEBAR_FILTER_PLACEHOLDER));
        cx.subscribe(&state, |this: &mut Self, field, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.sidebar_filter = field.read(cx).value().to_string();
                cx.notify();
            }
        })
        .detach();
        self.sidebar_filter_leaf = Some(cx.new(|_| InputLeaf {
            state,
            // the prototype's filter is prose with a search icon, not a
            // mono value field
            mono: false,
            icon: Some("icons/icon-search.svg"),
            titlebar: true,
        }));
    }

    /// Focuses the sidebar filter the way its `Ctrl K` chord does: the caret
    /// goes in and the previous term is selected, so typing replaces it
    /// instead of appending to it.
    fn focus_sidebar_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(leaf) = self.sidebar_filter_leaf.clone() else {
            return;
        };
        let state = leaf.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });
    }

    /// Whether the title bar draws the list's search: only over a list that is
    /// actually drawn. The filter narrows the chat tree, so a rail page or a
    /// compact width that hides that tree must not leave a field over nothing
    /// — and a hidden sidebar hides the search with the list it belongs to.
    fn titlebar_filter_shown(&self, window: &Window, cx: &App) -> bool {
        let store = self.store.read(cx);
        store.sidebar_visible
            && !store.is_settings_open
            && !store.is_about_open
            && !self.grid_takes_the_list(window, cx)
    }

    /// The live tile view for a chat key, for real-view probes.
    #[doc(hidden)]
    pub fn tile_view_for_probe(&self, key: &str) -> Option<Entity<TileView>> {
        self.tile_views.get(key).cloned()
    }

    /// The stage's arrangement as the live window draws it. The settings own
    /// the value; this reads it back the same way `render_main` does, so a
    /// probe drives the switch instead of asserting a copy.
    #[doc(hidden)]
    pub fn chat_layout_for_probe(&self, cx: &App) -> ChatLayout {
        self.store.read(cx).chat_layout()
    }

    /// Switches the stage's arrangement through the settings path a pick takes.
    #[doc(hidden)]
    pub fn set_chat_layout_for_probe(&mut self, layout: ChatLayout, cx: &mut Context<Self>) {
        self.store
            .update(cx, |store, cx| store.set_chat_layout(layout, cx));
        cx.notify();
    }

    /// Opens the running panel, for a probe that reads its rows.
    #[doc(hidden)]
    pub fn open_running_for_probe(&mut self) {
        self.running_open = true;
    }

    /// The running panel's rows as `(title, depth, status)`, so a probe can
    /// assert the tree without reaching into the drawn elements.
    #[doc(hidden)]
    pub fn running_rows_for_probe(&self, cx: &App) -> Vec<(String, usize, String)> {
        self.store
            .read(cx)
            .panel_rows()
            .into_iter()
            .map(|row| (row.title, row.depth, row.status))
            .collect()
    }

    /// The first visible chat's flyout rows as `(title, depth, status)`.
    #[doc(hidden)]
    pub fn flyout_agent_rows_for_probe(&self, cx: &App) -> Vec<(String, usize, String)> {
        let store = self.store.read(cx);
        let Some(tile) = store.open_tiles.iter().find(|tile| !tile.background) else {
            return Vec::new();
        };
        tile.tile_agents
            .iter()
            .map(|row| (row.title.clone(), row.depth, row.status_word().to_string()))
            .collect()
    }

    /// Opens the focused tile's `Tasks & agents` flyout.
    #[doc(hidden)]
    pub fn open_flyout_for_probe(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.store.read(cx).focused_tile_key() else {
            return;
        };
        if let Some(tile) = self.tile_view_for_probe(&key) {
            tile.update(cx, |tile, cx| {
                tile.set_flyout_open_for_probe(true);
                cx.notify();
            });
        }
    }

    /// The title bar's chip text, from the same list the panel draws.
    #[doc(hidden)]
    pub fn activity_for_probe(&self, cx: &App) -> Option<String> {
        self.store.read(cx).activity()
    }

    /// The sidebar's row keys, dispatched by the focused list only. The
    /// cursor is separate from the open chat: `Enter` activates the row, an
    /// arrow only moves the keyboard's place.
    fn handle_sidebar_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // The sidebar is the row's start: `←`/Shift+Tab go nowhere, while
        // `→`/Tab hand the keys to the first drawn tile's transcript.
        if let Some(dir) = pane_nav::direction(event)
            && self
                .pane_nav
                .move_from(&self.sidebar_focus, dir, window, cx)
        {
            return true;
        }
        if event.keystroke.modifiers.modified() {
            return false;
        }
        let Some(key) = list_nav::list_key(event) else {
            return false;
        };
        let rows = self.sidebar_rows(&self.sidebar_filter, self.sidebar_scope, cx);
        let entries: Vec<(SidebarCursor, usize)> = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                SidebarRow::Workspace(workspace) => Some((
                    SidebarCursor::Workspace(workspace.folder_path().to_string()),
                    index,
                )),
                SidebarRow::Chat(chat) => Some((SidebarCursor::Chat(chat.id.clone()), index)),
                SidebarRow::WorktreeHeader { .. }
                | SidebarRow::Placeholder(_)
                | SidebarRow::SectionLabel(_) => None,
            })
            .collect();
        match key {
            list_nav::ListKey::Up
            | list_nav::ListKey::Down
            | list_nav::ListKey::Home
            | list_nav::ListKey::End
            | list_nav::ListKey::PageUp
            | list_nav::ListKey::PageDown => {
                let current = self
                    .sidebar_cursor
                    .as_ref()
                    .and_then(|cursor| entries.iter().position(|(entry, _)| entry == cursor));
                let Some(next) =
                    list_nav::step(current, entries.len(), key, list_nav::DEFAULT_PAGE)
                else {
                    return true;
                };
                let (cursor, row) = entries[next].clone();
                self.sidebar_cursor = Some(cursor);
                self.sidebar_scroll
                    .scroll_to_item(row, ScrollStrategy::Nearest);
                cx.notify();
                true
            }
            list_nav::ListKey::Enter => {
                let Some(cursor) = self.sidebar_cursor.clone() else {
                    return false;
                };
                self.activate_sidebar_cursor(cursor, cx);
                true
            }
            list_nav::ListKey::Left | list_nav::ListKey::Right | list_nav::ListKey::Menu => false,
        }
    }

    /// Runs the cursor row's click: a chat opens, a folder selects and folds
    /// the way its row does.
    fn activate_sidebar_cursor(&mut self, cursor: SidebarCursor, cx: &mut Context<Self>) {
        match cursor {
            SidebarCursor::Chat(id) => {
                self.store
                    .update(cx, |store, cx| store.select_session(&id, cx));
            }
            SidebarCursor::Workspace(path) => {
                self.store.update(cx, |store, cx| {
                    store.select_workspace(&path, cx);
                    let expanding = store
                        .workspaces
                        .iter_mut()
                        .find(|workspace| workspace.folder_path() == path)
                        .map(|workspace| {
                            let expanding = !workspace.is_expanded();
                            workspace.set_expanded(expanding);
                            expanding
                        })
                        .unwrap_or(false);
                    if expanding {
                        store.connect_expanded_workspace(&path, cx);
                    }
                    store.save_state();
                    cx.notify();
                });
            }
        }
    }

    // ---- sidebar ---------------------------------------------------------------

    fn render_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        // The sidebar is the frame's first pane when it is drawn; a hidden
        // list registers nothing and stops being a stop on the next frame.
        self.pane_nav.register(&self.sidebar_focus);
        let (fonts, width) = {
            let store = self.store.read(cx);
            (store.fonts, store.sidebar_shown_width)
        };
        // The field itself lives on the title bar (see `render_titlebar`); the
        // list only reads the text it wrote.
        self.ensure_sidebar_filter(window, cx);
        let filter = self.sidebar_filter.to_lowercase();

        // The sidebar flattened to its rows and virtualized: a workspace can
        // hold hundreds of chats and every row here is one fixed line, so the
        // old loop built the whole tree — each row's listeners, icons and
        // menus — on every repaint. `uniform_list` builds a screenful.
        let rows = Rc::new(self.sidebar_rows(&filter, self.sidebar_scope, cx));

        let (need, running, open) = {
            let store = self.store.read(cx);
            (
                store.tiles_waiting(),
                store.running_chats(),
                store.open_tiles.iter().filter(|t| !t.background).count(),
            )
        };
        let mut summary = div()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(fonts.font_meta))
            .text_color(theme::text_dim());
        for (index, word) in summary_words(need, running, open).into_iter().enumerate() {
            if index > 0 {
                summary = summary.child("·");
            }
            // Only the attention count leads in the warning colour: it is the
            // one a person has to act on.
            summary = summary.child(if index == 0 && need > 0 {
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::CHANGES)
                    .child(word)
            } else {
                div().child(word)
            });
        }

        let scope_counts = sidebar_scope_counts(self.store.read(cx));
        let scope_strip = self.render_scope_strip(&fonts, scope_counts, cx);

        shell::list_pane(width)
            .debug_selector(|| "agent-list".into())
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .px_4()
                    .pt_3p5()
                    .pb_3()
                    .border_b_1()
                    .border_color(theme::hairline())
                    .child(
                        // no pane title and no add button up here: the list's
                        // own "Tasks" and "Workspaces" labels name the groups,
                        // and add-folder lives on the Workspaces label row
                        summary,
                    )
                    // the design's repo filter strip, here over the chat tree:
                    // one trough, a chip and count per scope
                    .child(scope_strip),
            )
            .child({
                // the row list is never empty: Tasks always leads, and an
                // empty Workspaces section shows the hint under its label
                let list = uniform_list(
                    SharedString::from("sidebar-rows"),
                    rows.len(),
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                        range
                            .map(|ix| this.render_sidebar_row(&rows[ix], window, cx))
                            .collect()
                    }),
                )
                .track_scroll(&self.sidebar_scroll)
                .id("sidebar-list")
                .flex_1()
                .min_h_0()
                .pt_1()
                .pb_3()
                .w_full()
                .into_any_element();
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .track_focus(&self.sidebar_focus)
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if this.handle_sidebar_key(event, window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if !this.sidebar_focus.is_focused(window) {
                                window.focus(&this.sidebar_focus, cx);
                            }
                        }),
                    )
                    .child(list)
                    .into_any_element()
            })
            .into_any_element()
    }

    /// The scope chips under the filter field: one trough, a chip and its
    /// count per scope, the active one lifted onto `raised` with its count in
    /// the accent — the design's repo filter strip.
    fn render_scope_strip(
        &self,
        fonts: &theme::FontTokens,
        counts: [(SidebarScope, usize); 4],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut trough = div()
            .id("sidebar-scopes")
            .debug_selector(|| "sidebar-scopes".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(8.))
            .bg(theme::well());
        for (scope, count) in counts {
            let active = self.sidebar_scope == scope;
            let selector = format!("sidebar-scope-{}", scope.key());
            trough = trough.child(
                div()
                    .id(gpui::ElementId::Name(selector.clone().into()))
                    .debug_selector({
                        let selector = selector.clone();
                        move || selector.clone()
                    })
                    .a11y_toggle(format!("{} ({count})", scope.label()), active)
                    .cursor_pointer()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(fonts.font_row_meta))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .when(active, |d| d.bg(theme::raised()).text_color(theme::text()))
                    .when(!active, |d| {
                        d.text_color(theme::text_dim())
                            .hover(|s| s.text_color(theme::text()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.sidebar_scope != scope {
                            this.sidebar_scope = scope;
                            cx.notify();
                        }
                    }))
                    .child(scope.label())
                    .child(
                        div()
                            .text_size(px(fonts.font_micro))
                            .text_color(if active {
                                theme::accent_ink()
                            } else {
                                theme::text_muted()
                            })
                            .child(count.to_string()),
                    ),
            );
        }
        trough.into_any_element()
    }

    /// The sidebar as one flat row list: Tasks on its own, the Workspaces
    /// label (with the add-folder button), then a workspace, the hint under
    /// an empty one, and its chats. Flattening keeps the virtualized list
    /// indexable while the filter still hides whole workspaces and a scope
    /// keeps only the rows it matches.
    ///
    /// The filter reads the workspace **name** and its **chats' titles**: a
    /// title match keeps the workspace in the list even when the name says
    /// nothing about it. In the All scope that workspace reads open and carries
    /// only its matching chats, so a match can never hide behind a folded
    /// folder; a name match keeps the folder's normal rows and its own folded
    /// state. A scoped list still narrows by `chat_in_scope` first, and the
    /// title match only narrows further.
    fn sidebar_rows(&self, filter: &str, scope: SidebarScope, cx: &App) -> Vec<SidebarRow> {
        // every path (a keystroke, the keyboard's rows, a probe) reads the same
        // case-insensitive match, so the fold happens here and not per caller
        let lowered = filter.to_lowercase();
        let filter = lowered.as_str();
        let store = self.store.read(cx);
        let mut rows = Vec::new();
        let mut section: Vec<SectionWorkspace> = Vec::new();
        // a chat title or a workspace name matched inside the scope: when no
        // workspace row ends up drawn the hint has to name the chats, not the
        // workspaces
        let mut any_match = false;
        for ws in &store.workspaces {
            // a worktree's chats render under its repository, never as a row
            // of their own
            if store.is_worktree_workspace(ws.folder_path()) {
                continue;
            }
            // the name match is the workspace's own; the title match only ever
            // keeps chats its scope already keeps, so a scoped list never grows
            // a row for a chat that scope excludes
            let name_matches = filter.is_empty() || ws.name.to_lowercase().contains(filter);
            let groups = Self::worktree_groups(ws, store, scope, filter);
            let matched: Vec<crate::store::SessionItem> = ws
                .chats
                .iter()
                .filter(|chat| {
                    scope == SidebarScope::All
                        || chat_in_scope(chat, scope, store.session_waiting(&chat.id))
                })
                .filter(|chat| name_matches || title_matches(chat, filter))
                .cloned()
                .collect();
            let tree_match = groups.iter().any(|(_, chats)| !chats.is_empty());
            any_match |= name_matches || !matched.is_empty() || tree_match;
            if scope == SidebarScope::All {
                if ws.is_general() {
                    // a title-only match on Tasks reads open with its matches,
                    // the same way a folder does
                    if name_matches {
                        Self::push_workspace_rows(&mut rows, ws, store, filter);
                    } else {
                        Self::push_scoped_workspace(&mut rows, ws, &matched, &groups);
                    }
                } else if name_matches || !matched.is_empty() || tree_match {
                    // a title match opens the folder; a match that only the
                    // name made keeps the folder's own folded state
                    section.push(SectionWorkspace {
                        ws,
                        matched: if name_matches { Vec::new() } else { matched },
                        groups,
                        bypass_collapsed: !name_matches,
                    });
                }
                continue;
            }
            // a worktree's matches keep the repository's row in view; a title
            // match with nothing left in the scope does not, or a scoped list
            // would grow an empty row for every workspace whose name said
            // nothing
            let in_scope =
                matched.len() + groups.iter().map(|(_, chats)| chats.len()).sum::<usize>();
            if !workspace_in_scope(ws, scope, in_scope) || (!name_matches && in_scope == 0) {
                continue;
            }
            if ws.is_general() {
                Self::push_scoped_workspace(&mut rows, ws, &matched, &groups);
            } else {
                section.push(SectionWorkspace {
                    ws,
                    matched,
                    groups,
                    bypass_collapsed: false,
                });
            }
        }
        let tasks_shown = !rows.is_empty();
        // the label always leads the section: its + is the only add-folder
        // affordance now, so a fresh install (no folder workspaces yet)
        // still shows it, with the hint under it
        rows.push(SidebarRow::SectionLabel("Workspaces"));
        for row in &section {
            if scope == SidebarScope::All {
                Self::push_section_workspace(&mut rows, row, store, filter);
            } else {
                Self::push_scoped_workspace(&mut rows, row.ws, &row.matched, &row.groups);
            }
        }
        // One hint under the label. A workspace (or a checkout) matched but no
        // chat row the scope keeps ended up drawn — a folder whose own name
        // matched while it is folded, say — so the hint names the chats and a
        // person knows which half of the query came up dry. A filter that
        // matched nothing keeps the hint the list already had.
        let chats_shown = rows.iter().any(|row| matches!(row, SidebarRow::Chat(_)));
        let hint = if !filter.is_empty() && any_match && !chats_shown {
            Some("No matching chats")
        } else if section.is_empty() {
            Some(if filter.is_empty() {
                if scope == SidebarScope::All {
                    "No workspaces yet"
                } else {
                    scope.empty_hint()
                }
            } else if scope != SidebarScope::All {
                if tasks_shown {
                    "No matching workspaces"
                } else {
                    scope.empty_hint()
                }
            } else {
                "No matching workspace"
            })
        } else {
            None
        };
        if let Some(hint) = hint {
            rows.push(SidebarRow::Placeholder(hint));
        }
        rows
    }

    /// A repository's worktree groups: the branch header over that checkout's
    /// chats, filtered to the scope's matches and, while the filter is typing,
    /// to the titles it matches.
    fn worktree_groups(
        ws: &crate::store::WorkspaceItem,
        store: &Store,
        scope: SidebarScope,
        filter: &str,
    ) -> Vec<(crate::store::WorktreeEntry, Vec<crate::store::SessionItem>)> {
        let mut groups = Vec::new();
        for entry in store.worktrees_of(ws.folder_path()) {
            let chats: Vec<crate::store::SessionItem> = store
                .workspaces
                .iter()
                .find(|workspace| workspace.folder_path() == entry.folder)
                .map(|workspace| {
                    workspace
                        .chats
                        .iter()
                        .filter(|chat| {
                            scope == SidebarScope::All
                                || chat_in_scope(chat, scope, store.session_waiting(&chat.id))
                        })
                        .filter(|chat| filter.is_empty() || title_matches(chat, filter))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            // a scoped list keeps only the groups that matched; All keeps a
            // header even for a checkout nobody has a chat in yet
            if scope != SidebarScope::All && chats.is_empty() {
                continue;
            }
            groups.push((entry, chats));
        }
        groups
    }

    /// A workspace row, the hint under an empty one, then its chats, then its
    /// worktrees' groups: the folder's normal rows, its own folded state still
    /// deciding, never narrowed to the chats that matched. Only `visible_chats`
    /// changes while a filter is typing — the cap lifts, so no match is out of
    /// reach.
    fn push_workspace_rows(
        rows: &mut Vec<SidebarRow>,
        ws: &crate::store::WorkspaceItem,
        store: &Store,
        filter: &str,
    ) {
        rows.push(SidebarRow::Workspace(ws.clone()));
        if !ws.is_expanded() {
            return;
        }
        if ws.show_empty_hint() {
            rows.push(SidebarRow::Placeholder("No chats yet"));
        }
        let limit = store.settings.sidebar_chats_per_workspace.max(1) as usize;
        for chat in visible_chats(&ws.chats, limit, filter) {
            rows.push(SidebarRow::Chat(chat.clone()));
        }
        for (entry, chats) in Self::worktree_groups(ws, store, SidebarScope::All, "") {
            rows.push(SidebarRow::WorktreeHeader {
                folder: entry.folder,
                branch: entry.branch,
            });
            for chat in visible_chats(&chats, limit, filter) {
                rows.push(SidebarRow::Chat(chat.clone()));
            }
        }
    }

    /// The `All` scope's section row. A title-only match reads open and carries
    /// exactly the chats that matched (uncapped, so a match older than the limit
    /// still draws) — a match must never hide behind a closed folder. A name
    /// match keeps the folder's own rows and folded state; only the cap lifts
    /// while a filter is typing.
    fn push_section_workspace(
        rows: &mut Vec<SidebarRow>,
        row: &SectionWorkspace,
        store: &Store,
        filter: &str,
    ) {
        if row.bypass_collapsed {
            Self::push_scoped_workspace(rows, row.ws, &row.matched, &row.groups);
        } else {
            Self::push_workspace_rows(rows, row.ws, store, filter);
        }
    }

    /// A workspace row in a scoped list. It reads open and carries only the
    /// matching chats — the filter brought them into view even when the
    /// folder itself is folded — and its count is the matches, not the
    /// folder's total.
    fn push_scoped_workspace(
        rows: &mut Vec<SidebarRow>,
        ws: &crate::store::WorkspaceItem,
        matched: &[crate::store::SessionItem],
        groups: &[(crate::store::WorktreeEntry, Vec<crate::store::SessionItem>)],
    ) {
        let mut row = ws.clone();
        row.state.collapsed = false;
        row.chats = matched.to_vec();
        rows.push(SidebarRow::Workspace(row));
        for chat in matched {
            rows.push(SidebarRow::Chat(chat.clone()));
        }
        for (entry, chats) in groups {
            rows.push(SidebarRow::WorktreeHeader {
                folder: entry.folder.clone(),
                branch: entry.branch.clone(),
            });
            for chat in chats {
                rows.push(SidebarRow::Chat(chat.clone()));
            }
        }
    }

    /// One sidebar row, at the virtualized list's fixed pitch.
    fn render_sidebar_row(
        &mut self,
        row: &SidebarRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match row {
            SidebarRow::Workspace(ws) => self.render_workspace_row(ws, cx),
            SidebarRow::Chat(chat) => self.render_session_row(chat, window, cx),
            SidebarRow::WorktreeHeader { folder, branch } => {
                self.render_worktree_header(folder, branch, cx)
            }
            SidebarRow::Placeholder(text) => {
                let fonts = self.store.read(cx).fonts;
                div()
                    .flex_shrink_0()
                    .h(px(SIDEBAR_ROW_HEIGHT))
                    .pl(px(40.))
                    .flex()
                    .items_center()
                    .text_size(px(fonts.font_meta))
                    .italic()
                    .text_color(theme::text_muted())
                    .child(*text)
                    .into_any_element()
            }
            SidebarRow::SectionLabel(text) => {
                let fonts = self.store.read(cx).fonts;
                div()
                    .flex_shrink_0()
                    .w_full()
                    .h(px(SIDEBAR_ROW_HEIGHT))
                    .pl_4()
                    .pr_2()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(fonts.font_meta))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text_dim())
                            .child(*text),
                    )
                    // the add-folder button lives here, on the section it adds to
                    .child(
                        tip(
                            div()
                                .id("add-workspace")
                                .debug_selector(|| "add-workspace".into())
                                .role(Role::Button)
                                .aria_label("Add a workspace folder")
                                .cursor_pointer()
                                .size(px(24.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme::raised()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pick_folder(cx);
                                })),
                            "Add a workspace folder",
                        )
                        // a folder-plus, not the bare plus: "+" is the app's
                        // *new chat* (the Tasks, folder and worktree buttons
                        // all say it), and this one adds a folder
                        .child(crate::ui::icon(
                            "icons/icon-folder-plus.svg",
                            px(fonts.icon_small),
                            theme::text_dim(),
                        )),
                    )
                    .into_any_element()
            }
        }
    }

    /// A linked worktree's header under its repository: the branch over that
    /// checkout's chats, with the new-chat button a folder row carries.
    fn render_worktree_header(
        &mut self,
        folder: &str,
        branch: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = self.store.read(cx).fonts;
        let store = self.store.clone();
        let folder_for_new = folder.to_string();
        div()
            .debug_selector(|| "worktree-header".into())
            .flex_shrink_0()
            // the row owns the full list width so the branch's new-chat `+`
            // lands in the same right-hand column as the folder and section
            // buttons instead of hugging the branch name
            .w_full()
            .h(px(SIDEBAR_ROW_HEIGHT))
            // the same left rhythm as the chat rows under it: the branch
            // glyph takes the gutter column and the name starts where their
            // titles do
            .pl(px(24.))
            .pr_2()
            .flex()
            .items_center()
            .gap_1p5()
            .text_size(px(fonts.font_meta))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme::text_dim())
            .child(crate::ui::icon(
                "icons/icon-branch.svg",
                px(fonts.icon_tiny),
                theme::BRANCH,
            ))
            .child(
                div()
                    .debug_selector(|| "worktree-branch-name".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(branch.to_string())),
            )
            .child(
                tip(
                    div()
                        .id(gpui::ElementId::NamedInteger(
                            "wt-new".into(),
                            TileView::hash(folder),
                        ))
                        .debug_selector(|| "worktree-new".into())
                        .role(Role::Button)
                        .aria_label(SharedString::from(format!("New chat in {branch}")))
                        .cursor_pointer()
                        .size(px(24.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(theme::HOVER))
                        .on_click(move |_, _, cx| {
                            // the header is not a row: no expansion behind it
                            cx.stop_propagation();
                            store.update(cx, |s, cx| s.new_chat_in_folder(&folder_for_new, cx));
                        }),
                    "New chat",
                )
                .child(crate::ui::icon(
                    "icons/icon-plus.svg",
                    px(fonts.icon_small),
                    theme::text_muted(),
                )),
            )
            .into_any_element()
    }

    fn render_workspace_row(
        &mut self,
        ws: &WorkspaceItem,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let fonts = self.store.read(cx).fonts;
        let path = ws.folder_path().to_string();
        let cursor = self.sidebar_cursor.as_ref() == Some(&SidebarCursor::Workspace(path.clone()));
        // Tasks is the tree's group label, not a folder: no star, no glyph,
        // no actions menu — its new chat button is the one affordance, and
        // it never hides
        let general = ws.is_general();
        // folder rows lead with the folder glyph, open while their chats show
        let glyph: Option<gpui::AnyElement> = (!general).then(|| {
            crate::ui::icon(
                if ws.is_expanded() {
                    "icons/icon-folder-open-outline.svg"
                } else {
                    "icons/icon-folder-outline.svg"
                },
                px(fonts.icon_medium),
                theme::text_muted(),
            )
            .into_any_element()
        });

        let ws_store = self.store.clone();
        let path_click = path.clone();
        let menu_tx = self.menu_sender_cell.clone();
        let menu_store = self.store.clone();
        let menu_path = path.clone();
        let menu_tx2 = self.menu_sender_cell.clone();
        let menu_store2 = self.store.clone();
        let menu_path2 = path.clone();
        let ws_store_new = self.store.clone();
        let path_new = path.clone();
        let ws_store_fav = self.store.clone();
        let path_fav = path.clone();

        let row_selector = format!("workspace-row:{path}");
        div()
            .id(gpui::ElementId::NamedInteger(
                "ws".into(),
                TileView::hash(&path),
            ))
            .debug_selector(move || row_selector.clone())
            .role(Role::Button)
            .aria_label(SharedString::from(ws.name.clone()))
            .aria_expanded(ws.is_expanded())
            .relative()
            .group("wsrow")
            .flex()
            .items_center()
            .w_full()
            .h(px(SIDEBAR_ROW_HEIGHT))
            .pl_4()
            // Folder rows reserve the hover-action slot: a long name and its
            // count trim before the plus/kebab instead of running under them.
            .when(general, |row| row.pr_3())
            .when(!general, |row| row.pr(px(SIDEBAR_ROW_ACTIONS_WIDTH)))
            .hover(|s| s.bg(theme::raised()))
            .when(cursor, |row| row.bg(theme::panel()))
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                let expand_path = path_click.clone();
                ws_store.update(cx, |s, cx| {
                    s.select_workspace(&expand_path, cx);
                    if let Some(ws) = s
                        .workspaces
                        .iter_mut()
                        .find(|w| w.folder_path() == expand_path)
                    {
                        let expanding = !ws.is_expanded();
                        ws.set_expanded(expanding);
                        if expanding {
                            let connect_path = expand_path.clone();
                            s.connect_expanded_workspace(&connect_path, cx);
                        }
                    }
                    // an open section is a transient view choice (the next
                    // launch folds every section again); save so the
                    // selection and the rest of the sidebar state survive
                    s.save_state();
                    cx.notify();
                });
            })
            .when(!general, |row| {
                row.on_mouse_down(
                    MouseButton::Right,
                    move |event: &gpui::MouseDownEvent, _, cx| {
                        let rows = {
                            let s = menu_store.read(cx);
                            ws_menu_rows(s, &menu_path)
                        };
                        if rows.is_empty() {
                            return; // the workspace left the list between frames
                        }
                        let _ = menu_tx.send_blocking(MenuState {
                            x: event.position.x.as_f32(),
                            y: event.position.y.as_f32(),
                            rows,
                        });
                        // right-click alone doesn't repaint — nudge the store so the menu shows now
                        menu_store.update(cx, |_, _| {});
                    },
                )
            })
            // folder rows keep the star, station's repos-list style: filled
            // in the accent while a favorite, hidden until the row hover else
            .when(!general, |row| {
                row.child(star_toggle(
                    gpui::ElementId::NamedInteger("ws-star".into(), TileView::hash(&path)),
                    ws.is_favorite,
                    fonts.icon_small,
                    "wsrow",
                    move |cx| {
                        ws_store_fav.update(cx, |s, cx| s.toggle_workspace_favorite(&path_fav, cx));
                    },
                ))
            })
            .when_some(glyph, |row, glyph| row.child(glyph))
            // no flex_1: the row packs left so the count hugs the name; a long
            // name shrinks (min_w_0) and truncates instead of pushing the
            // count to the row's far edge. Tasks is the group label of the
            // tree, so it uses the Workspaces label's quiet type rather than
            // the folder rows' 15px name.
            .child({
                let group = ws.is_general();
                div()
                    .min_w_0()
                    .when(!group, |d| d.debug_selector(|| "ws-name".into()))
                    // the margin spaced the name from the star/glyph; Tasks
                    // has neither, so it aligns flush with the Workspaces label
                    .when(!group, |d| d.ml_2())
                    .text_size(px(if group {
                        fonts.font_meta
                    } else {
                        fonts.font_name
                    }))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if group {
                        theme::text_dim()
                    } else {
                        theme::text()
                    })
                    .truncate()
                    .child(SharedString::from(ws.name.clone()))
            })
            .when(ws.has_chats(), |d| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .ml_1p5()
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_muted())
                        .child(SharedString::from(format!("{}", ws.chats.len()))),
                )
            })
            // folder rows pin the running dot to the right edge; hovering the
            // row fades it out while the kebab/new-chat buttons fade in at
            // the same spot. Tasks has no hover actions left, so its dot
            // lives beside the always-visible new chat instead (cluster
            // below). Lit by RUNNING sessions in this workspace — server-up
            // alone must not read as "work in progress"
            .when(!general, |row| {
                row.child(
                    div()
                        .absolute()
                        .right_3()
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .group_hover("wsrow", |s| s.opacity(0.))
                        .when(ws.chats.iter().any(|c| c.is_running), |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(theme::RUNNING))
                        }),
                )
            })
            .child(
                div()
                    .absolute()
                    .right_2()
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .gap_0p5()
                    // Tasks: dot + new chat, never hidden. Folder rows: the
                    // whole cluster waits for the hover.
                    .when(general, |d| {
                        d.when(ws.chats.iter().any(|c| c.is_running), |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(theme::RUNNING))
                        })
                    })
                    .when(!general, |d| {
                        d.opacity(0.).group_hover("wsrow", |s| s.opacity(1.))
                    })
                    .child(
                        tip(
                            div()
                                .id(gpui::ElementId::NamedInteger(
                                    "ws-new".into(),
                                    TileView::hash(&path),
                                ))
                                .when(general, |d| d.debug_selector(|| "tasks-new".into()))
                                .when(!general, |d| d.debug_selector(|| "ws-new".into()))
                                .role(Role::Button)
                                .aria_label(SharedString::from(format!("New chat in {}", ws.name)))
                                .cursor_pointer()
                                .size(px(24.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme::HOVER))
                                .on_click(move |_, _, cx| {
                                    // row under this button must not see the
                                    // click — it toggles workspace expansion
                                    cx.stop_propagation();
                                    ws_store_new.update(cx, |s, cx| {
                                        s.new_chat_for_workspace(&path_new, cx)
                                    });
                                }),
                            "New chat",
                        )
                        .child(crate::ui::icon(
                            "icons/icon-plus.svg",
                            px(fonts.icon_small),
                            theme::text_dim(),
                        )),
                    )
                    .when(!general, |row| {
                        row.child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "ws-kebab".into(),
                                        TileView::hash(&path),
                                    ))
                                    .debug_selector(|| "ws-kebab".into())
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "{} — workspace actions",
                                        ws.name
                                    )))
                                    .cursor_pointer()
                                    .size(px(24.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(theme::HOVER))
                                    .on_click(move |event, _, cx| {
                                        // menu only — the row must not toggle expansion
                                        cx.stop_propagation();
                                        let rows = {
                                            let s = menu_store2.read(cx);
                                            ws_menu_rows(s, &menu_path2)
                                        };
                                        if rows.is_empty() {
                                            return;
                                        }
                                        let (x, y) = match event {
                                            gpui::ClickEvent::Mouse(click) => (
                                                click.up.position.x.as_f32(),
                                                click.up.position.y.as_f32(),
                                            ),
                                            _ => (40.0, 60.0),
                                        };
                                        let _ = menu_tx2.send_blocking(MenuState { x, y, rows });
                                        // menu paints on the next store-driven repaint — same nudge as right-click
                                        menu_store2.update(cx, |_, _| {});
                                    }),
                                "Workspace actions",
                            )
                            .child(crate::ui::icon(
                                "icons/icon-kebab.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Cached `SessionItem::updated_label`: sidebar rows re-render on every
    /// store repaint, and the label only moves on minute boundaries.
    fn cached_time_label(&mut self, chat: &crate::store::SessionItem) -> SharedString {
        let minute = chrono::Local::now().timestamp() / 60;
        if minute != self.sidebar_labels_minute {
            self.sidebar_labels.clear();
            self.sidebar_labels_minute = minute;
        }
        match self.sidebar_labels.get(&chat.id) {
            Some((ms, label)) if *ms == chat.updated_ms => label.clone(),
            _ => {
                let label: SharedString = chat.updated_label().into();
                self.sidebar_labels
                    .insert(chat.id.clone(), (chat.updated_ms, label.clone()));
                label
            }
        }
    }

    fn render_session_row(
        &mut self,
        chat: &crate::store::SessionItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let time_label = self.cached_time_label(chat);
        let cursor = self.sidebar_cursor.as_ref() == Some(&SidebarCursor::Chat(chat.id.clone()));
        let (fonts, accent, harness_label, waiting, row_width) = {
            let store = self.store.read(cx);
            let harness = store.session_harness(&chat.id);
            (
                store.fonts,
                store.accent.accent,
                if store.harness_label_redundant(&harness) {
                    ""
                } else {
                    harness.label()
                },
                store.session_waiting(&chat.id),
                store.sidebar_shown_width,
            )
        };
        // The harness label is the row's optional metadata: as soon as the
        // title no longer fits beside it, drop the harness and give its room
        // to the title (the age stays — it is the row's timing signal).
        //
        // A filtered row whose title answers the filter is drawn at the weight
        // below, so the match is findable without moving anything. The
        // measurement reads that same weight, so dropping the harness label
        // still happens exactly where it used to.
        let emphasise = emphasize_title(chat, &self.sidebar_filter);
        let title_weight = if chat.is_selected || emphasise {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::NORMAL
        };
        // pl 24 + pr 12 + the 16px gutter and its 4px gap, plus a little room
        // for the list's overlay scrollbar before the row trims
        let fixed = 24. + 12. + 16. + 4. + 8.;
        let meta_overhead = 8. + 4.; // the meta's ml_2 and the gap before the age
        let time_width = line_width(
            window,
            &time_label,
            fonts.font_meta,
            gpui::FontWeight::NORMAL,
        );
        let harness_width = line_width(
            window,
            harness_label,
            fonts.font_meta,
            gpui::FontWeight::NORMAL,
        );
        // The meta's right slot is at least the action slot, so hovering never
        // lets the title run under the delete/kebab buttons. The row's own
        // 12 px right padding is outside this slot.
        let meta_floor = SIDEBAR_ROW_ACTIONS_WIDTH - 12.;
        let meta_with_harness = (meta_overhead + harness_width + time_width).max(meta_floor);
        let room_with_harness = row_width - fixed - meta_with_harness - 2.;
        let show_harness = !harness_label.is_empty()
            && line_width(window, &chat.title, fonts.font_name, title_weight) <= room_with_harness;
        let id = chat.id.clone();
        let store_click = self.store.clone();
        let id_click = id.clone();
        let menu_tx = self.menu_sender_cell.clone();
        let menu_store = self.store.clone();
        let id_menu = id.clone();
        // the hover ⋯ needs its own handles: the right-click closure already
        // moved the first set
        let more_tx = self.menu_sender_cell.clone();
        let more_store = self.store.clone();
        let more_id = id.clone();
        // the gutter pin is the row's pin/unpin switch — accent while pinned
        // like the star's favorite state, hidden until the row hover else — so
        // the ⋯ menu's Pin entry is the fallback, not the primary affordance
        let pin_store = self.store.clone();
        let pin_id = id.clone();
        let pinned = chat.is_pinned;
        // the trash beside the ⋯ arms red on the first click, deletes on the
        // second (window state — the arm must survive the repaint that shows it)
        let delete_armed = self.delete_armed.as_deref() == Some(id.as_str());
        let id_del = id.clone();
        let gutter: gpui::AnyElement = if waiting {
            crate::ui::icon("icons/icon-shield.svg", px(fonts.icon_tiny), theme::CHANGES)
                .into_any_element()
        } else if chat.is_running {
            // the gutter is 16 px: no room for the word, so the row's running
            // state carries its accessible name and tooltip instead
            tip(
                div()
                    .id(SharedString::from(format!("chat-spin-{id}")))
                    .role(Role::Status)
                    .aria_label("Running chat")
                    .flex()
                    .items_center()
                    .child(warpui_kit_core::motion::spinner(
                        SharedString::from(format!("chat-spinner-{id}")),
                        "icons/icon-spinner.svg",
                        px(fonts.icon_tiny),
                        theme::BEHIND,
                    )),
                "Running",
            )
            .into_any_element()
        } else {
            tip(
                div()
                    .id(gpui::ElementId::NamedInteger(
                        "chat-pin".into(),
                        TileView::hash(&id),
                    ))
                    .a11y_toggle(if pinned { "Unpin chat" } else { "Pin chat" }, pinned)
                    .cursor_pointer()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!pinned, |pin| {
                        pin.invisible().group_hover("chatrow", |s| s.visible())
                    })
                    .on_click(move |_, _, cx| {
                        // the row must not select behind the button
                        cx.stop_propagation();
                        pin_store.update(cx, |s, cx| s.toggle_pin(&pin_id, cx));
                    })
                    .child(crate::ui::icon(
                        "icons/icon-pin.svg",
                        px(fonts.icon_small),
                        if pinned { accent } else { theme::text_muted() },
                    )),
                if pinned { "Unpin" } else { "Pin" },
            )
            .into_any_element()
        };

        let mut row = div()
            .id(gpui::ElementId::NamedInteger(
                "chat".into(),
                TileView::hash(&id),
            ))
            .role(Role::Button)
            .aria_label(SharedString::from(chat.title.clone()))
            .aria_selected(chat.is_selected)
            .relative()
            .group("chatrow")
            .flex()
            .items_center()
            // the row owns the full list width: without this its hover and
            // selected fill stopped at the text, not at the pane edge
            .w_full()
            .h(px(SIDEBAR_ROW_HEIGHT))
            .pl(px(24.))
            .pr_3()
            .when(cursor && !chat.is_selected, |d| d.bg(theme::panel()))
            .when(chat.is_selected, |d| {
                d.bg(theme::raised()).child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(3.))
                        .bg(accent),
                )
            })
            .hover(|s| s.bg(theme::raised()))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                tracing::info!("chat-row clicked {}", id_click);
                // a click anywhere else in the row stands a pending delete down
                if this.delete_armed.take().is_some() {
                    cx.notify();
                }
                store_click.update(cx, |s, cx| s.select_session(&id_click, cx));
            }))
            .on_mouse_down(
                MouseButton::Right,
                move |event: &gpui::MouseDownEvent, _, cx| {
                    let rows = {
                        let s = menu_store.read(cx);
                        chat_menu_rows(s, &id_menu)
                    };
                    let _ = menu_tx.send_blocking(MenuState {
                        x: event.position.x.as_f32(),
                        y: event.position.y.as_f32(),
                        rows,
                    });
                    // right-click alone doesn't repaint — nudge the store so the menu shows now
                    menu_store.update(cx, |_, _| {});
                },
            )
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(16.))
                    .mr_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(gutter),
            );

        if chat.is_editing {
            if let Some((_, _, leaf)) = &self.rename {
                // the field owns the press: the row underneath must not select
                // the chat (and steal focus back) while the title is edited
                row = row.child(
                    div()
                        .id(gpui::ElementId::NamedInteger(
                            "rename".into(),
                            TileView::hash(&id),
                        ))
                        .flex_1()
                        .min_w_0()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(leaf.clone()),
                );
            }
        } else {
            row = row
                .child(
                    div()
                        .debug_selector(|| "chat-title".into())
                        .flex_1()
                        .min_w_0()
                        .text_size(px(fonts.font_name))
                        .when(chat.is_selected || emphasise, |d| {
                            d.font_weight(title_weight)
                        })
                        .text_color(theme::text())
                        .truncate()
                        .child(SharedString::from(chat.title.clone())),
                )
                // right meta cluster in flow: which backend the chat runs on
                // (dropped when the title needs its room), then the age.
                // Hovering the row fades the cluster out and fades the ⋯ in
                // at the same spot (absolute layer, so nothing shifts)
                .child({
                    let mut meta = div()
                        .flex_shrink_0()
                        .min_w(px(SIDEBAR_ROW_ACTIONS_WIDTH - 12.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1()
                        .group_hover("chatrow", |s| s.opacity(0.))
                        .ml_2()
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_muted());
                    if show_harness {
                        meta = meta.child(
                            div()
                                .debug_selector(|| "chat-harness".into())
                                .child(SharedString::from(harness_label)),
                        );
                    }
                    meta.child(time_label.clone())
                })
                // the design's ⋯: favorite (the star), Pin, Rename and Delete
                // chat, the same menu the right-click opens. Pinning lives on
                // the row's gutter pin; deleting has a direct hover button
                // beside the ⋯ — first click arms it red, the second deletes.
                // No occlude on the buttons: an occluding hitbox drops the
                // row's group hover, which fades this whole cluster out under
                // the cursor.
                .child(
                    div()
                        .absolute()
                        .right_2()
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .gap_0p5()
                        .opacity(0.)
                        .group_hover("chatrow", |s| s.opacity(1.))
                        .child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "chat-del".into(),
                                        TileView::hash(&id),
                                    ))
                                    .debug_selector(|| "chat-del".into())
                                    .a11y_button(if delete_armed {
                                        "Confirm delete"
                                    } else {
                                        "Delete chat"
                                    })
                                    .cursor_pointer()
                                    .size(px(24.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(theme::HOVER))
                                    .on_click(cx.listener(
                                        move |this, event: &gpui::ClickEvent, _, cx| {
                                            // the row must not select behind the button
                                            cx.stop_propagation();
                                            // a double click is one intent, not
                                            // the delete and its confirmation
                                            if event.click_count() > 1 {
                                                return;
                                            }
                                            if this.delete_armed.as_deref() == Some(id_del.as_str())
                                            {
                                                this.delete_armed = None;
                                                let store = this.store.clone();
                                                store.update(cx, |s, cx| {
                                                    s.delete_session(&id_del, cx)
                                                });
                                            } else {
                                                this.arm_delete(id_del.clone(), cx);
                                            }
                                        },
                                    )),
                                if delete_armed {
                                    "Confirm delete"
                                } else {
                                    "Delete chat"
                                },
                            )
                            .child(crate::ui::icon(
                                "icons/icon-trash.svg",
                                px(fonts.icon_small),
                                if delete_armed {
                                    theme::DEL
                                } else {
                                    theme::text_muted()
                                },
                            )),
                        )
                        .child(
                            tip(
                                div()
                                    .id(gpui::ElementId::NamedInteger(
                                        "chat-more".into(),
                                        TileView::hash(&id),
                                    ))
                                    .debug_selector(|| "chat-more".into())
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "{} — chat actions",
                                        chat.title
                                    )))
                                    .cursor_pointer()
                                    .size(px(24.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(theme::HOVER))
                                    .on_click(move |event, _, cx| {
                                        // menu only — the row must not select
                                        cx.stop_propagation();
                                        let rows = {
                                            let s = more_store.read(cx);
                                            chat_menu_rows(s, &more_id)
                                        };
                                        let (x, y) = match event {
                                            gpui::ClickEvent::Mouse(click) => (
                                                click.up.position.x.as_f32(),
                                                click.up.position.y.as_f32(),
                                            ),
                                            _ => (40.0, 60.0),
                                        };
                                        let _ = more_tx.send_blocking(MenuState { x, y, rows });
                                        // menu paints on the next store-driven repaint
                                        more_store.update(cx, |_, _| {});
                                    }),
                                "Chat actions",
                            )
                            .child(crate::ui::icon(
                                "icons/icon-kebab.svg",
                                px(fonts.icon_small),
                                theme::text_muted(),
                            )),
                        ),
                );
        }
        row.into_any_element()
    }

    fn render_splitter(&mut self) -> gpui::AnyElement {
        let store_handle = self.store.clone();
        let drag_state = self.splitter_drag.clone();
        let drag_for_paint = self.splitter_drag.clone();
        let store_for_paint = self.store.clone();
        div()
            .id("splitter")
            .relative()
            .w(px(theme::SPLITTER_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(theme::well())
            .cursor_col_resize()
            .hover(|s| s.bg(theme::line_strong()))
            .on_mouse_down(
                MouseButton::Left,
                move |event: &gpui::MouseDownEvent, _, cx| {
                    let start_width = store_handle.read(cx).sidebar_shown_width;
                    drag_state.set(Some((event.position.x, start_width)));
                    cx.stop_propagation();
                },
            )
            .child(
                canvas(
                    // this gpui rev: canvas(prepaint, paint) — on_mouse_event must
                    // register from the second closure, prepaint panics on it
                    |_, _, _| {},
                    move |_, _, window, _| {
                        // registered during paint, as this gpui rev requires
                        if drag_for_paint.get().is_some() {
                            let drag = drag_for_paint.clone();
                            let store = store_for_paint.clone();
                            window.on_mouse_event(
                                move |event: &gpui::MouseMoveEvent, phase, _window, cx| {
                                    if phase != gpui::DispatchPhase::Bubble {
                                        return;
                                    }
                                    let Some((start_x, start_width)) = drag.get() else {
                                        return;
                                    };
                                    match event.pressed_button {
                                        Some(MouseButton::Left) => {
                                            let delta = (event.position.x - start_x).as_f32();
                                            store.update(cx, |s, cx| {
                                                s.sidebar_shown_width = (start_width + delta)
                                                    .clamp(
                                                        theme::SIDEBAR_MIN_WIDTH,
                                                        theme::SIDEBAR_MAX_WIDTH,
                                                    );
                                                cx.notify();
                                            });
                                        }
                                        _ => {
                                            drag.set(None);
                                            store.update(cx, |s, _| s.commit_sidebar_width());
                                            cx.stop_propagation();
                                        }
                                    }
                                },
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .into_any_element()
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let task = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Workspace folder".into()),
        });
        let tx = self.add_folder_sender.clone();
        cx.spawn(async move |_this, _cx| {
            if let Ok(Ok(Some(paths))) = task.await
                && let Some(path) = paths.first()
            {
                let _ = tx.send_blocking(path.display().to_string());
            }
        })
        .detach();
    }

    fn make_settings_fields(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingsFields {
        let b = self.settings_buffers.clone();
        let mut rows: Vec<(String, String)> = crate::harness::HarnessRegistry::builtin()
            .iter()
            .map(|descriptor| {
                (
                    format!("executable-{}", descriptor.id),
                    b.harness_executable(descriptor.id.as_str()),
                )
            })
            .collect();
        rows.extend(
            [
                ("model", b.default_model),
                ("optimizer_model", b.optimizer_model),
                ("variant", b.default_variant),
                ("agent", b.default_agent),
                ("min", b.auto_allow_default_min),
                ("max", b.auto_allow_default_max),
                ("awaymin", b.auto_allow_away_min),
                ("awaymax", b.auto_allow_away_max),
                ("idlemin", b.server_idle_min),
                ("chatsperws", b.chats_per_workspace),
                ("notifvolume", b.notifications_volume),
                ("lunchstart", b.lunch_start),
                ("lunchend", b.lunch_end),
                ("offstart", b.off_hours_start),
                ("workdaystart", b.workday_start),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value)),
        );
        let mut fields = Vec::new();
        let mut leafs = Vec::new();
        let mut model_picker = None;
        let mut optimizer_model_picker = None;
        let mut model_state = None;
        let mut variant_state = None;
        let mut agent_state = None;
        for (key, value) in rows {
            if key == "model" {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(value)
                });
                // the design has no Save on the page anymore: a keystroke
                // schedules the debounced commit that parses and persists
                cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_settings_commit(cx);
                    }
                })
                .detach();
                let store = self.store.clone();
                let harness = self.settings_harness.clone();
                let picker = settings_model_picker(
                    state.clone(),
                    store,
                    harness,
                    SettingsPickerIds {
                        key: "default",
                        trigger_label: "Default model",
                        trigger_id: "model-dd-toggle",
                        filter_selector: "model-dd-filter",
                        list_id: "model-dd-list",
                        variant_field: Some("variant"),
                    },
                    window,
                    cx,
                );
                model_state = Some(state.clone());
                fields.push((key.clone(), state));
                model_picker = Some(picker);
            } else if key == "optimizer_model" {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(value)
                });
                cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_settings_commit(cx);
                    }
                })
                .detach();
                let store = self.store.clone();
                let harness = self.optimizer_harness.clone();
                let picker = settings_model_picker(
                    state.clone(),
                    store,
                    harness,
                    SettingsPickerIds {
                        key: "optimizer",
                        trigger_label: "Optimizer model",
                        trigger_id: "optimizer-model-dd-toggle",
                        filter_selector: "optimizer-model-dd-filter",
                        list_id: "optimizer-model-dd-list",
                        variant_field: None,
                    },
                    window,
                    cx,
                );
                fields.push((key.clone(), state));
                optimizer_model_picker = Some(picker);
            } else if key == "variant" {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(value)
                });
                cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_settings_commit(cx);
                    }
                })
                .detach();
                // the picker is the visible control; the field only carries
                // the picked value into `commit_settings`
                variant_state = Some(state.clone());
                fields.push((key.clone(), state));
            } else if key == "agent" {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(value)
                });
                cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_settings_commit(cx);
                    }
                })
                .detach();
                // the presets the running harness reports; the field only
                // carries the picked name into `commit_settings`
                agent_state = Some(state.clone());
                fields.push((key.clone(), state));
            } else {
                let entity = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("")
                        .default_value(value)
                });
                cx.subscribe(&entity, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.schedule_settings_commit(cx);
                    }
                })
                .detach();
                let leaf = cx.new(|_| InputLeaf {
                    state: entity.clone(),
                    // a settings value is the prototype's `.field text`
                    mono: true,
                    icon: None,
                    titlebar: false,
                });
                fields.push((key.clone(), entity));
                leafs.push((key, leaf));
            }
        }
        // the Variant picker lists the selected model's tiers; a model switch
        // clears the field, and both pickers observe it
        let variant_picker = match (model_state, variant_state) {
            (Some(model), Some(variant)) => Some(settings_variant_picker(
                variant,
                model,
                self.store.clone(),
                self.settings_harness.clone(),
                window,
                cx,
            )),
            _ => None,
        };
        let agent_picker =
            agent_state.map(|agent| settings_agent_picker(agent, self.store.clone(), window, cx));
        SettingsFields {
            fields,
            leafs,
            model_picker,
            optimizer_model_picker,
            variant_picker,
            agent_picker,
        }
    }

    /// One commit a beat after the last keystroke: the buffers re-parse on
    /// every schedule but only the last one lands, so typing costs one
    /// settings write and the page never asks for a Save press.
    fn schedule_settings_commit(&mut self, cx: &mut Context<Self>) {
        self.settings_commit_seq += 1;
        let seq = self.settings_commit_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(600))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.settings_commit_seq == seq {
                    this.commit_settings(cx);
                    this.settings_committed_seq = seq;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn settings_field_wrap(&self, key: &str, cx: &mut App) -> gpui::AnyElement {
        self.settings_leafs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, leaf)| {
                // the field box owns the focus/a11y node; this wrapper only
                // names and sizes the field (a second track_focus here made
                // two nodes claim a11y focus in one frame)
                let state = leaf.read(cx).state.clone();
                let value = state.read(cx).value().to_string();
                // the wrapper is the field's own probe handle: the key names
                // which setting it edits (`field-min`, `field-chatsperws`, …)
                let selector = format!("field-{key}");
                div()
                    .id(gpui::ElementId::Name(SharedString::from(format!(
                        "field-{key}"
                    ))))
                    .debug_selector(move || selector.clone())
                    .role(Role::TextInput)
                    .aria_label(SharedString::from(format!("{key} field")))
                    .aria_value(value)
                    .flex_1()
                    // numeric rows seat this wrap inside content-sized
                    // controls (min – max seconds): flex-basis 0 plus
                    // min-width 0 collapsed the box to its padding, and the
                    // kit input's value painted in a zero-wide viewport —
                    // every small settings field rendered empty. A floor
                    // keeps the box usable; wide fields outgrow it anyway.
                    .min_w(px(warpui_kit_core::shell::scaled(72.)))
                    .child(leaf.clone())
                    .into_any_element()
            })
            .unwrap_or_else(|| div().into_any_element())
    }

    fn render_main(
        &mut self,
        list_shown: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // Settings and About are rail sections of their own: they replace the
        // grid rather than floating over it
        if self.store.read(cx).is_settings_open {
            return self.render_settings(window, cx);
        }
        if self.store.read(cx).is_about_open {
            return self.render_about(cx);
        }
        let fonts = self.store.read(cx).fonts;

        // keep TileView entities in sync with the store's tile list
        let keys: Vec<String> = self
            .store
            .read(cx)
            .open_tiles
            .iter()
            // a background door run's tile executes hidden — it never
            // mounts a view, and dropping the mapping frees nothing it holds
            .filter(|t| !t.background)
            .map(|t| t.key.clone())
            .collect();
        for key in &keys {
            if !self.tile_views.contains_key(key) {
                let store_handle = self.store.clone();
                let key_clone = key.clone();
                let pane_nav = self.pane_nav.clone();
                let view =
                    cx.new(|cx| TileView::new(store_handle, key_clone, pane_nav, window, cx));
                self.tile_views.insert(key.clone(), view);
            }
        }
        if std::mem::take(&mut self.focus_new_chat)
            && let Some(view) = self
                .store
                .read(cx)
                .focused_tile_key()
                .and_then(|key| self.tile_views.get(&key).cloned())
        {
            view.update(cx, |view, cx| view.focus_composer(window, cx));
        }
        self.tile_views.retain(|key, view| {
            if keys.contains(key) {
                return true;
            }
            // a closing tile's decoded images must leave the sprite atlas,
            // not just the Rust-side cache
            for img in view.read(cx).held_images() {
                cx.drop_image(img, Some(window));
            }
            false
        });

        // tiles are cached views: the window measures them, and a density change
        // repaints the one tile it touches
        let list_width = if list_shown {
            self.store.read(cx).sidebar_shown_width + theme::SPLITTER_WIDTH
        } else {
            0.
        };
        // The width the stage actually gets: the viewport minus the rail and,
        // when it is shown, the list and its splitter. Both layouts measure
        // against it, so they cannot disagree about the room they have.
        let stage_width =
            window.viewport_size().width.as_f32() - shell::scaled(shell::RAIL_WIDTH) - list_width;
        let layout = self.store.read(cx).chat_layout();
        let tile_columns = self.store.read(cx).tile_columns();
        // Density is the width a pane actually draws at, and it is the same
        // ladder for a grid tile and the focus pane: a pane gives up words
        // before its layout gives up a track.
        let pane_width = match layout {
            ChatLayout::Grid => tile_drawn_width(stage_width, tile_columns),
            // The strip is room the focus pane gives up, but only when it has
            // a chat to draw: with no other open chat the layout drops the
            // strip (`render_focus_strip`), so the pane measures the whole
            // stage instead of a column that is not there.
            ChatLayout::FocusStrip => {
                if self.store.read(cx).focus_strip_shown() {
                    focus_pane_width(stage_width)
                } else {
                    stage_width
                }
            }
        };
        let density = TileDensity::for_width(pane_width, shell::scaled(1.));
        // Height is the other half of the room: the grid's rows split the
        // stage, so more chats make every pane shorter without making it any
        // narrower. A row is a share of the stage, and a tile fills its cell.
        let stage_height =
            window.viewport_size().height.as_f32() - shell::scaled(shell::TITLE_BAR_HEIGHT);
        let pane_height = match layout {
            ChatLayout::Grid => tile_drawn_height(stage_height, keys.len(), tile_columns),
            // the focus pane is the one tile that keeps the stage's height
            ChatLayout::FocusStrip => stage_height,
        };
        let room = TileRoom::for_height(pane_height, shell::scaled(1.));
        for view in self.tile_views.values() {
            view.update(cx, |tile, cx| tile.set_density(density, room, cx));
        }

        // One stage, two arrangements. Both draw the same cached tile views:
        // switching the layout moves them, it never builds a second set, so a
        // streaming transcript keeps its scroll position across the switch.
        let stage = match layout {
            ChatLayout::Grid => self.render_tile_grid(&keys, tile_columns, cx),
            ChatLayout::FocusStrip => self.render_focus_strip(stage_width, &fonts, cx),
        };

        let mut main = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            // the grid is the same detail pane every app has; the tiles are
            // base cards that sit on it
            .bg(theme::panel())
            .overflow_hidden()
            .relative();

        let (has_tiles, has_no_ws) = {
            let store = self.store.read(cx);
            (store.has_tiles(), store.has_no_workspace())
        };
        if !has_tiles && let Some(hint) = empty_state_hint(has_no_ws) {
            // A sentence, and no verb under it: every step it names is a click
            // the window already offers (the sidebar's folder row or its +),
            // and each of those starts the workspace's server on the way.
            main = main.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text_muted())
                            .child(hint),
                    ),
            );
        }

        let (show_restore, restore_text) = {
            let store = self.store.read(cx);
            (store.show_restore_prompt, store.restore_prompt_text.clone())
        };
        // The no-tile note: a folder that does not exist, an MCP switch with
        // nowhere to land. It outranks the restore strip because it answers
        // what the person just tried to do; the restore prompt will still be
        // there on the next frame.
        if let Some((text, is_error)) = self.banner.clone() {
            let ink = if is_error {
                theme::DANGER
            } else {
                theme::text()
            };
            main = main.child(
                div()
                    .id("window-banner")
                    .debug_selector(|| "window-banner".into())
                    .role(Role::Alert)
                    .aria_label(SharedString::from(text.clone()))
                    .flex_shrink_0()
                    .mx(px(GRID_GAP))
                    .mt(px(GRID_GAP))
                    .mr_auto()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::hairline())
                    .bg(theme::surface())
                    .px_3()
                    .py_2()
                    .child(crate::ui::icon(
                        "icons/icon-warn.svg",
                        px(fonts.icon_small),
                        ink,
                    ))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(ink)
                            .child(SharedString::from(text)),
                    )
                    .child(crate::ui::button(
                        "window-banner-dismiss",
                        "Dismiss",
                        BtnKind::Outline,
                        self.store.read(cx).accent.accent,
                        fonts.font_control,
                        true,
                        cx.listener(|this, _, _, cx| {
                            this.banner = None;
                            cx.notify();
                        }),
                    )),
            );
        }
        // Another app's session (a Flow step) that waits for an answer has no
        // sidebar row to reach it by, so the strip is its way in.
        let waiting = self.store.read(cx).waiting_external_sessions();
        if let Some((session, title)) = waiting.first().cloned() {
            let store = self.store.clone();
            let accent = self.store.read(cx).accent.accent;
            let text = match waiting.len() {
                1 => format!("“{title}” runs in another app and needs an answer"),
                more => format!(
                    "“{title}” and {} more from another app need an answer",
                    more - 1
                ),
            };
            main = main.child(
                div()
                    .id("external-asks")
                    .debug_selector(|| "external-asks".into())
                    .role(Role::Alert)
                    .aria_label(SharedString::from(text.clone()))
                    .flex_shrink_0()
                    .mx(px(GRID_GAP))
                    .mt(px(GRID_GAP))
                    .mr_auto()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::hairline())
                    .bg(theme::surface())
                    .px_3()
                    .py_2()
                    .child(crate::ui::icon(
                        "icons/icon-warn.svg",
                        px(fonts.icon_small),
                        theme::text(),
                    ))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text())
                            .child(SharedString::from(text)),
                    )
                    .child(crate::ui::button(
                        "external-asks-open",
                        "Open",
                        BtnKind::Outline,
                        accent,
                        fonts.font_control,
                        true,
                        move |_, _, cx| {
                            store.update(cx, |s, cx| s.open_external_session(&session, cx));
                        },
                    )),
            );
        }
        if show_restore {
            let store_handle = self.store.clone();
            let accent = self.store.read(cx).accent.accent;
            main = main.child(
                div()
                    .flex_shrink_0()
                    .mx(px(GRID_GAP))
                    .mt(px(GRID_GAP))
                    .mr_auto()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::hairline())
                    .bg(theme::surface())
                    .px_3()
                    .py_2()
                    .child(crate::ui::icon(
                        "icons/icon-clock.svg",
                        px(fonts.icon_small),
                        theme::text_muted(),
                    ))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text())
                            .child(SharedString::from(restore_text.clone())),
                    )
                    .child(crate::ui::button(
                        "restore-btn",
                        "Restore",
                        BtnKind::Outline,
                        accent,
                        fonts.font_control,
                        true,
                        {
                            let store = store_handle.clone();
                            move |_, _, cx| {
                                store.update(cx, |s, cx| s.restore_previous_session(cx));
                            }
                        },
                    ))
                    .child(crate::ui::button(
                        "ignore-btn",
                        "Ignore",
                        BtnKind::Outline,
                        accent,
                        fonts.font_control,
                        true,
                        {
                            let store = store_handle.clone();
                            move |_, _, cx| {
                                store.update(cx, |s, cx| s.dismiss_restore_prompt(cx));
                            }
                        },
                    )),
            );
        }

        main = main.child(div().flex_1().min_h_0().flex().flex_col().child(stage));

        main.into_any_element()
    }

    /// The equal grid, concept 1: flush tiles, no gutter, no rounding.
    ///
    /// The column count comes from the chat count alone
    /// ([`Store::tile_columns`]), so a narrow window narrows the tiles instead
    /// of dropping a track. Each mounted tile keeps its cached view; the grid
    /// only sizes the nodes, so a streaming transcript is not rebuilt per
    /// frame because another tile streamed.
    fn render_tile_grid(
        &mut self,
        keys: &[String],
        columns: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // explicit equal rows: implicit grid rows are content-sized (auto),
        // which let a second-row tile end up shorter than the first-row pair
        let rows = keys.len().div_ceil(columns).max(1) as u16;
        let mut grid = div()
            .debug_selector(|| "tile-grid".into())
            .grid()
            .grid_cols(columns as u16)
            .grid_rows(rows)
            .gap_0()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .border_t_1()
            .border_l_1()
            .border_color(theme::hairline());
        for key in keys {
            if let Some(view) = self.tile_views.get(key) {
                // The grid lays the tiles out row-major in `open_tiles`
                // order, so this is the left-to-right pane order too. A tile
                // that is not mounted is not in `keys` and is not a stop.
                let transcript = view.read(cx).transcript_focus_handle();
                self.pane_nav.register(&transcript);
                grid = grid.child(view.clone().cached(StyleRefinement::default()));
            }
        }
        grid.into_any_element()
    }

    /// The focus layout: one chat at reading measure, the other open chats in
    /// a strip beside it.
    ///
    /// The strip narrows in steps and never falls under the focus pane: at
    /// `STRIP_TIERS[3]` it is a column of status badges, and the chat still
    /// keeps its column. Nothing here stacks the strip beneath the chat, which
    /// is what the old narrow-window behaviour effectively did to the tiles.
    ///
    /// With no other open chat the strip is not drawn: the column would be an
    /// empty frame beside the chat, so the focused chat keeps the whole stage.
    /// [`crate::store::Store::focus_strip_shown`] is the same decision the
    /// density ladder measures against, so the column's presence and the pane's
    /// room cannot disagree.
    fn render_focus_strip(
        &mut self,
        stage_width: f32,
        fonts: &theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (focus_key, strip) = {
            let store = self.store.read(cx);
            let Some(focus) = store.focus_layout_tile_key() else {
                return div().into_any_element();
            };
            let mut rows: Vec<StripRow> = store
                .open_tiles
                .iter()
                .filter(|tile| !tile.background && tile.key != focus)
                .map(|tile| {
                    (
                        tile.key.clone(),
                        store.title_for_tile(&tile.key),
                        store.tile_workspace_name(&tile.key),
                        tile.strip_state(store),
                        tile.last_line(STRIP_PREVIEW_CHARS),
                        tile.last_activity_ms(),
                    )
                })
                .collect();
            // the strip's order is the point of the strip: a chat waiting on a
            // person leads it whatever order it was opened in
            sort_strip_rows(&mut rows);
            (focus, rows)
        };
        let strip_width = strip_width_for(stage_width);
        let tier = strip_tier(stage_width);

        // the focused chat is one of the mounted views, so a switch moves it
        // rather than rebuilding it: its scroll offset and composer survive
        let focus_view = self.tile_views.get(&focus_key).cloned();
        let mut main = div().flex_1().min_w_0().min_h_0().flex().flex_col();
        if let Some(view) = focus_view {
            let transcript = view.read(cx).transcript_focus_handle();
            self.pane_nav.register(&transcript);
            // one cell of a 1×1 grid, not a flex child: a grid item stretches
            // to its track the way a tile does in the equal grid, and a cached
            // view carries no flex-grow of its own to stretch with.
            main = main.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .grid()
                    .grid_cols(1)
                    .grid_rows(1)
                    .child(view.cached(StyleRefinement::default())),
            );
        }

        // The strip is the other open chats, and with none of them the column
        // would be an empty frame beside the chat: the layout drops it and the
        // focus pane keeps the whole stage.
        if strip.is_empty() {
            return div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .overflow_hidden()
                .child(main)
                .into_any_element();
        }

        let store = self.store.clone();
        let mut column = div()
            .debug_selector(|| "focus-strip".into())
            .id("focus-strip")
            .w(px(strip_width))
            .min_w(px(strip_width))
            .max_w(px(strip_width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme::surface())
            .border_l_1()
            .border_color(theme::hairline());
        // the status rail has no room for a title, and its badges already
        // carry their own accessible names; the two card tiers show it
        if tier < STRIP_STATUS_RAIL {
            column = column.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(shell::scaled(44.)))
                    .border_b_1()
                    .border_color(theme::border_light())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(px(fonts.font_name))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Open chats"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_dim())
                            .child(SharedString::from((strip.len() + 1).to_string())),
                    ),
            );
        }
        let mut list = div()
            .id("focus-strip-scroll")
            .debug_selector(|| "focus-strip-scroll".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();
        // The rail is a column of fixed-size badges, so it centres them; every
        // card tier stretches, because a card is the column's width and never
        // the width of whatever its title happened to be. Inverted (the first
        // cut centred the widest tier instead), widening the window made the
        // card narrower — a 116 px card floating in a 288 px column — and only
        // the narrow tiers filled their row.
        if tier == STRIP_STATUS_RAIL {
            list = list.py(px(8.)).items_center().gap_1p5();
        } else {
            list = list.p(px(8.)).gap_1p5();
        }
        for (key, title, workspace, state, last, created) in strip {
            let store = store.clone();
            let target = key.clone();
            let card = strip_card(&key, &title, &workspace, state, &last, created, tier, fonts)
                .on_click(move |_, _, cx| {
                    store.update(cx, |s, cx| s.focus_tile(&target, cx));
                });
            list = list.child(card);
        }
        column = column.child(list);

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .overflow_hidden()
            .child(main)
            .child(column)
            .into_any_element()
    }

    // ---- settings page ----

    fn render_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fonts = self.store.read(cx).fonts;
        let active = self.settings_section;
        let width = self.store.read(cx).sidebar_shown_width;

        // the section list: Settings is a rail section like every other page,
        // so it is a list beside a detail pane, not a sheet over the grid
        let mut rows = div().flex().flex_col();
        for section in SettingsSection::ALL {
            rows = rows.child(
                shell::list_row(
                    gpui::ElementId::Name(format!("settings-section-{}", section.label()).into()),
                    section == active,
                )
                .debug_selector(move || format!("settings-section-{}", section.label()))
                .a11y_button(section.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_section = section;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(fonts.font_name))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(section.label()),
                )
                .child(
                    div()
                        .mt_0p5()
                        .text_size(px(fonts.font_row_meta))
                        .text_color(theme::text_dim())
                        .child(section.hint()),
                ),
            );
        }
        let list = shell::list_pane(width)
            .child(
                div()
                    .flex_shrink_0()
                    .px_4()
                    .pt_3p5()
                    .pb_3()
                    .border_b_1()
                    .border_color(theme::hairline())
                    .text_size(px(fonts.font_list_title))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Settings"),
            )
            .child(
                div()
                    .id("settings-sections-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(rows),
            );

        let head = div()
            .flex_shrink_0()
            // the row measures against the pane, not against its own content:
            // without these a long hint widened it and pushed the actions off
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(shell::DETAIL_PADDING))
            .py_4()
            .border_b_1()
            .border_color(theme::hairline())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(fonts.font_screen_title))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(active.label()),
                    )
                    .child(
                        div()
                            .mt_0p5()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_dim())
                            .child(active.hint()),
                    ),
            );
        // no Save on the page: every section applies as its controls change
        // (toggles commit at once, fields commit a beat after the last
        // keystroke), so the head stays just the section title
        let rows = self.settings_rows(active, &fonts, window, cx);

        shell::panes()
            .child(list)
            .child(
                shell::detail_pane()
                    .debug_selector(|| "settings-detail".into())
                    .child(head)
                    .child(
                        div()
                            .id("settings-scroll")
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p(px(shell::DETAIL_PADDING))
                            .child(
                                // the design's `.measure`: rows, not cards
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .max_w(px(shell::READING_WIDTH))
                                    .child(warpui_kit_core::settings::rows(rows)),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// One section's rows: the design's flat `.setting` list, not cards.
    fn settings_rows(
        &mut self,
        active: SettingsSection,
        fonts: &theme::FontTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let buffers = self.settings_buffers.clone();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let entity = cx.entity();
        macro_rules! field {
            ($label:expr, $key:expr, $desc:expr) => {{
                let desc: Option<&str> = $desc;
                let control = div()
                    .w(px(340.))
                    .max_w(px(0.46 * warpui_kit_core::shell::READING_WIDTH))
                    .min_w_0()
                    .child(self.settings_field_wrap($key, cx));
                rows.push(match desc {
                    Some(desc) => kit::row_with_desc(
                        format!("settings-row-{}", $label),
                        $label,
                        desc,
                        control,
                        rows.is_empty(),
                    ),
                    None => kit::row(
                        format!("settings-row-{}", $label),
                        $label,
                        control,
                        rows.is_empty(),
                    ),
                });
            }};
        }
        macro_rules! toggle {
            ($label:expr, $desc:expr, $checked:expr, $field:ident) => {{
                let entity = entity.clone();
                rows.push(match $desc {
                    Some(desc) => kit::switch_row_with_desc(
                        SharedString::from(format!("set-{}", $label)),
                        $label,
                        format!("settings-row-{}", $label),
                        desc,
                        $checked,
                        rows.is_empty(),
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.settings_buffers.$field = !this.settings_buffers.$field;
                                this.commit_settings(cx);
                                cx.notify();
                            });
                        },
                    ),
                    None => kit::switch_row(
                        SharedString::from(format!("set-{}", $label)),
                        $label,
                        format!("settings-row-{}", $label),
                        $checked,
                        rows.is_empty(),
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.settings_buffers.$field = !this.settings_buffers.$field;
                                this.commit_settings(cx);
                                cx.notify();
                            });
                        },
                    ),
                });
            }};
        }
        // A switch whose value is owned by the live settings rather than the
        // page's snapshot. Clicking a `toggle!` row only flips a buffer, and
        // `commit_settings` deliberately re-reads these two keys from the live
        // settings (the composer's shield shares them), so a buffer-only click
        // would save the old value. The click writes the owner instead.
        macro_rules! live_toggle {
            ($label:expr, $desc:expr, $checked:expr, |$store:ident, $app:ident| $apply:expr) => {{
                let entity = entity.clone();
                rows.push(kit::switch_row_with_desc(
                    SharedString::from(format!("set-{}", $label)),
                    $label,
                    format!("settings-row-{}", $label),
                    $desc,
                    $checked,
                    rows.is_empty(),
                    move |_, _, cx| {
                        entity.update(cx, |this, cx| {
                            this.store.update(cx, |$store, $app| $apply);
                            this.commit_settings(cx);
                            cx.notify();
                        });
                    },
                ));
            }};
        }
        match active {
            SettingsSection::Appearance => {
                // the stage's arrangement leads: it is the one control on this
                // page that moves the app's main surface
                let layout = self.store.read(cx).chat_layout();
                rows.push(kit::row_with_desc(
                    "settings-row-Chat layout",
                    "Chat layout",
                    layout.hint(),
                    self.chat_layout_control(fonts, cx),
                    rows.is_empty(),
                ));
                rows.push(kit::row_with_desc(
                    "settings-row-Text size",
                    "Text size",
                    "Applied right away. The other Warp apps follow when they next open.",
                    warpui_kit_core::text_size_control(),
                    rows.is_empty(),
                ));
                rows.push(kit::row_with_desc(
                    "settings-row-Palette",
                    "Palette",
                    "Shared by every app in the suite",
                    warpui_kit_core::palette_control(),
                    rows.is_empty(),
                ));
                toggle!(
                    "Reduce motion",
                    Some("Turns off transitions and keeps spinners still. Busy labels stay"),
                    buffers.reduce_motion,
                    reduce_motion
                );
                toggle!(
                    "Show tooltips on hover",
                    None::<&str>,
                    buffers.show_tooltips,
                    show_tooltips
                );
                field!(
                    "Chats per workspace",
                    "chatsperws",
                    Some("The latest chats shown under each workspace in All")
                );
            }
            SettingsSection::ChatDefaults => {
                // one catalog refresh for the whole harness: Model, Variant
                // and Agent all come from the selected harness's catalog, so
                // the button beside the selector that scopes them re-reads all
                // three instead of three duplicate buttons inside the pickers
                let harness_control = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.harness_choices_control(fonts, cx))
                    .child(self.catalog_refresh_control(fonts, cx));
                rows.push(kit::row(
                    "settings-row-Harness",
                    "Harness",
                    harness_control,
                    rows.is_empty(),
                ));
                if let Some(picker) = self.settings_model_picker.clone() {
                    rows.push(kit::row(
                        "settings-row-Model",
                        "Model",
                        // long provider/model keys (opencode-go/deepseek-v4.1-flash)
                        // were truncated at 320; 440 keeps the full name readable
                        div().w(px(440.)).flex_shrink_0().child(picker),
                        rows.is_empty(),
                    ));
                }
                if let Some(picker) = self.settings_variant_picker.clone() {
                    // "always highest" owns the default: the list stays
                    // readable but does not open while the switch is on
                    picker.update(cx, |picker, cx| {
                        picker.set_disabled(buffers.variant_highest, cx);
                    });
                    rows.push(kit::row(
                        "settings-row-Variant",
                        "Variant",
                        div().w(px(240.)).flex_shrink_0().child(picker),
                        rows.is_empty(),
                    ));
                }
                toggle!(
                    "Always select the highest variant by default",
                    None::<&str>,
                    buffers.variant_highest,
                    variant_highest
                );
                // the same preset list the composer's picker draws; the field
                // stays behind it and carries the picked name into
                // `commit_settings`
                match self.settings_agent_picker.clone() {
                    Some(picker) => rows.push(kit::row(
                        "settings-row-Agent",
                        "Agent",
                        div().w(px(240.)).flex_shrink_0().child(picker),
                        rows.is_empty(),
                    )),
                    None => field!("Agent", "agent", None::<&str>),
                }
            }
            SettingsSection::PromptOptimizer => {
                toggle!(
                    "Enabled",
                    Some("Show the wand in the composer. When off, the wand is hidden."),
                    buffers.optimizer_enabled,
                    optimizer_enabled
                );
                rows.push(kit::row(
                    "settings-row-OptimizerHarness",
                    "Harness",
                    self.optimizer_harness_control(fonts, cx),
                    rows.is_empty(),
                ));
                match self.optimizer_model_picker.clone() {
                    Some(picker) => rows.push(kit::row(
                        "settings-row-OptimizerModel",
                        "Model",
                        div().w(px(440.)).flex_shrink_0().child(picker),
                        rows.is_empty(),
                    )),
                    None => rows.push(kit::row(
                        "settings-row-OptimizerModel",
                        "Model",
                        div()
                            .text_size(px(fonts.font_meta))
                            .text_color(theme::text_muted())
                            .child("Choose a model"),
                        rows.is_empty(),
                    )),
                }
                rows.push(kit::row_with_desc(
                    "settings-row-OptimizerEffort",
                    "Effort",
                    "Always off when the selected model supports it, otherwise the lowest available tier.",
                    div()
                        .text_size(px(fonts.font_meta))
                        .text_color(theme::text_muted())
                        .child("Off / lowest"),
                    rows.is_empty(),
                ));
                rows.push(kit::subhead("Skill"));
                let manager = self.ensure_prompt_template_manager(window, cx);
                self.sync_prompt_template_manager(cx);
                rows.push(div().w_full().child(manager).into_any_element());
            }
            SettingsSection::Permissions => {
                // The two auto-allow switches are shared with the composer's
                // shield, so the live settings own them: the page reads them
                // back on every frame and the click writes the owner, never
                // the page's snapshot.
                let (auto_allow, auto_allow_instant) = {
                    let store = self.store.read(cx);
                    (
                        store.settings.auto_allow_always.unwrap_or(true),
                        store.settings.auto_allow_instant,
                    )
                };
                live_toggle!(
                    "Auto-allow tool permissions",
                    "Edits, shell commands and the rest, answered after a short wait",
                    auto_allow,
                    |store, cx| store
                        .set_auto_allow(!store.settings.auto_allow_always.unwrap_or(true), cx)
                );
                let child_start = rows.len();
                live_toggle!(
                    "Allow immediately",
                    "Skips the random wait",
                    auto_allow_instant,
                    |store, cx| store
                        .set_auto_allow_instant(!store.settings.auto_allow_instant, cx)
                );
                rows.push(kit::subhead("Working hours"));
                let windows_start = rows.len();
                for (label, first_key, second_key, suffix) in [
                    ("Working hours", "min", "max", Some("seconds")),
                    ("Lunch", "lunchstart", "lunchend", None),
                    ("Lunch and off hours", "awaymin", "awaymax", Some("seconds")),
                ] {
                    let mut control = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.settings_field_wrap(first_key, cx))
                        .child(div().text_color(theme::text_muted()).child("–"))
                        .child(self.settings_field_wrap(second_key, cx));
                    if let Some(suffix) = suffix {
                        control = control.child(
                            div()
                                .text_size(px(fonts.font_body))
                                .text_color(theme::text_muted())
                                .child(suffix),
                        );
                    }
                    rows.push(kit::row(
                        SharedString::from(format!("settings-row-{label}")),
                        label,
                        control,
                        rows.is_empty(),
                    ));
                }
                rows.push(kit::row(
                    "settings-row-Off hours",
                    "Off hours",
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().text_color(theme::text_muted()).child("→"))
                        .child(self.settings_field_wrap("offstart", cx)),
                    rows.is_empty(),
                ));
                // the workday start decides whether the windows above
                // are "working hours" at all; its field existed in the
                // save path and in the auto-allow maths but had no
                // control, so the one hour that frames the others could
                // never be changed
                rows.push(kit::row(
                    "settings-row-Workday starts",
                    "Workday starts",
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.settings_field_wrap("workdaystart", cx))
                        .child(
                            div()
                                .text_size(px(fonts.font_body))
                                .text_color(theme::text_muted())
                                .child("h"),
                        ),
                    rows.is_empty(),
                ));
                dim_child_rows(&mut rows[child_start..windows_start], 16., !auto_allow);
                dim_child_rows(
                    &mut rows[windows_start..],
                    32.,
                    !auto_allow || auto_allow_instant,
                );
                toggle!(
                    "Disable MCP servers (all workspaces)",
                    Some("Disconnects every workspace's MCP servers at once"),
                    buffers.mcp_disabled,
                    mcp_disabled
                );
            }
            SettingsSection::Notifications => {
                toggle!(
                    "Alert me about a silent agent",
                    Some(
                        "A desktop notice and a chime when a chat needs you or a turn ends while you are elsewhere"
                    ),
                    buffers.notifications_enabled,
                    notifications_enabled
                );
                let child_start = rows.len();
                toggle!(
                    "Only when Warp Agent is not focused",
                    Some("Anything on screen already shows its own toast"),
                    buffers.notifications_unfocused_only,
                    notifications_unfocused_only
                );
                toggle!(
                    "Needs you",
                    Some("An agent stopped on a permission or a question"),
                    buffers.notifications_needs_you,
                    notifications_needs_you
                );
                toggle!(
                    "Turn finished",
                    Some("An agent's turn reached its end"),
                    buffers.notifications_turn_finished,
                    notifications_turn_finished
                );
                toggle!(
                    "Play a chime",
                    Some("Rings with the notice, never on its own"),
                    buffers.notifications_sound,
                    notifications_sound
                );
                rows.push(kit::subhead("Chime"));
                let chime_start = rows.len();
                let control = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.settings_field_wrap("notifvolume", cx))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text_muted())
                            .child("%"),
                    );
                rows.push(kit::row_with_desc(
                    "settings-row-Chime volume",
                    "Chime volume",
                    "0 is the mute",
                    control,
                    rows.is_empty(),
                ));
                dim_child_rows(
                    &mut rows[child_start..chime_start],
                    16.,
                    !buffers.notifications_enabled,
                );
                dim_child_rows(
                    &mut rows[chime_start..],
                    32.,
                    !buffers.notifications_enabled || !buffers.notifications_sound,
                );
            }
            SettingsSection::Server => {
                let store = self.store.clone();
                for descriptor in crate::harness::HarnessRegistry::builtin().iter() {
                    let id = descriptor.id.as_str().to_string();
                    let id_label = descriptor.label;
                    let field_label = format!("{id_label} executable");
                    let key = format!("executable-{id}");
                    let entity = entity.clone();
                    let store = store.clone();
                    // the switch below moves its own handles into the toggle
                    // closure; the server row needs its own pair
                    let entity_server = entity.clone();
                    let store_server = store.clone();
                    let toggle_id = id.clone();
                    let armed = self.harness_disable_arm.as_deref() == Some(id.as_str());
                    let attached_state = if crate::harness::attached(&descriptor.id) {
                        Some(store.read(cx).harness_server(&descriptor.id).state)
                    } else {
                        None
                    };
                    let label = if armed {
                        format!("Confirm disable {id_label}")
                    } else {
                        format!("Enable {id_label}")
                    };
                    let description = if armed {
                        "A turn is running — click again to stop it and disable the harness"
                    } else {
                        attached_state
                            .as_deref()
                            .unwrap_or("Only enabled harnesses appear in the composer and the door")
                    };
                    rows.push(kit::switch_row_with_desc(
                        SharedString::from(format!("set-{id}-enabled")),
                        label.clone(),
                        format!("settings-row-{label}"),
                        description,
                        buffers.harness_enabled(&id),
                        rows.is_empty(),
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                let enable = !this.settings_buffers.harness_enabled(&toggle_id);
                                if !enable
                                    && store.read(cx).harness_has_running_turn(&toggle_id)
                                    && this.harness_disable_arm.as_deref()
                                        != Some(toggle_id.as_str())
                                {
                                    this.harness_disable_arm = Some(toggle_id.clone());
                                    cx.notify();
                                    return;
                                }
                                this.harness_disable_arm = None;
                                if let Err(err) = store.update(cx, |store, cx| {
                                    store.set_harness_enabled(&toggle_id, enable, cx)
                                }) {
                                    tracing::warn!("harness toggle failed: {err}");
                                    this.banner = Some((err, true));
                                    cx.notify();
                                    return;
                                }
                                this.settings_buffers =
                                    crate::ui::settings::SettingsBuffers::from_settings(
                                        &store.read(cx).settings,
                                    );
                                let harness = this.settings_buffers.harness();
                                this.settings_harness.update(cx, |scope, cx| {
                                    scope.0 = harness.clone();
                                    cx.notify();
                                });
                                this.commit_settings(cx);
                                cx.notify();
                            });
                        },
                    ));
                    field!(field_label, &key, None::<&str>);
                    // Enabling a harness only makes it available; the row is
                    // the harness server's own runtime-owned start/stop, and
                    // its state word sits under the label.
                    if let Some(attached_state) = attached_state {
                        let server_id = descriptor.id.clone();
                        let server_key = id.clone();
                        // the runtime owns the harness process: the row reads
                        // its reported state and an in-flight call
                        let server_view = store_server.read(cx).harness_server(&server_id);
                        let live = server_view.live;
                        // a start/stop call in flight: a second Start would be
                        // a no-op and the row says so
                        let connecting = server_view.connecting;
                        let state_word = if live {
                            "started".to_string()
                        } else if connecting {
                            "connecting…".to_string()
                        } else {
                            server_view.error.clone().unwrap_or(attached_state)
                        };
                        let stop_armed =
                            live && self.harness_stop_arm.as_deref() == Some(server_key.as_str());
                        let label = if connecting {
                            "Connecting…"
                        } else if stop_armed {
                            "Confirm stop"
                        } else if live {
                            "Stop"
                        } else {
                            "Start"
                        };
                        let entity = entity_server.clone();
                        let store = store_server.clone();
                        let mut verb = div().flex().items_center();
                        verb = verb.child(crate::ui::button(
                            format!("settings-{id}-server"),
                            label,
                            BtnKind::Outline,
                            store.read(cx).accent.accent,
                            fonts.font_control,
                            true,
                            move |_, _, cx| {
                                let live = store.read(cx).harness_server(&server_id).live;
                                if !live {
                                    // the runtime starts the harness; the GUI
                                    // only asks and reads the status snapshot
                                    store.update(cx, |store, cx| {
                                        store.start_harness(&server_id, cx)
                                    });
                                    entity.update(cx, |_, cx| cx.notify());
                                    return;
                                }
                                // A running turn must not be killed by one
                                // click: the same arm the disable switch uses
                                // asks a second time, then stops.
                                if store.read(cx).harness_has_running_turn(server_key.as_str())
                                    && entity.read(cx).harness_stop_arm.as_deref()
                                        != Some(server_key.as_str())
                                {
                                    entity.update(cx, |this, cx| {
                                        this.harness_stop_arm = Some(server_key.clone());
                                        cx.notify();
                                    });
                                    return;
                                }
                                entity.update(cx, |this, _| this.harness_stop_arm = None);
                                // the runtime stops the harness: the GUI asks
                                // and the status snapshot answers
                                store.update(cx, |store, cx| {
                                    store.stop_harness(&server_id, cx);
                                });
                                entity.update(cx, |_, cx| cx.notify());
                            },
                        ));
                        let description = if stop_armed {
                            "A turn is running — click again to stop this harness's server"
                                .to_string()
                        } else {
                            // the word the arm already reads, on the page
                            // rather than in a tooltip
                            format!("Harness state: {state_word}")
                        };
                        rows.push(kit::row_with_desc(
                            format!("settings-row-{id_label} server"),
                            format!("{id_label} server"),
                            description,
                            verb,
                            rows.is_empty(),
                        ));
                    }
                }
                rows.push(kit::subhead("Idle stop"));
                let control = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .max_w(px(0.46 * warpui_kit_core::shell::READING_WIDTH))
                    .child(self.settings_field_wrap("idlemin", cx))
                    .child(
                        div()
                            .text_size(px(fonts.font_body))
                            .text_color(theme::text_muted())
                            .child("minutes"),
                    );
                rows.push(kit::row_with_desc(
                    "settings-row-Idle stop",
                    "Idle stop",
                    "A workspace server with no running chat closes after this many idle minutes",
                    control,
                    rows.is_empty(),
                ));
            }
        }
        rows
    }

    /// The stage layout as the design's segmented control: two labelled
    /// choices, the current one filled, committed on pick.
    ///
    /// The same control the harness row uses, because the two are the same
    /// gesture: a small closed set of named arrangements, one of them live.
    fn chat_layout_control(
        &self,
        _fonts: &theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // the live setting owns the arrangement (the title bar's cycle writes
        // it too), so the control reads it back rather than a page snapshot
        let current = self.store.read(cx).chat_layout();
        let choices = ChatLayout::ALL
            .into_iter()
            .map(|layout| kit::Choice::new(layout.as_str(), layout.label(), layout == current))
            .collect();
        let entity = cx.entity();
        kit::segmented(
            "settings-chat-layout",
            choices,
            move |key, _window, cx: &mut gpui::App| {
                let picked = ChatLayout::from_wire(key.as_ref());
                entity.update(cx, |this, cx| {
                    this.store
                        .update(cx, |store, cx| store.set_chat_layout(picked, cx));
                    cx.notify();
                });
            },
        )
    }

    /// The harness picker as the design's segmented control.
    fn harness_choices_control(
        &self,
        _fonts: &theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let current = self.settings_buffers.harness();
        let enabled: Vec<crate::harness::HarnessId> = self
            .store
            .read(cx)
            .settings
            .enabled_harness_ids()
            .iter()
            .filter_map(|id| crate::harness::HarnessId::from_wire(id))
            .collect();
        let choices = harness_choices(current, &enabled);
        let entity = cx.entity();
        let scope = self.settings_harness.clone();
        kit::segmented(
            "settings-harness",
            choices,
            move |key, window, cx: &mut gpui::App| {
                let picked = crate::harness::HarnessId::from_wire(key.as_ref()).unwrap_or_default();
                entity.update(cx, |this, cx| {
                    let was = this.settings_buffers.harness();
                    if was == picked {
                        return;
                    }
                    this.settings_buffers.default_harness = picked.clone();
                    // the model and variant belong to the harness they were
                    // listed under; a switch starts at the new server default
                    for key in ["model", "variant"] {
                        if let Some((_, field)) =
                            this.settings_fields.iter().find(|(name, _)| name == key)
                        {
                            field.update(cx, |state, cx| state.set_value("", window, cx));
                        }
                    }
                    this.settings_buffers.default_model.clear();
                    this.settings_buffers.default_variant.clear();
                    this.commit_settings(cx);
                    scope.update(cx, |scope, cx| {
                        scope.0 = picked.clone();
                        cx.notify();
                    });
                    let store = this.store.clone();
                    store.update(cx, |store, cx| {
                        store.retarget_untouched_drafts(was, picked.clone(), cx);
                    });
                    cx.notify();
                });
            },
        )
    }

    /// The Prompt optimizer section's harness picker. It is a separate scope
    /// from Chat defaults: a model belongs to the harness that listed it, and
    /// switching the optimizer harness clears its model.
    fn optimizer_harness_control(
        &self,
        _fonts: &theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let current = self.settings_buffers.optimizer_harness.clone();
        let enabled: Vec<crate::harness::HarnessId> = self
            .store
            .read(cx)
            .settings
            .enabled_harness_ids()
            .iter()
            .filter_map(|id| crate::harness::HarnessId::from_wire(id))
            .collect();
        let choices = harness_choices(current, &enabled);
        let entity = cx.entity();
        let scope = self.optimizer_harness.clone();
        kit::segmented(
            "settings-optimizer-harness",
            choices,
            move |key, window, cx: &mut gpui::App| {
                let picked = crate::harness::HarnessId::from_wire(key.as_ref()).unwrap_or_default();
                entity.update(cx, |this, cx| {
                    if this.settings_buffers.optimizer_harness == picked {
                        return;
                    }
                    this.settings_buffers.optimizer_harness = picked.clone();
                    if let Some((_, field)) = this
                        .settings_fields
                        .iter()
                        .find(|(name, _)| name == "optimizer_model")
                    {
                        field.update(cx, |state, cx| state.set_value("", window, cx));
                    }
                    this.settings_buffers.optimizer_model.clear();
                    this.commit_settings(cx);
                    scope.update(cx, |scope, cx| {
                        scope.0 = picked.clone();
                        cx.notify();
                    });
                    cx.notify();
                });
            },
        )
    }

    /// Builds the shared prompt-template manager on first render of the
    /// Prompt optimizer section. The app owns the editor and the action
    /// callback; the manager owns the rows, badges and editor state.
    fn ensure_prompt_template_manager(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<PromptTemplateManager> {
        if let Some(manager) = &self.prompt_template_manager {
            return manager.clone();
        }
        let store = self.store.clone();
        let page = cx.entity().downgrade();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(false)
                .folding(false)
                .auto_close(false)
                .smart_indent(false)
                .placeholder("loading…")
        });
        let manager = cx.new(|cx| {
            PromptTemplateManager::new(
                warp_agent_core::prompt_optimize::PROMPT_OPTIMIZER_TEMPLATES,
                editor.clone(),
                move |action, _window, cx| {
                    if let PromptTemplateAction::Read(_) = &action {
                        // A new Edit round-trip must be fed the settled
                        // content even when the file did not change since the
                        // last load; the manager seeds its blank editor on the
                        // next render.
                        if let Some(page) = page.upgrade() {
                            page.update(cx, |this, _| {
                                this.last_prompt_template_loaded = None;
                            });
                        }
                    }
                    match action {
                        PromptTemplateAction::Read(_) => {
                            store.update(cx, |s, _| s.prompt_template_read())
                        }
                        PromptTemplateAction::Write { content, .. } => {
                            store.update(cx, |s, _| s.prompt_template_write(content))
                        }
                        PromptTemplateAction::Reset(_) => {
                            store.update(cx, |s, _| s.prompt_template_reset())
                        }
                        PromptTemplateAction::Open(_) => {
                            store.update(cx, |s, _| s.prompt_template_open())
                        }
                    }
                },
                cx,
            )
        });
        self.prompt_template_manager = Some(manager.clone());
        self.sync_prompt_template_manager(cx);
        manager
    }

    /// Feeds the manager the store's settled template state once per change.
    fn sync_prompt_template_manager(&mut self, cx: &mut Context<Self>) {
        let Some(loaded) = self.store.read(cx).prompt_template_loaded().cloned() else {
            return;
        };
        if loaded.id != warp_agent_core::prompt_optimize::PROMPT_OPTIMIZER_ID {
            return;
        }
        let current = (loaded.id.clone(), loaded.content.clone(), loaded.customized);
        if self.last_prompt_template_loaded.as_ref() == Some(&current) {
            return;
        }
        if let Some(manager) = &self.prompt_template_manager {
            manager.update(cx, |manager, cx| {
                manager.set_loaded(
                    warp_agent_core::prompt_optimize::PROMPT_OPTIMIZER_ID,
                    loaded.content.clone(),
                    loaded.customized,
                    cx,
                );
            });
            self.last_prompt_template_loaded = Some(current);
        }
    }

    /// The Chat defaults catalog refresh: one control beside the Harness
    /// selector, because Model, Variant and Agent are all read from the
    /// selected harness's catalog. Spins while the re-read is in flight.
    fn catalog_refresh_control(
        &self,
        fonts: &theme::FontTokens,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let harness = self.settings_buffers.harness();
        let refreshing = self.store.read(cx).models_refreshing.as_ref() == Some(&harness);
        let store = self.store.clone();
        let label = if refreshing {
            "Refreshing models, variants and agents"
        } else {
            "Refresh models, variants and agents"
        };
        let glyph = if refreshing {
            warpui_kit_core::motion::spinner(
                SharedString::from("settings-refresh-spin"),
                "icons/icon-refresh.svg",
                px(fonts.icon_small),
                theme::text_dim(),
            )
            .into_any_element()
        } else {
            crate::ui::icon(
                "icons/icon-refresh.svg",
                px(fonts.icon_small),
                theme::text_dim(),
            )
            .into_any_element()
        };
        let button = div()
            .id("settings-refresh-catalog")
            .debug_selector(|| "settings-refresh-catalog".into())
            .role(Role::Button)
            .aria_label(label)
            .h(warpui_kit_core::shell::control_height())
            .px_3()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme::line_strong())
            .when(refreshing, |button| button.opacity(0.6))
            .when(!refreshing, |button| button.cursor_pointer())
            .when(!refreshing, |button| {
                button.hover(|s| s.bg(theme::raised()))
            })
            .on_click(move |_, _, cx| {
                // a second click while the first is in flight would queue a
                // duplicate backend read
                if refreshing {
                    return;
                }
                store.update(cx, |store, cx| {
                    store.refresh_catalog(harness.clone(), cx);
                });
            })
            .child(glyph)
            .child(
                div()
                    .text_size(px(fonts.font_control))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child("Refresh"),
            );
        tip(
            button,
            "Reload models, variants and agents for the selected harness",
        )
        .into_any_element()
    }

    /// Persists the settings page: text fields land in the buffers, then the
    /// buffers parse and push into live state. Runs debounced from field
    /// keystrokes and at once from the toggles, so every mutation lands on
    /// disk without a Save press.
    fn commit_settings(&mut self, cx: &mut App) {
        let mut buffers = self.settings_buffers.clone();
        for (key, field) in &self.settings_fields {
            let text = field.read(cx).value().to_string();
            if let Some(id) = key.strip_prefix("executable-") {
                buffers.set_harness_executable(id, text);
                continue;
            }
            match key.as_str() {
                "model" => buffers.default_model = text,
                "optimizer_model" => buffers.optimizer_model = text,
                "variant" => buffers.default_variant = text,
                "agent" => buffers.default_agent = text,
                "min" => buffers.auto_allow_default_min = text,
                "max" => buffers.auto_allow_default_max = text,
                "awaymin" => buffers.auto_allow_away_min = text,
                "awaymax" => buffers.auto_allow_away_max = text,
                "idlemin" => buffers.server_idle_min = text,
                "chatsperws" => buffers.chats_per_workspace = text,
                "notifvolume" => buffers.notifications_volume = text,
                "lunchstart" => buffers.lunch_start = text,
                "lunchend" => buffers.lunch_end = text,
                "offstart" => buffers.off_hours_start = text,
                "workdaystart" => buffers.workday_start = text,
                _ => {}
            }
        }
        // The buffers are what the page shows, taken when it opened. Only what
        // the person changed on it is written; the rest stays as the live
        // settings have it by now.
        let saved = {
            let live = &self.store.read(cx).settings;
            let mut saved = buffers.rebased(&self.settings_baseline, live);
            // The live settings own the two switches the composer's shield
            // shares; the page's own click already wrote them there.
            saved.auto_allow = live.auto_allow_always.unwrap_or(true);
            saved.auto_allow_instant = live.auto_allow_instant;
            saved
        };
        self.settings_baseline = buffers;
        saved.save(&self.store, cx);
    }
}

/// Leaf renderer for a plain settings/rename input: gpui re-renders every
/// view that read an InputState during its own render, so rendering these
/// inputs from WarpWindow made each keystroke repaint the whole window —
/// sidebar and tile grid included. The owner keeps the shared InputState
/// handle for reading values; this view is only the renderer.
pub(crate) struct InputLeaf {
    state: Entity<InputState>,
    /// The prototype's `.field text`: a settings value (a path, an executable,
    /// a model) is mono, while a filter or a chat title is the UI face.
    mono: bool,
    /// A leading icon inside the box — the sidebar filter's search.
    icon: Option<&'static str>,
    /// The field sits on the title bar, so it takes the family's 32-high
    /// title-bar box (`field::title_height`) instead of a page field's 36,
    /// and carries the `Ctrl K` chip that names its chord.
    titlebar: bool,
}

impl Render for InputLeaf {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // the family's one field; the wrapper around this leaf owns the width
        let handle = self.state.read(cx).focus_handle(cx);
        let mono = self.mono;
        let titlebar = self.titlebar;
        let input = warpui_kit_core::field::input(&self.state);
        let input = if titlebar {
            input.cleanable(true)
        } else {
            input
        };
        let field = warpui_kit_core::field::boxed(
            "input-leaf",
            &handle,
            window,
            if titlebar {
                warpui_kit_core::field::title_height()
            } else {
                warpui_kit_core::shell::field_height()
            },
        )
        .when_some(self.icon, |field, path| {
            field.child(crate::ui::icon(
                path,
                px(theme::active_tokens().icon_small),
                theme::text_muted(),
            ))
        })
        .child(if mono {
            warpui_kit_core::field::mono_face(input)
        } else {
            input
        });
        let field = if titlebar {
            field.child(warpui_kit_core::field::kbd("Ctrl K"))
        } else {
            field
        };
        // a disabled field keeps the box's edge and its fill (the widget
        // already dims its own value), so it still reads as a field
        field
    }
}

// ---- the settings model picker ---------------------------------------------

/// The app's icon paths for the shared picker shell.
const PICKER_ICONS: PickerIcons = PickerIcons {
    check: "icons/icon-check.svg",
    chevron_down: "icons/icon-chevron-down.svg",
    trash: "icons/icon-trash.svg",
    refresh: "icons/icon-refresh.svg",
};

/// The settings "model" slot: a shared FilteredPicker whose pick writes the
/// model into `state`; the catalog comes from the store.
struct SettingsPickerIds {
    key: &'static str,
    trigger_label: &'static str,
    trigger_id: &'static str,
    filter_selector: &'static str,
    list_id: &'static str,
    /// The dependent field a pick clears (the Chat defaults variant), if any.
    variant_field: Option<&'static str>,
}

fn settings_model_picker(
    state: Entity<InputState>,
    store: Entity<Store>,
    harness: Entity<crate::ui::settings::HarnessChoice>,
    ids: SettingsPickerIds,
    window: &mut Window,
    cx: &mut Context<WarpWindow>,
) -> Entity<FilteredPicker> {
    let spec = PickerSpec {
        key: ids.key,
        trigger_label: ids.trigger_label,
        filter_placeholder: "Filter models",
        icons: PICKER_ICONS,
        trigger_icon: None,
        provider_badge: true,
        refresh: false,
        refresh_label: "",
        stop_trigger_mousedown: false,
        visible_rows: 10,
        selected_accent: false,
        // a settings slot floats: the model list is taller than the card and
        // must cover the rows under it, not stretch the form around itself
        overlay: true,
        anchor: OverlayAnchor::Field,
        trigger_scale: TriggerScale::Compact,
        trigger_rounded_lg: false,
        trigger_min_h: None,
        panel_chrome: PanelChrome::Menus,
        trigger_id: Some(ids.trigger_id),
        panel_id: None,
        filter_selector: Some(ids.filter_selector),
        list_id: Some(ids.list_id),
    };
    // the page that owns the field: a pick must commit through it, since
    // set_value emits no Change event for the field's subscription. Weak, so
    // the picker's callback cannot keep the window (and itself) alive.
    let page = cx.entity().downgrade();
    cx.new(|cx| {
        let data = {
            let state = state.clone();
            let store = store.clone();
            let harness = harness.clone();
            Box::new(move |filter: &str, _window: &Window, cx: &App| {
                model_data(&state, &harness, &store, filter, cx)
            }) as Box<dyn Fn(&str, &Window, &App) -> PickerData>
        };
        // a pick lands through set_value, which emits no Change event: write
        // the field, clear the variant (it belonged to the old model) and
        // commit the page here, or the pick would vanish on reopen
        let mut picker = FilteredPicker::new(
            spec,
            PickerTarget::Callback(Box::new({
                let state = state.clone();
                move |value, window, cx| {
                    state.update(cx, |state, cx| state.set_value(value, window, cx));
                    let Some(page) = page.upgrade() else {
                        return;
                    };
                    page.update(cx, |this, cx| {
                        if let Some(field_key) = ids.variant_field {
                            let variant = this
                                .settings_fields
                                .iter()
                                .find(|(key, _)| key == field_key)
                                .map(|(_, field)| field.clone());
                            if let Some(variant) = variant {
                                variant.update(cx, |state, cx| state.set_value("", window, cx));
                            }
                        }
                        this.commit_settings(cx);
                        cx.notify();
                    });
                }
            })),
            data,
            window,
            cx,
        );
        picker.observe_entity(&store, cx);
        picker.observe_entity(&state, cx);
        picker.observe_entity(&harness, cx);
        picker
    })
}

/// One render's worth of the model catalog: the server-default row, provider
/// groups and the filtered, deduped models.
fn model_data(
    state: &Entity<InputState>,
    harness: &Entity<crate::ui::settings::HarnessChoice>,
    store: &Entity<Store>,
    filter: &str,
    cx: &App,
) -> PickerData {
    let fonts = store.read(cx).fonts;
    let accent = store.read(cx).accent.accent;
    let selected = state.read(cx).value().trim().to_string();
    let harness = harness.read(cx).0.clone();
    let refreshing = store.read(cx).models_refreshing.as_ref() == Some(&harness);
    let filter = filter.to_lowercase();
    let mut models: Vec<String> = store
        .read(cx)
        .model_keys_for(&harness)
        .into_iter()
        .filter(|model| {
            let model = model.trim();
            !model.is_empty()
                && !model.starts_with('(')
                && (filter.is_empty() || model.to_lowercase().contains(&filter))
        })
        .collect();
    // one lowercase allocation per model, not per comparison
    models.sort_by_cached_key(|model| (model_provider(model).to_lowercase(), model.to_lowercase()));
    models.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

    let mut rows = Vec::with_capacity(models.len() + 4);
    rows.push(PickerRow::Item(PickerItem {
        id: "model-default".into(),
        selector: "model-default".into(),
        value: String::new(),
        label: "Server default".to_string(),
        selected: selected.is_empty(),
        muted: false,
        trailing_delete: None,
    }));
    if models.is_empty() {
        rows.push(PickerRow::Message {
            id: "model-message".into(),
            label: if crate::harness::attached(&harness) {
                format!(
                    "No {} models yet. Refresh once the service is available.",
                    crate::harness::label(&harness)
                )
            } else {
                "No models yet. Start a workspace or refresh.".to_string()
            },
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
                selected: model.eq_ignore_ascii_case(&selected),
                muted: false,
                trailing_delete: None,
            }));
        }
    }

    PickerData {
        body: PickerBody::Rows(rows),
        selected: Selection {
            badge: (!model_provider(&selected).is_empty())
                .then(|| model_provider(&selected).to_string()),
            label: if selected.is_empty() {
                "Server default".to_string()
            } else {
                model_name(&selected).to_string()
            },
            value: selected,
        },
        footer: None,
        fonts,
        accent,
        show_tooltips: false,
        refreshing,
    }
}

/// The settings "variant" slot: the selected model's variants (as the
/// catalog reports them), written straight into the hidden variant field.
/// The settings "agent" slot: the presets the running harness reports, written
/// into the hidden agent field.
///
/// The row used to be a bare text box while the composer offered a real picker
/// over `store.agents`, so the one page that sets the *default* for every new
/// chat made the user type a preset name from memory.
fn settings_agent_picker(
    state: Entity<InputState>,
    store: Entity<Store>,
    window: &mut Window,
    cx: &mut Context<WarpWindow>,
) -> Entity<FilteredPicker> {
    let spec = PickerSpec {
        key: "agent",
        trigger_label: "Agent",
        filter_placeholder: "Filter agents",
        icons: PICKER_ICONS,
        trigger_icon: None,
        provider_badge: false,
        // the Chat defaults Harness row owns the one catalog refresh
        refresh: false,
        refresh_label: "",
        stop_trigger_mousedown: false,
        visible_rows: 10,
        selected_accent: false,
        overlay: true,
        anchor: OverlayAnchor::Field,
        trigger_scale: TriggerScale::Compact,
        trigger_rounded_lg: false,
        trigger_min_h: None,
        panel_chrome: PanelChrome::Menus,
        trigger_id: Some("agent-dd-toggle"),
        panel_id: None,
        filter_selector: Some("agent-dd-filter"),
        list_id: Some("agent-dd-list"),
    };
    let page = cx.entity().downgrade();
    cx.new(|cx| {
        let data = {
            let state = state.clone();
            let store = store.clone();
            Box::new(move |filter: &str, _window: &Window, cx: &App| {
                agent_data(&state, &store, filter, cx)
            }) as Box<dyn Fn(&str, &Window, &App) -> PickerData>
        };
        let mut picker = FilteredPicker::new(
            spec,
            PickerTarget::Callback(Box::new({
                let state = state.clone();
                move |value, window, cx| {
                    state.update(cx, |state, cx| state.set_value(value, window, cx));
                    let Some(page) = page.upgrade() else {
                        return;
                    };
                    page.update(cx, |this, cx| {
                        this.commit_settings(cx);
                        cx.notify();
                    });
                }
            })),
            data,
            window,
            cx,
        );
        picker.observe_entity(&store, cx);
        picker.observe_entity(&state, cx);
        picker
    })
}

/// One render's worth of the Agent picker: the "default build" sentinel, then
/// every preset the running harness reports.
fn agent_data(
    state: &Entity<InputState>,
    store: &Entity<Store>,
    filter: &str,
    cx: &App,
) -> PickerData {
    let selected = state.read(cx).value().trim().to_string();
    let filter = filter.to_lowercase();
    let store = store.read(cx);
    let fonts = store.fonts;
    let accent = store.accent;
    let rows: Vec<PickerRow> = store
        .agents
        .iter()
        .filter(|agent| filter.is_empty() || agent.to_lowercase().contains(&filter))
        .map(|agent| {
            PickerRow::Item(PickerItem {
                id: format!("agent-{agent}"),
                selector: format!("agent-{agent}"),
                value: agent.clone(),
                label: agent.clone(),
                selected: agent.eq_ignore_ascii_case(&selected),
                muted: agent.starts_with('('),
                trailing_delete: None,
            })
        })
        .collect();

    PickerData {
        body: PickerBody::Rows(rows),
        selected: Selection {
            badge: None,
            label: if selected.is_empty() {
                "Server default".to_string()
            } else {
                selected.clone()
            },
            value: selected,
        },
        footer: None,
        fonts,
        accent: accent.accent,
        show_tooltips: false,
        refreshing: store.models_refreshing.is_some(),
    }
}

fn settings_variant_picker(
    state: Entity<InputState>,
    model: Entity<InputState>,
    store: Entity<Store>,
    harness: Entity<crate::ui::settings::HarnessChoice>,
    window: &mut Window,
    cx: &mut Context<WarpWindow>,
) -> Entity<FilteredPicker> {
    let spec = PickerSpec {
        key: "variant",
        trigger_label: "Variant",
        filter_placeholder: "Filter variants",
        icons: PICKER_ICONS,
        trigger_icon: None,
        provider_badge: false,
        // a catalog read before the backend knew its efforts (or replayed
        // from the cache) would otherwise dead-end on "no variants"; the
        // Harness row's refresh re-reads it
        refresh: false,
        refresh_label: "",
        stop_trigger_mousedown: false,
        visible_rows: 10,
        selected_accent: false,
        // a settings slot floats: the list covers the rows under it instead
        // of stretching the form around itself
        overlay: true,
        anchor: OverlayAnchor::Field,
        trigger_scale: TriggerScale::Compact,
        trigger_rounded_lg: false,
        trigger_min_h: None,
        panel_chrome: PanelChrome::Menus,
        trigger_id: Some("variant-dd-toggle"),
        panel_id: None,
        filter_selector: Some("variant-dd-filter"),
        list_id: Some("variant-dd-list"),
    };
    // the page that owns the field: a pick must commit through it, since
    // set_value emits no Change event for the field's subscription. Weak, so
    // the picker's callback cannot keep the window (and itself) alive.
    let page = cx.entity().downgrade();
    cx.new(|cx| {
        let data = {
            let state = state.clone();
            let model = model.clone();
            let store = store.clone();
            let harness = harness.clone();
            Box::new(move |filter: &str, _window: &Window, cx: &App| {
                variant_data(&state, &model, &harness, &store, filter, cx)
            }) as Box<dyn Fn(&str, &Window, &App) -> PickerData>
        };
        // a pick lands through set_value, which emits no Change event: write
        // the field and commit the page here, or the pick would vanish on
        // reopen
        let mut picker = FilteredPicker::new(
            spec,
            PickerTarget::Callback(Box::new({
                let state = state.clone();
                move |value, window, cx| {
                    state.update(cx, |state, cx| state.set_value(value, window, cx));
                    let Some(page) = page.upgrade() else {
                        return;
                    };
                    page.update(cx, |this, cx| {
                        this.commit_settings(cx);
                        cx.notify();
                    });
                }
            })),
            data,
            window,
            cx,
        );
        picker.observe_entity(&store, cx);
        picker.observe_entity(&state, cx);
        picker.observe_entity(&model, cx);
        picker.observe_entity(&harness, cx);
        picker
    })
}

/// One render's worth of the Variant picker: the "Default" row, then the
/// selected model's variants, or a message saying why there are none.
fn variant_data(
    state: &Entity<InputState>,
    model: &Entity<InputState>,
    harness: &Entity<crate::ui::settings::HarnessChoice>,
    store: &Entity<Store>,
    filter: &str,
    cx: &App,
) -> PickerData {
    let model = model.read(cx).value().trim().to_string();
    let selected = state.read(cx).value().trim().to_string();
    let harness = harness.read(cx).0.clone();
    let filter = filter.to_lowercase();
    let store = store.read(cx);
    let variants: Vec<String> = store
        .variants_for(&harness, &model)
        .into_iter()
        .filter(|variant| filter.is_empty() || variant.to_lowercase().contains(&filter))
        .collect();
    // an empty list means "no tiers" only once the backend has answered:
    // until then it means "not read yet", which a refresh can fix
    let live = store.models_are_live(&harness);
    let refreshing = store.models_refreshing.as_ref() == Some(&harness);
    let fonts = store.fonts;
    let accent = store.accent.accent;

    PickerData {
        body: PickerBody::Rows(variant_rows(
            &model,
            &variants,
            &selected,
            live,
            crate::harness::label(&harness),
        )),
        selected: Selection {
            badge: None,
            label: if selected.is_empty() {
                "Default".to_string()
            } else {
                selected.clone()
            },
            value: selected,
        },
        footer: None,
        fonts,
        accent,
        show_tooltips: false,
        refreshing,
    }
}

/// The rows under the Variant filter. An empty model says what to pick first;
/// a model with no tiers says so instead of showing an empty list. While the
/// harness's catalog is still the cache's, the message names the refresh
/// instead — its empty list is not evidence that the model has no tiers.
fn variant_rows(
    model: &str,
    variants: &[String],
    selected: &str,
    live: bool,
    harness_label: &str,
) -> Vec<PickerRow> {
    let mut rows = Vec::with_capacity(variants.len() + 2);
    rows.push(PickerRow::Item(PickerItem {
        id: "variant-row-default".into(),
        selector: "variant-row-default".into(),
        value: String::new(),
        label: "Default".to_string(),
        selected: selected.is_empty(),
        muted: false,
        trailing_delete: None,
    }));
    if model.is_empty() {
        rows.push(PickerRow::Message {
            id: "variant-message-pick-model".into(),
            label: "Pick a model to see its variants.".to_string(),
        });
    } else if variants.is_empty() {
        rows.push(PickerRow::Message {
            id: "variant-message-empty".into(),
            label: if live {
                "This model reports no variants.".to_string()
            } else {
                format!(
                    "No {} variants yet — refresh once it reports its models.",
                    harness_label
                )
            },
        });
    } else {
        for variant in variants {
            rows.push(PickerRow::Item(PickerItem {
                id: format!("variant-row-{variant}"),
                selector: format!("variant-row-{variant}"),
                value: variant.clone(),
                label: variant.clone(),
                selected: variant.eq_ignore_ascii_case(selected),
                muted: false,
                trailing_delete: None,
            }));
        }
    }
    rows
}

#[cfg(test)]
mod scope_tests {
    use super::{SidebarScope, chat_in_scope, visible_chats, workspace_in_scope};
    use crate::settings::{DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE, WorkspaceState};
    use crate::store::{SessionItem, WorkspaceItem};
    fn chat(id: &str, running: bool) -> SessionItem {
        SessionItem {
            id: id.into(),
            title: id.into(),
            updated_ms: 0,
            created_ms: 0,
            is_pinned: false,
            is_selected: false,
            is_running: running,
            is_editing: false,
            draft_title: String::new(),
        }
    }

    fn workspace(path: &str, favorite: bool, chats: Vec<SessionItem>) -> WorkspaceItem {
        WorkspaceItem {
            state: WorkspaceState {
                path: path.into(),
                ..Default::default()
            },
            name: path.rsplit('/').next().unwrap_or(path).into(),
            is_running: false,
            is_selected: false,
            is_favorite: favorite,
            chats,
        }
    }

    #[test]
    fn all_shows_only_the_newest_chats_per_workspace() {
        let limit = DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE as usize;
        let chats: Vec<SessionItem> = (0..limit + 5)
            .map(|ix| chat(&format!("chat-{ix}"), false))
            .collect();

        let shown = visible_chats(&chats, limit, "");

        let expected_last = format!("chat-{}", limit - 1);
        assert_eq!(shown.len(), limit);
        assert_eq!(shown.first().map(|c| c.id.as_str()), Some("chat-0"));
        assert_eq!(
            shown.last().map(|c| c.id.as_str()),
            Some(expected_last.as_str()),
            "the store's pinned-then-recent order is kept, truncated"
        );
    }

    /// A filter that is typing lifts the cap: a matching title older than the
    /// twenty newest has to be reachable, which is the failure this pins.
    #[test]
    fn a_typed_filter_lifts_the_cap() {
        let limit = DEFAULT_SIDEBAR_CHATS_PER_WORKSPACE as usize;
        let chats: Vec<SessionItem> = (0..limit + 5)
            .map(|ix| chat(&format!("chat-{ix}"), false))
            .collect();

        let shown = visible_chats(&chats, limit, "chat-");

        assert_eq!(shown.len(), chats.len(), "the filter shows every chat");
        assert_eq!(
            shown.last().map(|c| c.id.as_str()),
            Some(format!("chat-{}", limit + 4).as_str()),
            "the oldest chat is reachable"
        );
    }

    #[test]
    fn each_scope_keeps_its_own_chats() {
        let plain = chat("plain", false);
        let running = chat("running", true);

        assert!(chat_in_scope(&plain, SidebarScope::All, false));
        assert!(!chat_in_scope(&plain, SidebarScope::NeedsYou, false));

        assert!(chat_in_scope(&plain, SidebarScope::NeedsYou, true));
        assert!(!chat_in_scope(&running, SidebarScope::NeedsYou, false));

        // favorites are workspace-level: every chat of a favorite workspace
        // belongs to that scope
        assert!(chat_in_scope(&plain, SidebarScope::Favorites, false));
        assert!(chat_in_scope(&running, SidebarScope::Favorites, false));

        assert!(chat_in_scope(&running, SidebarScope::Running, false));
        assert!(!chat_in_scope(&plain, SidebarScope::Running, false));
    }

    #[test]
    fn favorites_keep_a_starred_workspace_without_matching_chats() {
        let starred = workspace("/tmp/starred", true, vec![chat("plain", false)]);
        let other = workspace("/tmp/other", false, vec![chat("plain", false)]);

        assert!(workspace_in_scope(&starred, SidebarScope::Favorites, 0));
        // a chat-level match no longer pulls a non-favorite workspace in
        assert!(!workspace_in_scope(&other, SidebarScope::Favorites, 1));
    }

    #[test]
    fn attention_and_running_keep_only_parents_with_matches() {
        let waiting = workspace("/tmp/waiting", false, vec![chat("waiting", false)]);
        let idle = workspace("/tmp/idle", false, vec![chat("idle", false)]);

        assert!(workspace_in_scope(&waiting, SidebarScope::NeedsYou, 1));
        assert!(!workspace_in_scope(&idle, SidebarScope::NeedsYou, 0));
        assert!(workspace_in_scope(&waiting, SidebarScope::Running, 1));
        assert!(!workspace_in_scope(&idle, SidebarScope::Running, 0));
        assert!(workspace_in_scope(&idle, SidebarScope::All, 0));
    }
}
#[cfg(test)]
mod summary_tests {
    use super::summary_words;

    /// The shape a fresh install shows. `"0 open"` was the whole line, and it
    /// reads as a pane that failed rather than one with nothing in it yet.
    #[test]
    fn an_empty_store_says_so_instead_of_counting_zero() {
        assert_eq!(summary_words(0, 0, 0), vec!["No chats yet".to_string()]);
    }

    /// The three-part shape: attention first because a person has to act on
    /// it, then what is moving, then what is open.
    #[test]
    fn the_counts_lead_with_attention_and_separate_with_a_dot() {
        assert_eq!(
            summary_words(2, 1, 4),
            vec![
                "2 need attention".to_string(),
                "1 running".to_string(),
                "4 open".to_string()
            ]
        );
        assert_eq!(
            summary_words(1, 0, 3),
            vec!["1 needs attention".to_string(), "3 open".to_string()]
        );
    }

    /// A zero part is dropped, not printed: `"0 open · 2 running"` describes
    /// neither state, and the counts that are real carry the line.
    #[test]
    fn a_zero_part_is_left_out() {
        assert_eq!(summary_words(0, 2, 0), vec!["2 running".to_string()]);
        assert_eq!(summary_words(0, 0, 3), vec!["3 open".to_string()]);
        assert_eq!(
            summary_words(1, 0, 0),
            vec!["1 needs attention".to_string()]
        );
    }
}

#[cfg(test)]
mod harness_tests {
    use super::harness_choices;
    use crate::harness::HarnessId;

    /// The regression this pins: a display label ("opencode v2") used as the
    /// choice key made every click select opencode, and the opencode-v2 button
    /// never rendered as selected.
    #[test]
    fn the_harness_choice_keys_are_wire_ids_and_exactly_one_is_selected() {
        for (current, expected) in [
            (HarnessId::from("opencode"), "opencode"),
            (HarnessId::from("opencode-v2"), "opencode-v2"),
        ] {
            let choices = harness_choices(
                current.clone(),
                &[HarnessId::from("opencode"), HarnessId::from("opencode-v2")],
            );
            assert_eq!(choices.len(), 2);
            let selected: Vec<&str> = choices
                .iter()
                .filter(|choice| choice.selected)
                .map(|choice| choice.key.as_ref())
                .collect();
            assert_eq!(selected, [expected], "current = {current:?}");

            let v2 = choices
                .iter()
                .find(|choice| choice.key == "opencode-v2")
                .expect("the opencode-v2 choice is keyed by its wire id");
            assert_eq!(v2.label.as_ref(), "opencode v2");
            // the display label is not a wire id: a past regression compared
            // against "opencode v2" and could never select the harness
            assert_eq!(HarnessId::from_wire("opencode v2"), None);
        }
    }
}

#[cfg(test)]
mod variant_rows_tests {
    use super::{PickerRow, variant_rows};

    fn labels(rows: &[PickerRow]) -> Vec<String> {
        rows.iter()
            .filter_map(|row| match row {
                PickerRow::Item(item) => Some(item.label.clone()),
                _ => None,
            })
            .collect()
    }

    fn message(rows: &[PickerRow]) -> Option<&str> {
        rows.iter().find_map(|row| match row {
            PickerRow::Message { label, .. } => Some(label.as_str()),
            _ => None,
        })
    }

    #[test]
    fn an_empty_model_asks_for_one_instead_of_listing_nothing() {
        let rows = variant_rows("", &[], "", true, "opencode v2");
        assert_eq!(labels(&rows), ["Default"]);
        assert_eq!(message(&rows), Some("Pick a model to see its variants."));
    }

    #[test]
    fn a_model_without_tiers_explains_the_empty_list() {
        let rows = variant_rows("zai/glm", &[], "", true, "opencode v2");
        assert_eq!(labels(&rows), ["Default"]);
        assert_eq!(message(&rows), Some("This model reports no variants."));
    }

    /// A cached catalog's empty list is not evidence: the picker names the
    /// refresh instead of claiming the model has no tiers.
    #[test]
    fn an_unread_catalog_points_at_the_refresh() {
        let rows = variant_rows("zai/glm", &[], "", false, "opencode v2");
        assert_eq!(
            message(&rows),
            Some("No opencode v2 variants yet — refresh once it reports its models.")
        );
    }

    #[test]
    fn the_models_variants_follow_default_and_the_saved_pick_is_selected() {
        let rows = variant_rows(
            "zai/glm",
            &["low".into(), "max".into()],
            "max",
            true,
            "opencode v2",
        );
        assert_eq!(labels(&rows), ["Default", "low", "max"]);
        assert_eq!(message(&rows), None);
        let selected: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                PickerRow::Item(item) if item.selected => Some(item.value.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(selected, ["max"], "Default is not selected once a tier is");
    }
}
