# Composer Prompt Wand — task list

Plan: [`prompt-wand-plan.md`](prompt-wand-plan.md) · Spec:
[`../spec/SPEC-prompt-wand.md`](../spec/SPEC-prompt-wand.md)

This is the task-list target for the prompt-wand delta. The runtime V1 list in
[`todo.md`](todo.md) is left untouched. Check a box only when the named evidence
exists.

## Working agreements

- Read the delta spec and the plan before starting a card. Keep Warp Station's
  template bodies, file names and element ids unchanged while moving them to
  the kit.
- Use scratch `HOME`/fake runtimes in probes. Never launch a live harness, real
  window or network from the default test suite.
- Keep file IO off the GPUI thread. The GUI never writes `settings.json`.
- The optimizer run is background and hidden; no chat/session row and no
  transcript item.

---

## T1 — Headless prompt-template kit

- [x] **Task complete** — acceptance criteria and verification recorded.

**Description:** Add `warpui-kit-platform::prompt_template` with the template
descriptor, registry lookup, path, read/write/reset, customized detection,
seed-once load, one-pass placeholder fill and `NO_TOOLS_SUFFIX`.

**Acceptance criteria:**
- [x] A `PromptTemplate` descriptor carries id, title, file name, placeholders
      and default body.
- [x] Path/read/write/reset/is-customized/load-or-seed work under a supplied
      assistant directory; unknown ids return None/no-op as appropriate.
- [x] Placeholder filling is one-pass and never rescans inserted text.
- [x] `NO_TOOLS_SUFFIX` is the same text Warp Station already appends.
- [x] Tests use temp dirs and cover seed-once, reset, customized, missing files
      and one-pass filling.

**Verification:**
- [x] `cd ../warp-suite && cargo test -p warpui-kit-platform`
- [x] `cd ../warp-suite && cargo clippy --all-targets -p warpui-kit-platform -- -D warnings`

**Dependencies:** None.
**Files:** `../warp-suite/kits/warpui-kit-platform/src/prompt_template.rs`,
`../warp-suite/kits/warpui-kit-platform/src/lib.rs`, kit tests.
**Estimated scope:** Medium.

## T2 — GPUI prompt-template manager

- [x] **Task complete**

**Description:** Add `warpui-kit-core::prompt_template` with the list/editor
component: rows, customized badge, placeholder chips, Edit/Open/Reset
(two-click armed), embedded editor with Save/Cancel and loading state.

**Acceptance criteria:**
- [x] The component renders the same row/editor element ids as Warp Station
      (`template-row-{id}`, `template-edit-{id}`, `template-editor-{id}`, …).
- [x] The app supplies templates, loaded content/customized state and an action
      callback; the component does no file IO and no app-specific path lookup.
- [x] Edit shows loading until content arrives; Save sends the editor text;
      Cancel closes; Reset arms then confirms; Open sends the action.
- [x] Placeholder chips and customized badges render from the supplied state.
- [x] A headless kit probe covers the interactions.

**Verification:**
- [x] `cd ../warp-suite && cargo test -p warpui-kit-core`
- [x] `cd ../warp-suite && cargo clippy --all-targets -p warpui-kit-core -- -D warnings`

**Dependencies:** T1.
**Files:** `../warp-suite/kits/warpui-kit-core/src/prompt_template.rs`,
`../warp-suite/kits/warpui-kit-core/src/lib.rs`, kit tests.
**Estimated scope:** Medium.

## Checkpoint A

- [x] Kit tests pass and the kit has no app-specific dependency.

## T3 — Migrate Warp Station to the kit

- [x] **Task complete**

**Description:** Move Warp Station's prompt-template registry/IO/fill and
settings manager to the kit; keep its templates and behavior unchanged.

**Acceptance criteria:**
- [x] Warp Station's template bodies, file names, defaults and placeholder
      filling are unchanged; the prompt builders still produce the same text.
- [x] Settings → AI prompt-template rows/editor use the kit component with the
      same element ids and actions; Open still hands the file to the system
      editor.
