# Sidebar: a folder-plus for “Add workspace folder”

How the Workspaces header's add control changed its glyph, and why. The 16 px
verdicts below were measured: every candidate was rasterised onto the sidebar's
own `#1a1a1a` at 16 px and read back at 7×, not judged from geometry alone.

## Problem Statement

**HMW:** How might we make the Workspaces header's add control read as *add a
folder*, when the app already reserves `+` for *new chat*?

The app writes that rule down itself: `src/ui/tile.rs:5627` — *"a clip, not a
plus: '+' is the app's new chat"*. The sidebar honours it three times over:
`tasks-new`, `ws-new` (folder rows) and `worktree-new` all draw
`icons/icon-plus.svg`. The fourth button in the same right-hand column, the
Workspaces section label's add control (`src/ui/window.rs:3126-3168`), draws the
same glyph but opens a folder picker. Four identical buttons; one has a
different verb.

The cost: someone scanning the column cannot tell which `+` adds a folder
without hovering for the tooltip. It is a small tax, and it is paid by the
person who adds folders rarely — exactly the person who needs the cue.

## Recommended Direction

One new app-local asset, `assets/icons/icon-folder-plus.svg`: the same folder
outline the rows already use, with the plus centred in its body. One call site
swaps to it; nothing else moves.

The button keeps its whole box — `p_1`, `fonts.icon_small`,
`theme::text_dim()`, its tooltip and `debug_selector("add-workspace")`. The only
line that changes is the path at `src/ui/window.rs:3162`.

Because the glyph repeats the folder the rows already lead with, it inherits
that vocabulary instead of inventing a second one; what says *add* is the action
column and its hover surface.

### Why this glyph — what 16 px settled

| Candidate | Verdict at 16 px |
|---|---|
| folder + plus centred | reads — the winner; the plus keeps ~2 px of air to each wall |
| folder + plus in the lower-right corner | the plus merges with the bottom wall; reads as a *damaged* folder |
| folder + plus upper-right | crowds the flap; two marks fight in a 13×9 px body |
| plain `+` (today) | crisp, but says the wrong verb |

Two rejections are measurement, not taste: `tests/icon_geometry_probe.rs:1-15`
already records the rule they break — at 16 px a glyph survives on *"a few
strokes with air between them"* and dies when the strokes crowd. The corner
variants are precisely that crowding.

## Key Assumptions to Validate

- [ ] **Legible at 16 px on every palette ramp**, at 1.0/1.25/1.5 device
      scale. The folder stroke is 1.27 px at 16 px — the thinnest ink in that
      column — so it is the first thing a fractional scale turns to mush.
      Rasterise against the real palette and look;
      `icon_geometry_probe.rs:202-214` pins only the weight, not legibility.
      *(Default ramp at 1.0 is confirmed in the real window; the other ramps and
      the fractional scales are still unchecked.)*
- [ ] **The glyph alone says add-folder** without its tooltip — one look at the
      real row. The only valid judge is the person who uses it.
- [x] **Box parity holds** — `tests/worktree_probe.rs:519-556` pins the add
      button's box to the Tasks and worktree `+`; the swap must leave that probe
      passing untouched.
- [x] **The asset resolves** — `KitBackedAssets` falls back silently (app →
      family → gpui-kit), so a wrong path draws an *empty button*, not an error.
      Adding the name to `GLYPHS` in `icon_geometry_probe.rs` turns a missing or
      mis-weighted file red.

## MVP Scope

**In:** the SVG (24 viewBox, `stroke="currentColor"`, `stroke-width="1.9"`,
round caps and joins); the path swap at `window.rs:3162`; the glyph appended to
the probe's weight list. Nothing else.

**Out:** the other three `+`, the empty-state hint, the kit, text labels, hover
behaviour.

## Not Doing (and Why)

- **Corner badge / upper-right plus** — both die at 16 px; the badge reads as
  damage. Measured, not argued.
- **A chat glyph on the new-chat buttons** — the honest end state of the
  vocabulary split, but three call sites, the rows' hover cluster and the probes
  move with it. The folder shape already removes the ambiguity on its own, so
  this is expensive *now*; revisit only if the column still confuses after the
  swap.
- **Sharing the glyph with Warp Station / Flow** — a cross-app contract change
  in the same commit; the family has no folder-plus today and neither sibling
  has asked for one.
- **The word "Add"** — breaks the 24 px box the column is built on, and the label
  row has no width to spare.
- **Hover-only reveal** — on a fresh install this button is the only add-folder
  affordance; hiding it hides the app's first useful action.
- **A knocked-out plus in a filled folder** — legible at 16 px, but a solid body
  is the exact shape `icon_geometry_probe.rs` was written to stop.

## Open Questions

- Now that the glyph reads as a folder, does it want a hover lift (dim →
  muted), or does the `raised()` surface carry it?
- Should the tooltip tighten from "Add a workspace folder" to "Add folder", to
  match the glyph's economy?

## Outcome

Implemented 2026-12-09, as D1 and nothing else.

- `assets/icons/icon-folder-plus.svg` — the rows' own folder outline plus a
  centred cross, `stroke="currentColor"` at 1.9, so `icon()` tints it like every
  neighbour.
- `src/ui/window.rs:3161` — the add-folder button draws it. Box, size, colour,
  tooltip and `debug_selector("add-workspace")` are unchanged; so is the
  section label's right-hand column.
- `tests/icon_geometry_probe.rs` — the glyph joins `GLYPHS`, so a missing file
  or a drifted weight turns the build red.

Verification: `cargo test -p warp-agent` green, including the box-parity
assertions in `tests/worktree_probe.rs` that passed without an edit. Looked at
in the real window at 16 px on the default palette: the folder reads as a
folder beside the Tasks `+`, and its plus keeps its air at 1.0 scale. The other
palette ramps and the fractional scales remain the open risk named above.
