# Implementation Plan: Composer Prompt Wand — V1

Source spec: [`spec/SPEC-prompt-wand.md`](../spec/SPEC-prompt-wand.md)
Task list: [`tasks/prompt-wand-todo.md`](prompt-wand-todo.md)

> The existing [`tasks/plan.md`](plan.md) and [`tasks/todo.md`](todo.md) belong to
> the shipped runtime V1 and are left untouched. This plan is the plan of record
> for the prompt-wand delta.

> **Completed 2026-12-26.** Superseded by
> [`tasks/prompt-wand-todo.md`](prompt-wand-todo.md) (T1–T8 checked with
> verification evidence) and [`spec/SPEC-prompt-wand.md`](../spec/SPEC-prompt-wand.md);
> every task and checkpoint below is done.

## Overview

Add a wand button inside the Warp Agent composer that rewrites the draft with
an editable prompt-optimizer skill and writes the result back without sending.
The optimizer harness/model is selected in Warp Agent Settings; the target
effort is always `off`, and the optimizer itself runs with `off` or the model's
lowest tier. The skill is a file-backed prompt template under
`~/.warp/agent/assistant/`, managed by a prompt-template editor extracted from
Warp Station into the shared kit and used by both apps.

## Architecture Decisions

- **AD-1 — Shared prompt-template kit.** The headless template registry,
  file IO and one-pass placeholder filling move to
  `warpui-kit-platform::prompt_template`; the GPUI manager/editor moves to
  `warpui-kit-core::prompt_template`. Apps keep their own template sets,
  assistant folders and off-UI-thread IO workers. Warp Station's existing
  prompt templates migrate with unchanged bodies, file names and behavior.
- **AD-2 — Optimizer settings are explicit.** `AppSettings.prompt_optimizer`
  holds `enabled`, `harness` and `model`; `enabled` is the master switch
  (default on) and the wand is disabled until `model` is selected. Changing the
  harness clears the model. The effort is not a setting: the optimizer run uses
  `off` when supported, otherwise the lowest variant by `variant_rank`.
- **AD-3 — Target effort is always off.** The skill receives the tile's
  harness, model and agent, and `effort = off`, regardless of the tile's effort
  pill. The skill is told to write explicit, self-contained prompts because no
  hidden reasoning is available.
- **AD-4 — Hidden background run.** The optimizer uses the existing protocol-4
  `run-prompt` with `background: true`, `workspace: general`, the Settings
  optimizer harness/model and derived effort, plus `run` polling and `cancel`.
  No new protocol command; no chat/session row; durable run record remains.
- **AD-5 — No UI-thread IO.** The skill template is read and filled on the
  optimizer worker; the settings manager's read/write/reset runs on a store
  worker. The UI only renders and dispatches actions.
- **AD-6 — Stale results are discarded.** The store applies a result only when
  the draft and target are unchanged and the optimizer settings still match;
  editing, sending, closing the tile, changing settings or cancelling cancels
  the run and drops late results.

## Task List

### Phase 1: Shared kit foundation

- [x] **Task 1 — Headless prompt-template kit.** Add
  `warpui-kit-platform::prompt_template` with the descriptor, registry lookup,
  template path, read/write/reset, customized detection, seed-once load,
  one-pass placeholder filling and `NO_TOOLS_SUFFIX`. Add temp-dir tests.
- [x] **Task 2 — GPUI prompt-template manager.** Add
  `warpui-kit-core::prompt_template` with the list/editor component: rows,
  customized badge, placeholder chips, Edit/Open/Reset (two-click armed),
  embedded editor with Save/Cancel and loading state, matching Warp Station's
  element ids. The app supplies templates, state and action callbacks.
- [x] **Checkpoint A:** kit tests pass; the component compiles with no app
  dependency.

### Phase 2: Shared editor adoption and Warp Agent core

- [x] **Task 3 — Migrate Warp Station.** Replace its template registry, file IO,
  placeholder filling and settings manager with the kit; keep template bodies,
  file names, defaults, element ids and probe behavior. Run Warp Station
  tests/clippy.
- [x] **Task 4 — Warp Agent core prompt optimizer.** Add
  `AppPaths::assistant_dir`, `PromptOptimizerSettings` in `AppSettings`, the
  default prompt-optimizer template, target/prompt builder, answer extractor
  and optimizer effort derivation. Add unit tests.
- [x] **Checkpoint B:** Warp Station migration and core tests pass; the
  default template and effort policy are pinned.

### Phase 3: Warp Agent settings and composer

- [x] **Task 5 — Settings → Prompt optimizer.** Add the section with optimizer
  harness/model pickers, read-only effort policy and the kit skill manager.
  Wire template read/write/reset/open through a store worker off the UI thread.
  Changing settings cancels active optimizer runs.
- [x] **Task 6 — Optimizer run flow.** Add the store worker: load/fill the skill,
  submit the hidden background run, poll `run`, cancel, extract and deliver the
  result; apply only when draft/target/settings are unchanged.
- [x] **Task 7 — Composer wand button.** Add the wand icon inside the composer
  well with enabled/disabled/busy/cancel states, tooltip, and write-back
  without sending. Add the wand icon asset.
- [x] **Checkpoint C:** Settings editor, optimizer run and composer button work
  together headlessly; no chat row or transcript item appears.

### Phase 4: Verification

- [x] **Task 8 — Probes and gates.** Add core unit tests and a headless
  UI/store probe for settings, skill edit/reset and the wand flow; run kit,
  Warp Station and Warp Agent test/clippy/fmt gates.
- [x] **Checkpoint D:** all acceptance criteria in the delta spec pass; no live
  model, network or real window.

## Risks and Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| Kit extraction changes Warp Station's template behavior | High | Keep bodies, file names and element ids identical; run Warp Station's existing probes; migrate behind app wrappers. |
| Settings picker duplication in Warp Agent | Medium | Reuse `settings_model_picker` and `HarnessChoice` with a second scope entity; no new picker widget. |
| Skill template read on the UI thread | Medium | Read/fill on the optimizer worker; settings read/write/reset on a store worker. |
| Background run result leaking into chats | High | `background: true`; GUI ignores background run-state; own outcome lane; no session binding. |
| Stale result overwrites an edited draft | Medium | Compare draft, target and optimizer settings; cancel on send/close/settings change. |
| Cross-repo build cache/toolchain differences | Medium | Run each repo's locked tests in its own checkout; use the suite's shared target cache where configured. |

## Open Questions

None; decisions confirmed in the spec.
