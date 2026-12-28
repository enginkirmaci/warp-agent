# Implementation Plan: Warp Agent Headless Runtime and CLI — V1

Source spec: [`SPEC.md`](../SPEC.md), [`spec/capability-map.md`](../spec/capability-map.md)
and the seven module specs under [`spec/`](../spec/).
Task list target: [`tasks/todo.md`](todo.md) (no external issue tracker is
designated by the repository).

## Overview

Move Warp Agent's execution out of the GPUI process into a headless runtime
hosted by a new `warp-agent-cli`, move the IPC door there with protocol 4, and
turn the GUI, Warp Station and warp-flow into clients. The work is ordered so
the headless runtime is proven with fake harnesses before any client is
migrated, then the door/CLI, then sibling clients, then the GUI cutover. The
CLI host will be exercised in scratch homes during the build-up; the existing
GUI keeps its legacy in-process runtime until the cutover task so every
intermediate landing stays buildable and testable. The cutover removes that
legacy owner; two runtime owners in one process or one user profile are never
a supported end state.

Runtime-owned prompt turns recover after a CLI restart. Externally owned
harness sessions (warp-flow's `harness create` path) are preserved but never
auto-continued. `open-workspace`/`new-chat` require an attached GUI; all other
door commands work headless. Existing auto-allow settings apply headlessly;
questions are never auto-answered and Flow's own gates stay unchanged.

## Architecture Decisions

- **AD-1 — One runtime owner.** `warp-agent-cli` hosts `warp-agent-core`; the
  runtime owns harnesses/children, sessions/ownership, prompt runs, settings,
  model cache, durable state and the door. The GUI owns only presentation and
  `ui.json`; no embedded fallback runtime.
- **AD-2 — Protocol 4 / durable runs.** The endpoint stays
  `~/.warp/agent/ipc.*`; protocol 4 makes `run-prompt` an immediate durable
  submission with a stable run id and client idempotency key, adds `run`/
  `runs`/`cancel` queries and durable run subscriptions, and exposes
  `gui-required:`/`gui-disconnected:` for the two UI-only commands. Shared
  framing/constants live in `warpui-kit-platform::door`.
- **AD-3 — Ownership is explicit.** Sessions record `created_by: runtime |
  external | unmanaged`; turns are runtime-owned only when submitted through
  `run-prompt`/CLI run/GUI runtime prompts. `harness create` sessions are
  external; `harness send_prompt` turns are client-owned. `run-prompt` can
  continue a runtime-owned session or adopt an unmanaged one; external sessions
  are refused as prompt targets. Recovery never adopts an external session.
- **AD-4 — Recovery is bounded and same-session.** Persist before send and
  before terminal events; adopt only identity-verified surviving harness
  children; reconcile from adapter observation; reattach active turns; use one
  same-session continuation prompt per restart/at most three without progress;
  never resend an accepted original prompt; mark indeterminate outcomes
  `interrupted`. Exactly-once tool side effects are not promised.
- **AD-5 — Settings and state have one writer.** Runtime writes
  `settings.json`, `cache/models.json`, `runtime.json` and `runs/`; GUI state
  (`ui.json`) stays GUI-owned; GUI settings changes go through the door. The
  runtime loads/applies auto-allow policy headlessly; questions wait; Flow's
  workflow gates remain untouched.
- **AD-6 — Companion CLI, not a suite app.** `warp-agent-cli` is a second bin
  in the `warp-agent` package staged beside the GUI. The suite app registry
  keeps one `warp-agent → GUI` entry. A shared `warpui-kit-platform` helper
  resolves the companion from the registered GUI executable's directory
  (verified executable; no PATH/arbitrary-neighbour fallback), spawns it
  detached without a console, and waits for an authenticated protocol-4 ping.
  Passive `connect` stays separate so watchers/renders do not start daemons.
- **AD-7 — Auto-start is action-scoped.** Explicit mutating CLI/client actions
  may start the headless host; read-only queries, watchers, `stop`, `doctor`
  and render-path catalog reads never start one. The CLI never launches the
  GUI. Station/Flow launch the GUI only for UI actions.
- **AD-8 — Flow and Station keep their ownership.** Warp Flow owns its harness
  sessions, prompts, approvals and gates; the runtime never auto-continues
  them. Warp Station keeps its settings/UX and only switches transport,
  companion resolution and UI-action launch behavior.
- **AD-9 — Legacy seams during migration.** The old in-process GUI runtime/door
  remains until T22 so intermediate tasks leave the desktop app usable; the
  UI-free legacy net thread and door relay move with the cluster into
  `warp-agent-core`'s compatibility section and are re-exported by the app.
  The new CLI/runtime is tested with scratch homes/fake harnesses. T22 removes
  the embedded owner and the old door together. New code must not depend on
  the legacy path.
- **AD-10 — Versioned files, no import.** New runtime/settings/model/run docs
  use current-schema versioned JSON with atomic private writes. Unsupported or
  older files are logged, left untouched, not imported; `doctor` reports them.
- **AD-11 — Worktrees stay UI-owned.** Worktree creation policy remains in
  `warpui-kit-worktree`; the GUI creates a worktree chat and passes the folder
  to the runtime. The runtime never runs git itself.

## Dependency Graph

```
T01 ──► T02 ────────────────────────────────┐
                                              │
T03 ──► T04 ──► T05 ──► T06 ──► T07         │
                     │      │               │
                     │      ├──► T09 ──► T10 ──► T11
                     └──► T08               │
                                              ▼
T01,T05–T11 ───────────────────────────► T12 ──► T13
                                              │
                                              ├──► T14 ──► T15 ──► T16
                                              │                    │
                                              │                    ├──► T17 ──► T18
                                              │                    └──► T19 ──► T20
                                              │
T12,T13 ──────────────────────────────────────┴──► T21 ──► T22 ──► T23 ──► T24
                                                                  │
T01–T24 ──────────────────────────────────────────────────────────┴──► T25
```

Notes: T08 depends on T04/T05; T09 depends on T06; T10 needs T07 and T09; T11
needs T05/T10. T17 and T19 need T12/T14/T02 (the CLI host and companion
helper); T18 needs T17 and T20 needs T19 (T13 is not required by T17–T20).
T21–T24 need the runtime/door/CLI tasks and T08. T25 depends on all
implementation tasks.

## Task List

### Phase 0 — Shared contract and companion bootstrap
- [x] T01 — Shared protocol 4 door contract
- [x] T02 — Companion CLI resolver and ensure-started helper

### Checkpoint: Contract and bootstrap
- [x] `cargo test -p warpui-kit-platform` passes (including new
      protocol/version, companion resolution, spawn and protocol-4 ping tests)
- [x] `cargo clippy --all-targets -p warpui-kit-platform -- -D warnings` and
      `cargo fmt -p warpui-kit-platform -- --check` pass in warp-suite (run
      without `--locked`; linked app checkouts extend its lockfile)
- [x] No client falls back to PATH/arbitrary neighbours or launches the GUI to
      start the runtime
- [x] User approved the contract in the plan; independent review confirmed the
      protocol 4 and ensure-helper implementation

### Phase 1 — Headless runtime extraction
- [x] T03 — Decouple the Flow sheet client from the agent net thread
- [x] T04 — Extract UI-free runtime cluster into `warp-agent-core`
- [x] T05 — Headless harness host, catalogs and session service
- [x] T06 — Runtime-owned prompt turns and cancellation
- [x] T07 — Permissions, questions and auto-allow scheduler
- [x] T08 — Runtime-owned settings and model cache
- [x] T09 — Durable runtime state, run journal and idempotency
- [x] T10 — Recovery reconciliation and adapter turn observation
- [x] T11 — Managed-child adoption, reaper handoff and reattach

### Checkpoint: Headless runtime core
- [x] `cargo test --locked -p warp-agent-core` and
      `cargo test --locked --manifest-path crates/warp-agent-core/Cargo.toml`
      pass; core has no GPUI dependency
- [x] The GUI still builds and existing probes pass through the temporary
      compatibility seams; Flow sheet probes pass after T03
- [x] A headless fake-harness probe starts/stops a harness, runs and cancels a
      prompt, handles a permission/question, writes settings/cache/state/run
      records atomically, deduplicates submissions and recovers an interrupted
      runtime-owned turn; external/unmanaged sessions are never auto-continued
- [x] `cargo clippy --locked --all-targets -p warp-agent-core -- -D warnings`
      and `cargo fmt --all --check` pass
- [x] Independent reviews confirmed runtime ownership/recovery semantics
      before the door is exposed (user approved plan and asked to continue)

### Phase 2 — Door and CLI
- [x] T12 — Door server with protocol 4 headless command surface
- [x] T13 — GUI attachment and UI-only command forwarding
- [x] T14 — CLI binary, service lifecycle, packaging and CI
- [x] T15 — CLI query/read commands, JSON and exit-code contract
- [x] T16 — CLI action commands and auto-start policy

### Checkpoint: Door and CLI
- [x] Protocol-4 raw-socket probes pass: auth/framing, `ping/status/models/
      harness/run-prompt/run/runs/cancel/subscribe/settings/shutdown`,
      `gui-required:`/`gui-disconnected:`, GUI attach/focus/proxy
- [x] `warp-agent-cli` builds as a second console bin on Linux and Windows;
      `--help`/`--version` create no files/logs; `serve`/`start`/`stop`/
      `status`/`doctor` and all read/action commands match the CLI spec
- [x] Concurrent start converges on one host; read-only/stop/doctor do not
      auto-start; actions do; old v3 owner is rejected without being killed
- [x] `cargo test --locked -p warp-agent`, core tests, clippy and fmt pass;
      CLI probes run headless with scratch homes and fake harnesses
- [x] Independent reviews confirmed the CLI output/exit-code and auto-start
      rules before sibling apps are migrated (user approved plan and asked to
      continue)

### Phase 3 — Sibling headless clients
- [x] T17 — warp-flow client autostart, protocol 4 and error taxonomy
- [x] T18 — warp-flow UI copy, docs and ownership/gate probes
- [x] T19 — Warp Station headless AI client path
- [x] T20 — Warp Station UI actions, fixtures, copy and docs

### Checkpoint: Sibling clients headless
- [x] `cargo test --locked -p warp-flow-core`, `cargo test --locked -p warp-flow`,
      warp-station-core via its manifest path and `cargo test --locked -p warp-station`
      pass; both clippy/fmt gates pass
- [x] With Warp Agent closed, a fake CLI host lets Flow run a step and Station
      run a wand/summary/tag action; no GUI binary is spawned for those actions
- [x] Flow's sessions are external/client-owned and never auto-continued or
      auto-answered by the CLI; Flow gates/retry semantics and `warp-flow-cli`
      behavior are unchanged; Station's settings/queued-run behavior is unchanged
- [x] Passive watcher/catalog paths never start a host; old v3 door/missing CLI
      errors are named and repair guidance is updated
- [x] Independent reviews confirmed sibling behavior and copy before GUI
      cutover (user approved plan and asked to continue)

### Phase 4 — GUI migration
- [x] T21 — GUI protocol-4 client adapter layer
- [x] T22 — GUI cutover: attach, remove embedded runtime/door, chat/streaming/
      settings/asks through the runtime
- [x] T23 — GUI reconnect/recovery, recovered sessions and UI-only commands
- [x] T24 — GUI probe migration and legacy cleanup

### Checkpoint: GUI cutover
- [x] Cold-start GUI ensures/attaches the CLI and opens a working window; no
      harness child, door listener or endpoint write is owned by the GUI
- [x] Closing the window leaves the CLI and active work running; reopening
      attaches and shows recovered runtime-owned chats without duplicates;
      single-instance focus and launch-folder forwarding work
- [x] Chat, streaming, models, settings save, permissions, questions, worktree
      chats and the Flow sheet behave as before; auto-allow is runtime-owned;
      GUI never auto-answers; external sessions are never taken over
- [x] CLI crash/restart reconnects and reconciles; graceful host stop is not
      immediately undone; `open-workspace`/`new-chat` work via attached GUI and
      return named errors when unattached
- [x] All existing GUI probes plus new client/recovery probes pass; legacy
      in-process runtime/door code and tests are removed
- [x] Independent reviews confirmed the desktop test surface before
      documentation/final gates (user approved plan and delegated review)

### Phase 5 — Documentation and final acceptance
- [x] T25 — Architecture ADR, README/AGENTS/CLI reference and cross-app contract
      documentation

### Checkpoint: Complete
- [x] T01–T25 checked with recorded verification evidence; no unchecked task
      remains
- [x] Warp Agent `cargo test --locked -p warp-agent`, core tests,
      `cargo build --locked --bins`, clippy and fmt pass
- [x] Warp Station and warp-flow app/core tests, clippy and fmt pass;
      warp-suite kit tests/clippy/fmt pass; CI inputs build both Warp Agent
      binaries on Linux and Windows (config + local compile checks recorded;
      remote CI not run)
- [ ] Real (owner-assisted) smoke: CLI `run` + restart recovery with a real
      harness; Warp Agent GUI closed while a Station wand and a Flow step run;
      GUI reopen shows recovered runtime-owned chats; auto-allow countdown/
      instant/off and question-wait behavior verified; protocol-4 old-host
      rejection verified. Residual: automated headless probes cover these
      behaviours; live real-harness/manual desktop smoke not executed here.
- [x] No stale endpoint, orphan harness child, duplicate run/session, lost
      external session or forbidden token/prompt log remains in automated
      probes/source guards (live manual smoke still pending above)
- [ ] Every spec success criterion has evidence and the human has reviewed the
      result (evidence recorded; owner review pending)

## Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Harness adapters cannot reliably tell active/terminal/interrupted turns; child adoption can resurrect an unverified process | High — duplicate tool effects or lost work | Start with fake-harness state-machine tests; add narrow adapter observation; verify pid/start time/argv/endpoint/health before adoption; conservative `interrupted` when indeterminate; bounded continuations; never resend accepted prompts; never auto-continue external sessions. |
| Moving the UI-free cluster and cutting over the GPUI Store breaks existing UI behavior | High — desktop regressions | Split transport/Flow glue first (T03), keep compatibility seams during extraction, rewrite probes only at seams, preserve UI assertions, fake protocol-4 door; checkpoint and human review before cutover. |
| Protocol 4 / kit tag coordination across four repositories | High — clients cannot connect or read old doors | Land T01 first; publish/consume kit tag in one window; all clients require protocol 4 and reject v3; tests use fake v4 doors; keep the endpoint path unchanged. |
| Settings are written by both GUI and runtime | Medium — lost settings | Runtime is the sole writer (AD-5); GUI routes all existing save points through `settings-set`; runtime validates/applies atomically; tests cover each save site and failure. |
| Auto-allow parity and Flow gates drift | High — unintended auto-answers or stalled flows | Port the current decision policy into one runtime module with injectable clock; never auto-answer questions; keep Flow workflow gates file/engine-owned; add Flow permission-ask and manual auto-allow checks. |
| Reconnect/retry duplicates prompts after CLI restart | High — duplicate work | Durable run ids + idempotency keys persisted before send; clients reattach/query rather than re-submit with a new key; cancel intent wins; tests kill/restart at journal boundaries. |
| Auto-start stampede, stale endpoint or old GUI owner | Medium — two hosts or dead door | Exclusive host ownership/lock, ping-based idempotent start, re-read endpoint/token files, helper single-flight per process, bounded deadlines, explicit v3 rejection; never kill the old owner. |
| CLI companion not found in old installs / Windows console flashes | Medium — AI features appear broken or windows flash | Single registered app entry + companion resolver beside verified GUI path; clear repair text; CI builds all bins on Windows; spawn detached with `CREATE_NO_WINDOW`/null stdio; manual Windows check. |
| Extraction/cutover tasks are large mechanical refactors | Medium — long review cycles, partial migration | Treat T04/T22 as atomic build-green slices with their listed sub-slices as internal commits; checkpoint tests at each; do not land dual runtime owners in a user profile. |
| Old GUI door and new CLI host both exist during development | Medium — endpoint collision | New runtime tests use scratch `HOME`/fake harness; no task launches both against a real profile; T22 removes the legacy door; final smoke tests only the CLI owner. |

## Open Questions

None blocking. T22 is the largest integration task; if implementation shows it
cannot land in one reviewable session, split it along the sub-slices named in
its card (chat/session transport, settings/asks, Flow-sheet relocation) while
keeping one runtime owner at the end and updating this plan before proceeding.