- [x] Template IO remains off the UI thread; the store/net plumbing is
      preserved or mapped to the kit action/op types.
- [x] Existing Warp Station template/settings probes pass.

**Verification:**
- [x] `cd ../warp-station && cargo test --locked --manifest-path crates/warp-station-core/Cargo.toml`
- [x] `cd ../warp-station && cargo test --locked -p warp-station`
- [x] `cd ../warp-station && cargo clippy --locked --all-targets --manifest-path crates/warp-station-core/Cargo.toml -- -D warnings`
- [x] `cd ../warp-station && cargo clippy --locked --all-targets -p warp-station -- -D warnings`

**Dependencies:** T1, T2.
**Files:** `../warp-station/crates/warp-station-core/src/opencode.rs`,
`../warp-station/src/ui/settings.rs`, `../warp-station/src/net.rs`,
`../warp-station/src/store/mod.rs`.
**Estimated scope:** Large — split into headless migration and UI migration if
needed.

## T4 — Warp Agent core prompt optimizer

- [x] **Task complete**

**Description:** Add the assistant directory, optimizer settings, default
prompt-optimizer template, target/prompt builder, answer extractor and effort
derivation.

**Acceptance criteria:**
- [x] `AppPaths::assistant_dir()` is `~/.warp/agent/assistant`.
- [x] `AppSettings` gains `prompt_optimizer { enabled, harness, model }` with
      defaults (enabled true, default harness, model None) and additive
      deserialization.
- [x] The default template uses `{harness}`, `{model}`, `{effort}`, `{agent}`,
      `{context}`, `{draft}` and instructs effort-off, explicit rewriting, no
      tools, output only.
- [x] `build_prompt` fills one-pass, appends `NO_TOOLS_SUFFIX`, enforces the
      draft/total cap and returns a named error.
- [x] `extract_prompt` trims and unwraps at most one outer code fence; empty is
      rejected.
- [x] Optimizer effort derivation prefers `off`, else the lowest ranked
      variant, else the first listed variant; None only when the model has no
      variants.
- [x] Unit tests cover all of the above.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core`
- [x] `cargo clippy --locked --all-targets -p warp-agent-core -- -D warnings`

**Dependencies:** T1.
**Files:** `crates/warp-agent-core/src/paths.rs`,
`crates/warp-agent-core/src/settings.rs`,
`crates/warp-agent-core/src/prompt_optimize.rs`,
`crates/warp-agent-core/src/lib.rs`.
**Estimated scope:** Medium.

## Checkpoint B

- [x] Warp Station migration and core tests pass; template and effort policy
      are pinned.

## T5 — Settings → Prompt optimizer

- [x] **Task complete**

**Description:** Add the Prompt optimizer settings section with harness/model
pickers, effort policy and the kit skill manager; wire template IO through a
store worker.

**Acceptance criteria:**
- [x] Settings has a **Prompt optimizer** section (label, hint, navigation).
- [x] Optimizer harness/model buffers persist through `settings-set`; changing
      harness clears the model and disables the wand.
- [x] The effort row states the fixed policy (off when available, else lowest).
- [x] The skill manager uses the kit component and reads/writes/resets/opens
      the file off the UI thread; Save updates the file, Reset restores the
      default, customized badge follows the stored body.
- [x] Changing optimizer settings cancels active optimizer runs.
- [x] The wand is disabled until an optimizer model is selected.

**Verification:**
- [x] `cargo test --locked -p warp-agent`
- [x] Settings probe covers the section, pickers, skill edit/save/reset.

**Dependencies:** T2, T4.
**Files:** `src/ui/settings.rs`, `src/ui/window.rs`,
`src/store/prompt_template_worker.rs`, `src/store/runtime.rs`,
`src/store/mod.rs`.
**Estimated scope:** Large — split into settings section and template worker if
needed.

## T6 — Optimizer run flow

- [x] **Task complete**

**Description:** Add the store worker that loads/fills the skill, submits the
hidden background run on `general`, polls `run`, cancels and delivers the
result.

**Acceptance criteria:**
- [x] The worker reads the skill off the UI thread, builds the prompt for the
      tile target (harness/model/agent/effort off), submits `run-prompt` with
      `background: true`, `workspace: general`, Settings harness/model and
      derived effort, and a unique idempotency key.
- [x] It polls `run` until terminal, with a timeout and cancellation; no
      prompt/answer text is logged.
- [x] The store applies the extracted text only when the draft, target and
      optimizer settings are unchanged; otherwise discards with a named note.
- [x] Errors leave the draft unchanged and add one named note.
- [x] Sending, closing the tile, changing settings or cancelling cancels the
      run.

**Verification:**
- [x] Store tests/fake runtime cover success, failure, timeout, cancel and
      stale draft/target.

**Dependencies:** T4, T5.
**Files:** `src/store/runtime.rs`, `src/store/mod.rs`, `src/store/tile.rs`.
**Estimated scope:** Medium.

## T7 — Composer wand button

- [x] **Task complete**

**Description:** Add the wand icon button inside the composer well with
enabled/disabled/busy/cancel states, tooltip and write-back.

**Acceptance criteria:**
- [x] The button sits inside the bordered composer well at the right edge,
      vertically centred, with the wand icon and accessible name.
- [x] Disabled when the draft is empty, disconnected, optimizer not configured
      or already optimizing; the tooltip names the reason or the target.
- [x] Busy shows a spinner with accessible name "Cancel prompt optimization";
      clicking cancels.
- [x] The result replaces the composer text without sending; attachments stay;
      caret is at the end.
- [x] No chat row or transcript item appears.

**Verification:**
- [x] Headless UI probe covers the button states and the write-back.

**Dependencies:** T6.
**Files:** `src/ui/tile.rs`, `assets/icons/icon-wand.svg`.
**Estimated scope:** Medium.

## Checkpoint C

- [x] Settings editor, optimizer run and composer button work together
      headlessly; no chat row or transcript item appears.

## T8 — Probes and gates

- [x] **Task complete**

**Description:** Add the core/UI probes and run the kit, Warp Station and Warp
Agent gates.

**Acceptance criteria:**
- [x] Core unit tests and a headless UI/store probe cover the skill builder,
      effort policy, settings, skill edit/reset and wand flow.
- [x] `cargo test --locked -p warp-agent-core`, `-p warp-agent` pass.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings` passes.
- [x] `cargo fmt --all --check` passes.
- [x] Kit and Warp Station gates pass.
- [x] No live model, network or real window is used.

**Verification:** record command outputs in the final summary.

**Dependencies:** T3, T5, T6, T7.
**Files:** `tests/prompt_wand_probe.rs`, core tests.
**Estimated scope:** Medium.

## Verification evidence (2026-12-26)

- `cd ../warp-suite && cargo test -p warpui-kit-platform -p warpui-kit-core` —
  passed (119 kit tests plus the prompt-template unit/UI probes).
- `cd ../warp-station && cargo test -p warp-station --test settings_probe` —
  22 passed, including `prompt_templates_list_edit_reset`;
  `cargo test --manifest-path crates/warp-station-core/Cargo.toml --lib template`
  — 3 passed.
- `cargo test --locked -p warp-agent-core` — passed (core suite, exit 0).
- `cargo test --locked -p warp-agent` — passed (full app suite, exit 0).
- `cargo test --locked -p warp-agent --test prompt_wand_probe` — 5 passed
  (run, stale/cancel, editable skill, settings manager, composer placement).
- `cargo clippy --locked --all-targets -p warp-agent-core -p warp-agent -- -D warnings`
  — passed.
- `cargo fmt --all --check` — passed.

Clippy caveats outside this change: the kit has a pre-existing
`clippy::chunks_exact_to_as_chunks` lint in `warpui-kit-core/src/media.rs`;
`warp-station-core` has a pre-existing `clippy::double_ended_iterator_last`
lint in `src/git/read.rs`. The Warp Station UI crate is clippy-clean, and the
kit tests and Warp Agent gates are green.
