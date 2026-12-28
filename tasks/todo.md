# Warp Agent Headless Runtime and CLI — task list

Plan: [`plan.md`](plan.md) · Spec: [`../SPEC.md`](../SPEC.md) ·
Capability map: [`../spec/capability-map.md`](../spec/capability-map.md)

This is the task-list target: plain markdown cards, no external tracker. Check
a box only when the named evidence exists (test output, command log, or a
recorded manual check). Task numbers are in dependency order.

## Working agreements

- Read the umbrella spec and the owning module spec before starting a card.
  This file and [`plan.md`](plan.md) are the plan of record; update the spec
  first when a decision or scope changes.
- Keep each landing buildable and its focused probes green. The legacy
  in-process GUI runtime/door may remain as a temporary seam until T22, but new
  code must not depend on it and no user profile may run two owners. The new
  runtime/CLI is developed in scratch homes with fake harnesses/doors.
- Use scratch `HOME`/`USERPROFILE` and fake harnesses or local stub servers in
  tests. Never launch a real harness, GUI window, or touch a developer's
  `~/.warp/agent` in the default suite. Record owner-assisted real smoke checks
  explicitly at the final checkpoint.
- Keep the cross-app contract in step: protocol/endpoint/command/error changes
  update `warp-suite` docs, shared kit constants/tests and both clients in the
  same landing window. Do not publish an app pin for an unpublished kit tag.
- The runtime is the only writer of `settings.json`, `cache/models.json`,
  `runtime.json` and runs; the GUI owns only `ui.json`. Never write those files
  from the GUI or a client.
- Do not answer questions, auto-continue external harness sessions, or resend an
  accepted prompt. Recovery is bounded and visible.
- If a card grows beyond its deliverable, split it here and update the plan's
  task index/dependency graph before continuing. T04 and T22 are the known
  large mechanical/cutover slices; their internal sub-slices may be separate
  commits within the card, but no partial slice may leave two runtime owners.
- Commands below are run from the named repository root unless a path is given.

---

## T01 — Shared protocol 4 door contract

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Bump the shared suite door contract to protocol 4 and add the
command constants needed by external clients (`run`, `runs`) while keeping
existing framing/auth/endpoint helpers and command names unchanged.

**Acceptance criteria:**
- [x] `warpui-kit-platform::door::PROTOCOL` is `4`; existing `cmd`
      constants stay and `RUN`/`RUNS` are added.
- [x] Request/answer frame, auth, endpoint and token helpers are unchanged
      in behaviour and tests.
- [x] The kit documents the v4 contract without adding agent-only GUI/settings
      command types to the shared crate.

**Verification:**
- [x] `cd ../warp-suite && cargo test -p warpui-kit-platform` — 60 passed,
      0 failed; 1 pre-existing ignored doctest.
- [x] `cd ../warp-suite && cargo clippy --all-targets -p warpui-kit-platform -- -D warnings`
      — passed.
- [x] `cd ../warp-suite && cargo fmt -p warpui-kit-platform -- --check` — passed.

**Evidence and environment notes (2026-12-20):**
- RED: `protocol_is_v4` failed `left: 3, right: 4`; the command-vocabulary
  test failed to compile until `cmd::RUN`/`cmd::RUNS` existed. GREEN: both
  pass; full kit test suite 60 passed.
- warp-suite commit `5089fc90` (`feat(door): move shared contract to protocol 4`).
  The pre-commit hook additionally carried the repo's required version bump
  (`Cargo.toml`, `Cargo.lock`, `version.toml` 0.2.213 → 0.2.214).
- warp-suite follows its AGENTS rule: tests/clippy run without `--locked`
  because linked app checkouts extend the shared lockfile; the local extension
  was restored, not committed. `cargo fmt --all --check` fails locally only on
  unrelated dirty files in linked `../warp-flow` (`src/ui/detail.rs`,
  `run.rs`, `run_question.rs`, `run_rail.rs`, `run_record.rs`); the changed
  package's fmt check passed. Full-suite fmt remains a CI/final-checkpoint gate.

**Dependencies:** None.  
**Files likely touched:** `warp-suite/kits/warpui-kit-platform/src/door.rs` and
its inline tests (plus hook-derived version files on commit).  
**Estimated scope:** Small.

---

## T02 — Companion CLI resolver and ensure-started helper

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Add a std-only `warpui-kit-platform` helper that resolves
`warp-agent-cli` beside the registered `warp-agent` GUI executable, spawns it
detached with null stdio and no Windows console, and waits boundedly for an
authenticated protocol-4 ping. Keep passive connect separate and never launch
the GUI.

**Acceptance criteria:**
- [x] Resolver returns only an executable `warp-agent-cli[.exe]` in the same
      directory as the verified registered `warp-agent` path; a missing
      companion/old-only install returns a named `MissingCompanion` error and
      never checks PATH, `current_exe()` or arbitrary neighbours.
- [x] Ensure helper spawns at most once per process under concurrent callers
      (single-flight), uses `serve` with null stdio and `CREATE_NO_WINDOW` on
      Windows, re-reads endpoint/token files on each attempt, accepts only an
      authenticated `ping` with version 4, and reports distinct named errors
      for missing companion, spawn failure, v3/unknown owner, auth race and
      timeout.
- [x] A passive connect/probe path exists or is left untouched and never
      spawns; doc comments say callers must run the blocking ensure off a UI
      thread. No GUI executable is launched.

**Verification:**
- [x] `cd ../warp-suite && cargo test -p warpui-kit-platform`
      (resolver no-fallback, fake companion spawn/ping, v3 rejection,
      single-flight/timeout tests) — 91 passed, 0 failed, 1 ignored doctest.
- [x] `cd ../warp-suite && cargo clippy --all-targets -p warpui-kit-platform -- -D warnings`
      — clean.
- [x] `cd ../warp-suite && cargo fmt -p warpui-kit-platform -- --check` — clean.

**Evidence and environment notes (2026-12-20):**
- RED: 24 stub-API tests failed with `not yet implemented`; after review fixes,
  new RED tests failed for pre-spawn token rotation, disappearing old listener,
  persistent auth refusal, follower timeout, leader panic, and foreign/missing
  ping identity. GREEN: all 31 agent tests pass; full kit 91 passed.
- warp-suite commit `d67687cb` (`feat(platform): add companion CLI resolver and
  ensure helper`); hook version bump 0.2.214 → 0.2.215. Files: new
  `kits/warpui-kit-platform/src/agent.rs`, `src/lib.rs` export.
- Independent review `t02-review` found a real auth-race gap; the implementer
  fixed it and the re-review returned PASS. Windows cross-target check
  (`x86_64-pc-windows-gnu --tests`) compiled cleanly.
- `Cargo.lock`'s linked-checkout extension was restored, not committed. Full
  `cargo fmt --all --check` remains locally blocked only by unrelated dirty
  warp-flow files; the kit's scoped fmt check passed.

**Dependencies:** T01.  
**Files likely touched:** `warp-suite/kits/warpui-kit-platform/src/agent.rs`
(new), `src/lib.rs`, inline tests.  
**Estimated scope:** Medium.

---

## T03 — Decouple the Flow sheet client from the agent net thread

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Move the warp-flow door client's driver out of
`oc::spawn_net_thread_with` into a GUI-owned background runtime/thread so the
future headless agent core has no warp-flow dependency. Keep the Flow sheet's
protocol, UI and behavior unchanged.

**Acceptance criteria:**
- [x] Spawning the agent net thread no longer starts Flow or needs a Flow
      command sender; the GUI starts/stops the Flow client on its own
      off-UI-thread runtime, with events reaching the existing store pump.
- [x] Flow sheet and Flow client probes still pass unchanged; the Flow door
      protocol and `src/flow.rs` client semantics are not modified.
- [x] The app builds and its existing non-Flow tests still pass with the
      legacy agent runtime intact.

**Verification:**
- [x] `cargo test --locked -p warp-agent --test flow_runtime_probe --test flow_sheet_probe --test flow_client_probe`
      — 3 + 2 + 8 passed.
- [x] `cargo test --locked -p warp-agent` — full suite passed (lib 275 passed;
      all probes and doctests green).
- [x] `cargo clippy --locked --all-targets -p warp-agent -- -D warnings` — passed.
- [x] `cargo fmt --all --check` — passed.

**Evidence (2026-12-20):**
- RED: `flow_runtime_probe` failed to compile before the module/seam existed;
  new behavioral guard then proved spawning the agent net thread alone does not
  open a Flow connection or emit `UiEvent::Flow`.
- `FlowRuntime` owns a dedicated `flow` OS thread/tokio runtime and stop lane;
  `flow_events` map to the existing `UiEvent::Flow` pump; `Store::shutdown` and
  `Drop` stop it without blocking the UI; Flow protocol/client/UI semantics are
  unchanged (only doc comments touched).
- Independent review `t03-review` passed; its weak-refresh assertion and stale
  comment concerns were fixed, plus a real net-thread-no-Flow behavioral probe
  was added. The existing legacy GUI runtime remains until T22.

**Dependencies:** None.  
**Files likely touched:** `src/flow_runtime.rs` (new), `src/lib.rs`,
`src/oc.rs`, `src/store/mod.rs`, `src/store/flow.rs`, `src/flow.rs`,
`src/ui/flow.rs`, `tests/flow_runtime_probe.rs`, `tests/flow_sheet_probe.rs`.  
**Estimated scope:** Medium.

---

## T04 — Extract UI-free runtime cluster into `warp-agent-core`

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Create `crates/warp-agent-core` (no GPUI) and mechanically
move the UI-free cluster: paths, logging, `AppSettings` (split `UiState` stays
GUI), harness types/interface/registry/adapters, `dsh.rs`, the UI-free
`oc.rs` transport and legacy net thread, and the legacy `ipc.rs` door relay,
plus version/test helpers. The app calls the moved legacy net thread/door
through re-exports until T22 removes that owner; keep it a clearly marked
compatibility path. Separate Flow events from the agent `UiEvent` lane so core
carries no warp-flow type/client and the GUI's `FlowRuntime` reports to its own
pump. Do not fork copies.

**Acceptance criteria:**
- [x] New crate builds/tests without `gpui`, `gpui-kit` or `gpui-platform`;
      standalone `cargo tree --locked --manifest-path crates/warp-agent-core/Cargo.toml --edges normal`
      shows none. (Do not use `-p` from the app root for this check: app
      feature unification pulls GPUI into that shared graph.)
- [x] `AppSettings` and version helper live in core; `UiState`/GUI state stay
      in the app; settings/cache write ownership moves to the runtime in T08.
- [x] The existing desktop app builds and its current probes pass through
      re-exports; no duplicate harness/transport implementation remains. The
      legacy net thread/door relay lives in core's compatibility section until
      T22, and fits the GUI's current owner process without two runtimes.
- [x] Core has no warp-flow dependency or Flow client; `UiEvent` carries no
      Flow event and the GUI's Flow runtime reports through a separate pump
      while the Flow sheet keeps working.
- [x] No UI thread work is moved into GPUI; core exposes no window/store types.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — 138 unit + 4 integration
      passed.
- [x] `cargo test --locked --manifest-path crates/warp-agent-core/Cargo.toml`
      — 138 + 4 passed against the standalone lock.
- [x] `cargo test --locked -p warp-agent` — 294 passed, 0 failed (lib 142).
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed.
- [x] `cargo tree --locked --manifest-path crates/warp-agent-core/Cargo.toml --edges normal`
      shows no `gpui*`, `warpui-kit-diff` or warp-flow entries

**Evidence and notes (2026-12-20):**
- `crates/warp-agent-core` created (no GPUI); moved `src/harness/**`, `dsh.rs`,
  `oc.rs`, `ipc.rs`, `paths.rs`, `logging.rs`; split `AppSettings`/model cache
  into core and left `UiState` in the app; legacy net thread/door clearly marked
  as core's compatibility section. Core `build.rs` exposes version/build facts.
  Root `Cargo.toml` has the path dependency and **no `[workspace]`** (that
  broke the linked warp-suite workspace); standalone core `Cargo.lock` is
  committed and validated.
- Flow: `UiEvent::Flow` removed; `FlowRuntime` sends `FlowEvent` over its own
  channel and the app runs a second pump calling `Store::on_flow_event`.
  Flow sheet/Runtime probes pass; `on_flow_event` is exposed hidden for probes.
- Review required fixes applied: MIT/source attribution in
  `harness/patch.rs`; one live patch helper (core) used by both live and
  restored dsh diffs while `DiffDocument` stays kit-owned; `src/store/parsing.rs`
  no longer imports `patch_from_hunks` from the kit. `scripts/version.py` now
  validates standalone nested locks (offline-first) and documents the drift
  rule; version check prints `0.1.115 is consistent`.
- The opencode/Store integration test was preserved in
  `src/store/harness_events.rs`; new headless fake-harness/settings/paths/
  manifest/source guard tests live in `core_extraction_probe.rs`.
- Independent review `t04-review` first returned FAIL for those three items,
  then PASS after fixes; lead ran the full gates above. `-p` from the app root
  feature-unifies GPUI, so only the standalone manifest-path tree is the
  no-GPUI evidence.
- The copied pure patch helper is documented as temporary until
  `warpui-kit-diff` exposes its pure half; live/restored dsh now share it.

**Dependencies:** T03.  
**Files likely touched:** `Cargo.toml`, new
`crates/warp-agent-core/{Cargo.toml,build.rs,src/lib.rs,...}`, moved
`src/harness/**`, `src/dsh.rs`, `src/oc.rs`, `src/ipc.rs`, `src/settings.rs`
(AppSettings/UiState split), `src/paths.rs`, `src/logging.rs`, `src/lib.rs`,
`src/flow_runtime.rs`, `src/store/{mod,events,flow,harness_events,parsing}.rs`,
Flow probes, `scripts/version.py`, root/core lockfiles.  
**Estimated scope:** Large (mechanical; atomic build-green extraction; split
internal commits by module if needed).

---

## T05 — Headless harness host, catalogs and session service

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Build the new runtime service on core transport: start/stop/
health a harness for a workspace or shared service, list harness metadata,
models and sessions, keep the session index and event stream, and shut managed
children down cleanly — all without GPUI or a door.

**Acceptance criteria:**
- [x] With a fake harness, a headless service test starts a workspace harness
      and shared harness, reports metadata/models/health, creates/lists/gets a
      session and streams events; it works with no GUI and no endpoint.
- [x] Child stop/shutdown leaves no managed child; exact argv shapes are in the
      existing reaper rules; `opencode-v2` attached-service state is owned by
      the runtime rather than a UI store.
- [x] Session records include harness, directory, title, parent/running facts
      and an ownership placeholder ready for T06; error prefixes stay
      `unknown:`/`disabled:`/`unavailable:`/`unsupported:`.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 143 unit +
      4 core_extraction + 18 runtime_service_probe passed; `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow.

**Evidence and notes (2026-12-20):**
- New `crates/warp-agent-core/src/runtime/{mod,service,sessions}.rs`:
  `RuntimeService` (clonable async handle over `HarnessRegistry`/`HarnessHost`)
  with start/stop/health, metadata/running harnesses, models, raw harness call,
  typed create/list/get/refresh sessions, subscribe, and clean shutdown.
  `SessionIndex`/`SessionRecord`/`SessionOwnership { Runtime, External,
  Unmanaged }` live in `sessions.rs`; `RuntimeService::create_session_with_ownership`
  and `set_session_ownership` expose the T06 ownership seam.
- Blocking adapter work runs through `spawn_blocking`; lifecycle is serialized;
  pumps are aborted+awaited; stop/shutdown failures preserve state and retry;
  events fan out as typed `RuntimeEvent::{Harness, Session, Lifecycle}`. No
  legacy `UiEvent`/`NetCommand`/`ipc`/GPUI/Flow references in the runtime.
  `FakeHarness` gained scoped/seed/failure/gate/call-thread helpers.
- Probe covers workspace/shared/attached fakes, metadata/models/health,
  factory path and start ordering/failure cleanup, session events/ownership,
  additive parent/title refresh, multi-workspace isolation, concurrent
  start/stop/shutdown, gated late-event race, pre-registered/never-started
  stop, stop/shutdown failure retry, receiver close/subscriber pruning.
- Independent review `t05-review` first returned FAIL on additive session
  freshness, pump shutdown race, adapter calls on async workers and swallowed
  stop errors; implementer fixed them and added the service ownership seam and
  missing tests. Re-review returned PASS. Non-blocking follow-ups for T06/T12:
  session ids are harness-global across workspace folders; raw `call` has no
  fork/delete/rename wrappers yet (T06/T12 must route those through typed
  service methods if index ownership must update).

**Dependencies:** T04.  
**Files likely touched:** `crates/warp-agent-core/src/runtime/{service,
sessions}.rs` (new), core harness host/transport helpers, new core tests.  
**Estimated scope:** Medium.

---

## T06 — Runtime-owned prompt turns and cancellation

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Implement the runtime-owned prompt path: create or target a
session, submit a prompt through an adapter, stream its events, collect the
final assistant text, track busy/idle, cancel before/after session creation,
retire hidden background sessions, and record session/run ownership.

**Acceptance criteria:**
- [x] A fake-harness test runs a prompt to completion headlessly, streams
      events, returns final text, and creates a `created_by: runtime` session;
      external `harness create` sessions stay external and are not deleted or
      auto-prompted.
- [x] Cancellation before session creation is latched and fires when legal;
      after creation it interrupts the session and settles the run; a
      background run retires its hidden session while preserving its result.
- [x] Ownership records and event payloads are sufficient for the door/recovery
      layers; no GPUI type or GUI tick is required.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 147 unit +
      4 core_extraction + 27 runtime_prompt + 18 runtime_service passed; `-p`
      same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      app regression tests pass.

**Evidence and notes (2026-12-20):**
- New `runtime/{runs,turns}.rs`: `RunId`, `RunState`, `RunOwnership`,
  `RunRecord`, `RunEvent` and `TurnTracker`; `RuntimeService` adds
  `submit_prompt`, `get_run`, `list_runs`, `wait_run`, `cancel_run`,
  `run_prompt`; runtime events gain `Run(RunEvent)`; typed `SessionBusy` and
  `Invalid` errors. External follow-ups are refused; unmanaged follow-ups adopt
  Runtime; runtime-created sessions are Runtime. Final text is the last
  assistant message with text, not concatenated narration.
- Cancellation latches before creation, commits-to-send under the state lock,
  interrupts post-send, keeps observing until Idle/terminal evidence,
  re-interrupts on Busy, and is idempotent for terminal/pending repeats.
  Background runs tombstone/remove runtime-created sessions before adapter
  delete, preserve the completed result and attach retirement failures to the
  run error; pre-existing/external sessions are never retired. External-id
  create collisions are refused before prompting/deleting.
- Run tasks are tracked and aborted/joined on stop/shutdown; send gate checks
  phase and instance membership; Exited/Disconnected/server/session Errors
  settle runs; graceful shutdown settles active runs Interrupted (T09 replaces
  with durable recovery). T05 tests remain green.
- Independent review `t06-review` failed three passes: lifecycle/pump/send
  races, busy-follow-up/cancel-before-busy correlation, background
  tombstones/collision/final-text contract, then a follow-up-error liveness
  hole; all fixed with deterministic tests and the final re-review returned
  PASS. Deferred to later tasks: durable fields/idempotency/recovery hooks
  (T09/T10), waiting/ask hooks (T07), hidden-session/raw-event projection and
  typed fork/rename/delete routing (T12).

**Dependencies:** T05.  
**Files likely touched:** `crates/warp-agent-core/src/runtime/{turns,runs,
sessions}.rs` (new) and tests.  
**Estimated scope:** Medium.

---

## T07 — Permissions, questions and auto-allow scheduler

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Move ask handling out of the GPUI store into the runtime:
hold pending permissions/questions, emit asks/resolutions, accept replies, and
run the existing auto-allow policy headlessly (countdown range by working/away
hours, instant mode, `always` answer, off parks). Questions always wait; Flow's
own workflow gates are not auto-answered.

**Acceptance criteria:**
- [x] A fake-harness test receives a permission ask, auto-answers `always` only
      when enabled and due (injectable clock/countdown), and parks it when
      auto-allow is off or the ask is a question.
- [x] Manual reply paths resolve asks and remove countdowns; pending asks
      survive with no GUI subscribed; questions are never auto-answered.
- [x] Policy behavior matches the current GUI rules (including instant,
      working-hours/away range and subagent owner behavior); Flow workflow
      gates/approval files remain outside the runtime's auto-allow policy.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 150 unit +
      4 core + 25 permissions + 27 prompt + 18 service passed; `-p` same.
- [x] `cargo test --locked -p warp-agent` — legacy settings/permission probes
      still pass.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      version check `0.1.118 is consistent`.

**Evidence and notes (2026-12-20):**
- New `runtime/permissions.rs` with `AutoAllowPolicy` (mirrors AppSettings
  auto-allow fields/workday/lunch/off-hours), injectable `AutoAllowClock`,
  pending `AskRecord`/`AskEvent`/`AskResolution`/`AskFailure` types, and
  `RuntimeService` APIs `with_auto_allow`, policy/clock getters+setters,
  `pending_asks`, `get_ask`, `reply_permission`, `reply_question`,
  `tick_auto_allow`; `RuntimeEvent::Ask`.
- Scheduler parity: enabled default from `auto_allow_always.unwrap_or(true)`,
  instant zero countdown, working/away random range with inclusive roll,
  answers `Always` only when enabled+due, live disable clears countdowns and
  parks, re-enable does not retroactively arm parked asks, questions never
  arm/auto-answer, subagent asks use bounded root-owner lineage and unhosted
  roots park, Flow gates stay outside. T14 is to drive the 1 Hz tick.
- Manual replies run on `spawn_blocking`; success removes pending/countdown and
  emits Resolved before resumed run events; failures keep ask parked with
  typed error/ReplyFailed; duplicate in-flight replies refused; harness
  resolutions arriving during an in-flight reply are buffered and win on reply
  failure. Stop/shutdown/instance death and background retirement withdraw
  asks.
- Run integration: pending asks put the rooted run in `RunState::Waiting`,
  Idle is remembered and does not complete while blocked, last resolution
  resumes/completes; cancel+Idle settles Cancelled even with pending asks.
- Independent review `t07-review` failed on cancel-during-Waiting-after-Idle
  and lost in-flight harness resolutions; fixes and added tests (live
  re-enable, shutdown/death withdrawal, off-worker replies, races) re-reviewed
  PASS. Non-blocking T12 notes: empty FormAnswer dismissal summary may need
  normalization at the door boundary.

**Dependencies:** T06.  
**Files likely touched:** `crates/warp-agent-core/src/runtime/permissions.rs`,
ask/event projections, core tests.  
**Estimated scope:** Medium.

---

## T08 — Runtime-owned settings and model cache

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Make the runtime the single writer of `settings.json` and
`cache/models.json`: load/validate current-schema settings, expose a typed
mutation API that applies changes live (including auto-allow and model
defaults), keep atomic private writes, and keep `UiState`/`ui.json` GUI-owned.

**Acceptance criteria:**
- [x] Runtime loads current settings or defaults, validates, applies and
      atomically saves mutations; invalid/save-failed mutations change nothing
      and return a named error.
- [x] Missing/unsupported settings remain untouched with defaults until an
      explicit save; model cache is versioned, regenerable and runtime-owned;
      GUI/UI state is not in the runtime's settings path.
- [x] Tests cover round-trip, unsupported schema, atomic failure and live
      auto-allow/model-default application with no GUI.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 153 unit +
      4 core + 25 permissions + 27 prompt + 18 service + 20 settings passed;
      `-p` same.
- [x] `cargo test --locked -p warp-agent` — app regression passed.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      version check `0.1.119 is consistent`.

**Evidence and notes (2026-12-20):**
- New `runtime/settings.rs`: injectable `RuntimePaths` (settings, models
  cache; no ui.json), `RuntimeDefaults`, runtime settings store; service APIs
  `settings`, `set_settings`, `runtime_defaults`, `model_cache`,
  `save_model_cache`, `refresh_models`, `refresh_model_cache`. Loads defaults
  for missing/invalid/unsupported/newer files without moving or writing them;
  current-schema load normalizes in memory only. `set_settings` validates,
  atomically writes (private 0600 temp + rename, preserves unknown keys,
  refuses newer), then swaps memory/auto-allow policy; save failure/invalid
  input changes nothing and returns `invalid:`/`unavailable:`.
- Live settings now drive harness availability (explicit disabled config union
  normalized settings rows; absent custom rows enabled) and launch executable
  selection; auto-allow policy updates live; `RuntimeDefaults` exposes
  harness/model/variant/agent for T12. Model cache is versioned/regenerable
  runtime-owned; empty regeneration is deliberate and documented, refresh
  merges per harness, unsupported/newer untouched until explicit save.
- Private writes pre-create the temp 0600; settings/cache mutations serialize
  with the lifecycle lock against shutdown. Tests inject scratch
  `RuntimePaths` in T05/T06 probes and service unit tests (source guard), so
  no runtime probe touches the real `~/.warp`.
- Independent review `t08-review` failed on unapplied settings-driven
  availability/executable, real-home reads in T05/T06 tests, and unspecified
  empty-cache behavior; fixes plus private-write/shutdown/extra tests
  re-reviewed PASS. Non-blocking follow-ups for T12/T22: optional custom
  descriptor fallback to default_executable, stopping a running harness when
  disabled, custom writer parent fsync/Windows retry parity, and scratch root
  cleanup.

**Dependencies:** T04, T05.  
**Files likely touched:** `crates/warp-agent-core/src/{settings,model_cache}.rs`,
`runtime/settings.rs`, core tests.  
**Estimated scope:** Medium.

---

## T09 — Durable runtime state, run journal and idempotency

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Add versioned `runtime.json` and `runs/<run-id>.json` with
atomic private persistence, stable opaque run ids, client idempotency keys,
durable workspace/session/run ownership and persist-before-send/terminal-event
ordering. Add settings/run query data needed by the door.

**Acceptance criteria:**
- [x] A runtime-owned run is persisted before prompt send and terminal state is
      persisted before any completion event; duplicate idempotency key returns
      the existing run and never starts a second turn.
- [x] Run/session ownership survives a fresh runtime load; unsupported/corrupt
      documents are left untouched, named in diagnostics and not imported.
- [x] Files are atomic/private and tests cover crash seams around write/send/
      terminal persistence, cancel intent, and a fresh runtime reading the same
      run/session records.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 156 unit +
      4 core + 27 journal + 25 permissions + 27 prompt + 18 service + 20
      settings passed; `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      app regression passed; version `0.1.120 is consistent`.

**Evidence and notes (2026-12-21):**
- New `runtime/{state,persistence,journal}.rs`: schema-1 `runtime.json`
  (workspaces, durable session ownership, run index, idempotency map) and
  `runs/<run-id>.json` (full run/prompt/new-session/ownership/recovery fields,
  stable ASCII-safe ids). Shared private-atomic writer (0600 temp+rename);
  strict writer refuses corrupt/unsupported/older/newer runtime-state docs and
  records diagnostics; current-schema unknown keys preserved. Fresh load
  restores runs/sessions/ownership/workspaces/idempotency and reports corrupt,
  unsupported, missing-run and orphan/conflict diagnostics.
- Idempotency keys (non-empty, ≤128 bytes, no control chars) dedupe active,
  terminal, orphan-run and post-restart submissions without a second session/
  turn; duplicate check precedes body resolution. Pending joins retry active
  runs. `RuntimePaths` carries state/run paths and all runtime probes use
  scratch paths via the extended guard.
- Ordering/failures: submit persists run file then runtime.json before
  ack/spawn; session bind, accepted/progress, cancel intent and terminal states
  persist before events/interrupt/wake; progress updates only the run file.
  Central `transact` stages/persists off the state lock, applies/publishes only
  on success and rolls back via snapshots; stop/shutdown journal failures leave
  state open/retryable. A dedicated ordered `journal.rs` OS thread plus
  `journal_gate` keeps fsync off async workers and state mutex. Targeted
  fault/barrier hooks avoid global one-shot flakiness. T06 shutdown remains
  terminal `Interrupted` until T10/T11 own recovery/clean-stop policy.
- Independent review `t09-review` failed on real-home T07 writes, idempotency
  lost on orphan run files, corrupt runtime.json overwritten by later writes,
  incomplete multi-file rollback and fsync-on-async-worker under the state
  lock; all fixed with targeted tests (27 journal probes) and re-reviewed PASS.
  Schema tightened so incomplete run records/unknown owner are rejected, never
  imported as active Runtime runs. Non-blocking follow-ups: full-state cloning
  cost, ask/policy mutators vs journal gate interleaving, corrupt-state repair
  guidance for T14 doctor, parent-dir fsync/dir mode parity.

**Dependencies:** T06.  
**Files likely touched:** `crates/warp-agent-core/src/runtime/{state,journal,
runs}.rs`, recovery-facing record types, core tests.  
**Estimated scope:** Medium.

---

## T10 — Recovery reconciliation and adapter turn observation

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Implement the recovery state machine over durable runs and
adapter observation: completed results settle without a prompt; active turns
reattach; waiting questions restore; idle sessions with a recorded prompt get
bounded same-session continuation; never-accepted prompts may be submitted
once; indeterminate/missing sessions become explicit `interrupted`/`failed`.
Add the needed turn-observation capability to harness adapters.

**Acceptance criteria:**
- [x] Fake-harness state-machine tests cover completed, still-active, waiting
      permission/question, idle-with-prompt continuation, never-accepted
      resubmission, missing session/harness, indeterminate outcome, attempt
      limit and cancel-wins; completed/active turns never receive a prompt.
- [x] External/unmanaged sessions without a runtime-owned turn are never
      auto-prompted, auto-answered or auto-deleted; questions never
      auto-answer; auto-allow follows current settings during recovery.
- [x] Observation is adapter-neutral (dsh and opencode-v2 provide active/
      terminal information where available; opencode v1 uses conservative
      evidence); no adapter branches leak into the runtime state machine.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 168 unit +
      4 core + 25 recovery + 27 journal + 25 permissions + 27 prompt + 18
      service + 20 settings passed; `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      app regression passed; version `0.1.121 is consistent`.

**Evidence and notes (2026-12-21):**
- New harness observation seam `Harness::observe_turn` with typed
  `TurnObservation` (Completed/Active/Waiting/IdleWithPrompt/NeverAccepted/
  MissingSession/Indeterminate/Unsupported), shared classifier in
  `harness/observation.rs`; adapter evidence implemented for dsh (follow/turn
  end/history completeness/asks), opencode-v2 (live SSE status with attach
  seeding/invalidation + server asks + transcript), opencode-v1 conservative
  live status/asks with Indeterminate fallback. Local HTTP/stub tests added.
- New pure `recovery/{mod,reconcile}.rs` policy + explicit async
  `RuntimeService::recover()` (T14 must call it; no constructor auto-run).
  Recovers only runtime-owned runs in runtime-owned sessions: Completed
  settles result without prompt; Active reattaches/follows; Waiting restores
  asks/auto-allow permissions and never auto-answers questions (empty ask ->
  Waiting with persisted reason); IdleWithPrompt sends one distinct
  continuation to the same session (never original); NeverAccepted resubmits
  original once/create only when no session recorded and durable !sent/!accepted
  + adapter proof; MissingSession -> Interrupted, MissingHarness/concrete error
  -> Failed, indeterminate -> Interrupted with persisted reason; never creates
  replacement sessions.
- Bounds: one recovery prompt per run per host restart (transient set) and
  three persisted attempts, reset only on new assistant/tool progress (user
  prompt echoes and step markers excluded); prompt-send/no-progress errors
  interrupt; cancel wins before observation, before send and during recovery
  (latched); recovery-created sessions retired on cancel. Recovery prompts use
  the same background capability mask as normal sends. All state transitions
  use T09 transact/journal before events/wakeups.
- Independent review `t10-review` failed on eight safety defects (eager
  Completed classification, NeverAccepted without durable sent facts, v1
  nonconservative, dsh asks read before follow, attempt reset on prompt echoes,
  background capability mask, cancel-created-session leak, v2 status stale);
  all fixed with classifier/adapter/probe tests and re-reviewed PASS.
  Deferred non-blocking seams: dsh brand-new/no-turn-end stays conservative
  Indeterminate; pre-existing run-created session cancelled before resend may
  not retire (T11/T12 cleanup); T11 child adoption/reaper handoff remains.

**Dependencies:** T07, T09.  
**Files likely touched:** `crates/warp-agent-core/src/recovery/{mod,reconcile,
observation}.rs`, harness interface/adapters (`dsh`, `opencode`, `opencode_v2`),
core recovery tests.  
**Estimated scope:** Large (keep adapter evidence behind the observation
interface; split adapter additions into a follow-up if needed).

---

## T11 — Managed-child adoption, reaper handoff and reattach

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Let a surviving managed harness child be adopted after an
abnormal CLI exit: persist verified child identity/endpoint/auth privately,
skip the reaper for an identity-verified child, reattach its event streams and
turn state, and reap only the remainder. Clean stop stops managed children and
preserves runs for next-start recovery.

**Acceptance criteria:**
- [x] A fake child with matching pid/start-time/argv/health/endpoint is adopted
      and not reaped; wrong identity/health is not adopted and is reaped by the
      normal exact-shape sweep; no new orphan type is left unmanaged.
- [x] Reattach resumes event/state observation without sending a prompt;
      clean stop stops children and keeps runs recoverable (door unpublish is
      T12/T14; runtime owns no door yet); an abnormal-exit/adoption path is
      covered by a process/adoption probe.
- [x] Child secrets/states are private and never logged; external sessions are
      still never auto-continued.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 179 unit +
      7 adoption + 4 core + 27 recovery + 30 journal + 26 permissions + 30
      prompt + 19 service + 20 settings passed; `-p` same; Windows tests check
      compiles.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      app regression passed; version `0.1.122 is consistent`.

**Evidence and notes (2026-12-21):**
- `runtime.json` schema stays 1 with additive `children` records (`harness`,
  directory, `HarnessReattach { base_url, token, identity { pid, start_time,
  argv, executable, cwd } }`); token redacted from Debug; invalid/duplicate
  records validated individually and diagnosed without dropping other state.
  Captured on managed harness start; cleared on stop/exit/clean shutdown.
- `recovery/adopt.rs`: only active runtime-owned eligible runs' children are
  adopted. Verification checks live pid, same user, stored start time, exact
  argv/executable/cwd/workspace, existing managed argv shape, endpoint/port
  association; adapter start proves health/auth without spawning. Verified
  children excluded from `oc::reap_stale_children_except`; rejected records
  pruned and remainder reaped by the unchanged exact-shape sweep. Reaper keeps
  production PPID-1 orphan guard (systemd --user not treated as orphan);
  test-only parent seam and live-parent/systemd tests added.
- Reattach via `HarnessConfig.reattach`; v1/dsh attach to existing endpoint/
  token and resume pumps/observation; v2/attached has no managed child.
  Adopted stop re-verifies identity before signaling via pidfd/bounded kill.
  `RuntimeService::adopt_managed_children()` / `adopt_and_reap_managed_children()`
  and `AdoptionReport` expose T14 handoff; `recover()` does not auto-adopt.
- Clean stop now preserves active runtime-owned runs/progress/cancel intent
  nonterminal, wakes waiters (nonterminal record / typed Shutdown), aborts
  tasks, withdraws asks, stops children, clears ephemeral session projection
  before `ServiceStopped`, and leaves durable runs for next-start adoption/
  recovery. Closing phase prevents terminal writes/sends in send/recovery
  races. Explicit stop_harness/cancel semantics preserved.
- Independent review `t11-review` failed on reaper subreaper safety, shutdown
  waiter hang, Closing send/recovery races, ServiceStopped ordering and
  malformed child JSON invalidating state; all fixed with tests and re-reviewed
  PASS. Non-blocking follow-up: shutdown between recovery pre-send commit and
  its send-abort check may leave an attempt increment/new session while run
  stays nonterminal (T14 cleanup); door unpublish T12.

**Dependencies:** T05, T10.  
**Files likely touched:** core transport/supervisor (`oc.rs`/runtime service),
`recovery/adopt.rs`, reaper in `oc.rs`, core tests.  
**Estimated scope:** Medium/Large.

---

## T12 — Door server with protocol-4 headless command surface

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Move/implement the door server in the headless runtime:
loopback listener, auth/framing, endpoint publication, protocol-4 commands
(`ping`, `status`, `models`, `harness`, `run-prompt`, `run`, `runs`, `cancel`,
`subscribe`/`unsubscribe`, `settings`, `settings-set`, `shutdown`,
`open-workspace`/`new-chat` naming `gui-required:`), durable run frames and
error prefixes. GUI attachment itself is T13; no GUI is required here.

**Acceptance criteria:**
- [x] Raw-socket tests authenticate correctly, reject malformed/oversized/
      unknown requests, and exercise every headless command.
- [x] `run-prompt` returns an immediate durable id/state, idempotency keys
      dedupe, `run`/`runs`/`cancel`/run-subscriptions work across reconnect,
      and completion/progress use stable run ids; settings commands validate/
      persist via runtime; shutdown gracefully returns then stops.
- [x] `open-workspace`/`new-chat` return `gui-required:` when no GUI is
      attached; endpoint files are private/owned by this host and unpublished
      safely; no GPUI dependency.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 179 unit +
      7 adoption + 4 core + 21 door_wire + 27 recovery + 30 journal + 26
      permissions + 30 prompt + 19 service + 20 settings passed; `-p` same.
- [x] `cargo test --locked -p warp-agent` — app regression passed.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      version `0.1.123 is consistent`; Windows core check reported clean.

**Evidence and notes (2026-12-21):**
- New core `door.rs`/`protocol.rs`: protocol-4 loopback NDJSON server over
  RuntimeService with `DoorServer::start`/`serve`, handle wait/shutdown, kit
  auth/framing/MAX_LINE/token; token-first 0600 endpoint publication and
  content-matched safe unpublish. Token/prompt/transcript never logged or
  echoed. Reader owns BufReader cancel-safely; pushes via writer queue.
  Detached service-owned request handlers survive connection close so durable
  mutations finish; handlers prune and shutdown uses one overall 5 s deadline.
- Commands: ping 4; status with workspaces/harnesses/gui_attached false/run
  summary (legacy fields) and coalesced off-loop status pushes; models with
  refresh/lazy start/cache; harness namespace preserving legacy shapes with
  create External, fork ownership inheritance, send_prompt client-owned and
  raw, hidden-session refusal, typed rename/delete index updates; run-prompt
  immediate durable id/state with idempotency, defaults/session directory
  inference, external refusal; run/runs/cancel durable ids and stripped
  snapshots (no prompt/transcript); subscribe/unsubscribe per-connection
  filters + overflow/closed frames + stable run frames/reconnect; settings/
  settings-set full-snapshot validation and live persistence; shutdown answer
  then graceful stop; open-workspace/new-chat `gui-required:`. Workspaces are
  normalized at the door boundary.
- Hidden background sessions: runtime exposes hidden predicate (retired
  tombstones + active background run-created sessions); door filters raw
  harness events, status/session listings and refusals. T13 GUI attach/proxy
  and T14 host admission remain separate.
- Independent review `t12-review` failed on connection-close cancelling
  durable mutations, hidden sessions exposed, raw rename/delete routing and
  unnormalized workspaces; fixes plus settings full-snapshot, numeric filter,
  workspace/session mismatch, status-push offload, handler pruning/deadline
  and expanded wire tests (21) re-reviewed PASS. Non-blocking notes: transient
  pre-bind hidden SessionCreated/Status frame, rename adapter side effect
  before index check, tiny shutdown handler-spawn race, half-close drain
  behavior.

**Dependencies:** T01, T05–T11.  
**Files likely touched:** `crates/warp-agent-core/src/{door.rs,protocol.rs}`,
runtime service wiring, core wire tests.  
**Estimated scope:** Large.

---

## T13 — GUI attachment and UI-only command forwarding

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Add the exclusive GUI control connection: `gui-attach`,
`focus`/`gui-already-attached`, `gui-call`/`gui-reply`, timeout/disconnect
handling, and forwarding of `open-workspace`/`new-chat` to the attached GUI.

**Acceptance criteria:**
- [x] A fake GUI attaches exclusively; a second attach gets
      `gui-already-attached` and the first gets a `focus` push; disconnect/close
      clears attachment and UI commands return `gui-required:` again.
- [x] Attached GUI receives `gui-call` for each UI-only command and its
      `gui-reply` resolves the original caller; mid-call disconnect yields
      `gui-disconnected:` and never a false success; timeouts are bounded.
- [x] Concurrent requests/pushes do not corrupt in-flight reads; GUI
      connection close does not stop the runtime.

**Verification:**
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 184 unit +
      7 adoption + 4 core + 8 door_gui + 21 door_wire + 27 recovery + 30
      journal + 26 permissions + 30 prompt + 19 service + 20 settings passed;
      `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; standalone tree has no GPUI/Flow;
      app regression passed; version `0.1.124 is consistent`; Windows check
      reported clean.

**Evidence and notes (2026-12-21):**
- Door GUI state: exclusive `gui-attach` (success `{"attached":true,
  "gui_attached":true}`), idempotent same-connection attach, second live
  attach error prefix `gui-already-attached` + `focus` push to live GUI,
  liveness checked/pruned under the GUI lock, detach on close or writer
  failure, status `gui_attached` and status pushes. GUI can subscribe on its
  connection; close never stops runtime.
- UI-only proxying: `open-workspace`/`new-chat` with no GUI - `gui-required:`;
  attached GUI gets `gui-call` push with opaque correlation + normalized cmd
  + all original fields (no caller answer id); `gui-reply` with its own id,
  correlation and result/error is acked and resolves the original caller;
  non-object results wrap as `{"result": ...}`; malformed/non-attached/unknown/
  duplicate/late replies are rejected safely; mid-call disconnect yields exact
  `gui-disconnected: the Warp Agent window closed before answering`; timeout
  is injectable (default kit answer timeout), returns `unavailable: gui call
  timed out`, cleans pending, and does not detach a live slow GUI.
- Concurrent/out-of-order calls and pushes are isolated; shutdown with attached
  GUI + pending call sends subscribe-closed, resolves callers without false
  success and completes boundedly.
- Tests: new `tests/door_gui.rs` (8 raw-socket tests) + 5 door unit race tests;
  T12 wire 21 tests remain green. Independent review `t13-review` failed on
  liveness-outside-lock, focus-timeout detaching live GUI and writer-failure
  not detaching; fixes and added non-attached/malformed reply, detach status
  push, attached shutdown, race/backpressure tests re-reviewed PASS.
  Non-blocking notes: GUI command names exported in protocol; default focus
  timeout keeps old attachment; close/attach race test could add final status
  assertion.

**Dependencies:** T12.  
**Files likely touched:** core door/GUI-attach state, protocol helpers, core
GUI-attach tests.  
**Estimated scope:** Medium.

---

## T14 — CLI binary, service lifecycle, packaging and CI

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Add the `warp-agent-cli` console binary and its core version
helper; implement `serve`, `start`, `stop`, `doctor`, help/version,
single-owner auto-start, signals/logging, endpoint ownership and failure
reporting. Ship it as a second bin with explicit `gui_bin`, CI inputs for the
core crate/all bins/Windows, and no installer schema change.

**Acceptance criteria:**
- [x] `warp-agent-cli --help`/`--version` answer before state/logging and create
      no files; bare/unknown/usage errors exit 2; stdout/stderr and JSON rules
      hold for lifecycle commands.
- [x] `serve` runs one headless host, rejects an old v3 owner without stealing,
      handles signals/`shutdown` cleanly, stops children and unpublishes;
      `start` is idempotent/single-flight; `stop` never auto-starts; `doctor`
      is read-only and reports named failures; all commands are headless and
      never launch the GUI.
- [x] Cargo builds both bins; `app.toml` has explicit `gui_bin = "warp-agent"`;
      CI passes `core_crate: warp-agent-core`, `build_bins: true`,
      `windows: true`; the CLI stub/real binary has no GPUI dependency.

**Verification:**
- [x] `cargo build --locked --bins` — passed.
- [x] `cargo test --locked -p warp-agent --test cli_probe` (new lifecycle/help/
      version/serve/start/stop/doctor probes with scratch homes; `status` is
      covered in T15) — 15 passed.
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 185 unit +
      7 adoption + 8 cli_core + 4 core + 8 door_gui + 21 door_wire + 27
      recovery + 30 journal + 26 permissions + 30 prompt + 19 service + 20
      settings passed; `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; app full suite passed; standalone
      tree has no GPUI/Flow; version `0.1.125 is consistent`; Windows core/bin
      checks reported clean.
- [x] CI YAML inputs reviewed in `.github/workflows/ci.yml`.

**Evidence and notes (2026-12-21):**
- New core `client.rs` (blocking protocol-4 client with auth/ping/request/
  pushes/timeouts, ready/old/auth/absent classification, wide-version guard),
  `host.rs` (cross-platform OS file locks `instance.lock`/`start.lock`,
  signal watchers installed before runtime/recovery, admission re-probe +
  port-aware `DoorServer::start_admitted` publish callback, adoption+reaper+
  recover, door shutdown/signals, cleanup on failed door start), and
  `doctor.rs` (nine stable read-only check ids for settings/runtime/runs/
  permissions/endpoint v4/harness executables/orphans/data+log dirs; no file/
  log creation). `version_line()` added; door status gained additive `pid`.
- New `src/bin/warp-agent-cli.rs` imports only core/kit/serde/std; commands
  `serve`, `start [--json]`, `stop [--json]`, `doctor [--json]`, help/version
  before paths/logging, strict exit 0/1/2; `start` spawns self `serve`
  detached (null stdio, Unix process group, Windows CREATE_NO_WINDOW), uses
  `start.lock` single-flight and typed JSON; `stop` never auto-starts/kills;
  `serve` treats live v4 endpoint as idempotent success and refuses old/
  unknown owners with the documented message. `WARP_AGENT_DISABLE_REAP=1` is
  a test-only guard for the process-table sweep; adoption still runs.
- Packaging: Cargo `default-run = "warp-agent"`, `app.toml` `gui_bin`, CI
  inputs `core_crate: warp-agent-core`, `build_bins: true`, `windows: true`;
  tokio `signal` feature enabled (existing dep); docs/cli.md + ADR-0014 +
  README/AGENTS updated for the CLI-owned host (T25 will finalize docs/
  cross-app contract).
- Tests: new `tests/cli_probe.rs` (15 process tests: help/version/no files,
  usage/no files, start JSON/idempotence/concurrent one-host, stop absent,
  stale endpoint, old-v3 refusal/during-startup race, signal during recovery,
  foreground serve shutdown/signals, doctor clean/read-only/invalid settings/
  state/runs/permissions/missing harness/v3/unusable dirs, packaging/source/
  CI guard) and core `cli_core_probe.rs` (8: version, lock/start flight, client
  v4/pushes/old-v3/timeout, door ready/absent, same-port stale admission).
- Independent review `t14-review` failed on admission race during recovery,
  late signal installation/startup child leak, ADR contradiction, then same-
  port stale-endpoint false-owner detection; all fixed with failing probes and
  re-reviewed PASS. Caveats: Windows signal/detached-spawn runtime behavior
  compiled but not executed on Linux; transitional legacy GUI v4 endpoint
  handling belongs to T22/T25; T15/T16 command surfaces remain.

**Dependencies:** T12 (and T04/T10 host/runtime).  
**Files likely touched:** `src/bin/warp-agent-cli.rs` (+ small CLI modules),
`crates/warp-agent-core/{build.rs,src/lib.rs}`, `Cargo.toml`, `app.toml`,
`.github/workflows/ci.yml`, `tests/cli_probe.rs`.  
**Estimated scope:** Large.

---

## T15 — CLI query/read commands, JSON and exit-code contract

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Implement the host-backed read/query CLI surface: `status`,
`models`, `runs`, `runs show`, `workspace list`, `chat list`, `chat show`,
`harness list`, `harness health`, with no auto-start, human output and one
`--json` document per command.

**Acceptance criteria:**
- [x] Commands connect passively, never start a host, and report the named
      not-running error/exit 1 when absent; `--json` is valid/one document and
      human output matches the documented fields for each command.
- [x] Unknown ids/refusals exit 1; usage errors exit 2; stdout carries normal
      data and stderr errors only; no progress lines leak into JSON.
- [x] Read-only `harness`/`runs` output does not include prompts/transcripts
      except explicit `chat show` output (bounded/documented).

**Verification:**
- [x] `cargo test --locked -p warp-agent --test cli_probe` — 25 passed.
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 390 tests
      (185 unit, 7 adoption, 8 cli_core, 4 cli_query, 4 extraction, 8
      door_gui, 21 door_wire, 27 recovery, 30 journal, 26 permissions, 30
      prompt, 20 service, 20 settings); `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; `cargo build --locked --bins` passed;
      app full suite passed; standalone tree has no GPUI/Flow; version
      `0.1.126 is consistent`.

**Evidence and notes (2026-12-21):**
- Core `query.rs`: typed report/row structs and payload mappers for status,
  models, runs/run, workspaces, chats/chat-show (typed `TranscriptView`,
  newest 200 bound), harness list/health; CLI `src/bin/warp-agent-cli/read.rs`
  renders JSON and human from the same data. All read commands use passive
  `DoorClient::connect_in` only: no start/ensure/serve/start.lock/logging.
  Absent host exact named error exit 1; old-v3/auth/timeout named errors exit
  1; strict parsing/usage/empty IDs exit 2; JSON one document stdout, errors
  stderr.
- Commands: `status`, `models [--harness] [--refresh]`, `runs [--limit]`,
  `runs show <RUN>`, `workspace list`, `chat list [--harness]`,
  `chat show <SESSION>`, `harness list`, `harness health <ID>`. Chat list
  filters runtime-owned only and hidden/external/unmanaged excluded; runs
  summaries exclude prompts/transcripts/results, snapshots omit prompts;
  chat show is the explicit transcript command with documented 200-message
  bound (applied after door fetch) and explicit-only access.
- Contract nuance: read commands never start the host/create host logs/data
  themselves, but the connected host may start a harness/rewrite
  `cache/models.json` for `models` (cache miss/empty/`--refresh`) and for
  explicit `chat show`; documented and covered by real-host fake-opencode
  tests. Other reads are whole-home snapshot read-only.
- During tests, found and fixed an async-worker drop of stopped harness
  handles (private tokio runtime panic) in both `shutdown` and normal
  `stop_harness`; regression test uses a harness owning a private runtime.
- Tests: `tests/cli_probe.rs` 25 (T14 lifecycle 15 + T15 10) and core
  `cli_query_probe.rs` 4. Independent review `t15-review` failed on false
  "never starts harness/creates files" claims and missing real side-effect
  tests, then on the incomplete `stop_harness` drop fix; all fixed and
  re-reviewed PASS. Minor documented nuances: `models --refresh` without
  harness is door `invalid:` exit 1; chat-show bound after fetch; harness
  health uses door default workspace.

**Dependencies:** T14.  
**Files likely touched:** CLI command modules/`src/bin/warp-agent-cli.rs`,
`tests/cli_probe.rs`.  
**Estimated scope:** Medium.

---

## T16 — CLI action commands and auto-start policy

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Implement action commands: `run` (new/follow-up `--session`,
`--background`, `--no-wait`, reconnect/idempotent wait), `cancel`,
`workspace open`, `chat new`, `harness start`/`stop`/`call`. Auto-start only
these actions; surface `gui-required:`/`gui-disconnected:`; never launch a GUI.

**Acceptance criteria:**
- [x] `run` ensures the host, creates a runtime-owned run, waits/reconnects
      idempotently, exits 0 on completion and 1 on failed/cancelled/
      interrupted, handles `--no-wait`/`--background`; an external `--session`
      is refused as invalid.
- [x] `workspace open`/`chat new` ensure the host then report named
      `gui-required:` without a GUI; `cancel` uses the durable id and reports
      terminal states; `harness start` auto-starts while stop/call do not.
- [x] Read-only commands still never auto-start; no action launches the GUI;
      usage/unknown-arg errors create no state and exit 2.

**Verification:**
- [x] `cargo test --locked -p warp-agent --test cli_probe` — 39 passed.
- [x] `cargo test --locked -p warp-agent-core` — manifest-path core: 390 tests
      (185 unit, 7 adoption, 8 cli_core, 4 cli_query, 4 extraction, 8
      door_gui, 21 door_wire, 27 recovery, 30 journal, 26 permissions, 30
      prompt, 20 service, 20 settings); `-p` same.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — passed.
- [x] `cargo fmt --all --check` — passed; both bins build; app full suite
      passed; standalone tree has no GPUI/Flow; version `0.1.127 is
      consistent`.

**Evidence and notes (2026-12-21):**
- New CLI `actions.rs`; main dispatches run/cancel, read module delegates
  workspace open/chat new/harness start|stop|call. Strict parsing/usage exit 2
  before state; only run/workspace open/chat new/harness start ensure the host;
  read/cancel/stop/call remain passive; no GUI launch.
- `run`: forwards only supplied fields (`workspace` incl general, `session`,
  `harness`, `model`, `variant`, `background`, generated idempotency key);
  `--no-wait` prints durable `{run,state}`; default polls same durable run,
  human completed prints only final assistant text, JSON prints one typed
  snapshot, exits 0 completed/1 failed/cancelled/interrupted with errors on
  stderr; reconnect requeries the same run and only resubmits the same
  idempotency key on `not-found`, never a second turn; 300 s wait/10 s reconnect
  bounds. External `--session` invalid.
- `cancel`: passive durable id, resends after connection loss, re-polls pending
  cancel to terminal (60 s), exit 0 only terminal cancelled, 1 for unknown/
  non-cancelled terminal/timeout; JSON `{run,state,cancelled,error?}`.
- `workspace open`/`chat new`: auto-start + door proxy, strip framing, surface
  gui-required and fake-GUI proxied results; real-host fake-GUI proxy tests.
  `harness start` auto-starts; stop/call passive; call validates JSON object
  locally and strips answer framing; harness start real-host fake-opencode
  test, stop leaves host running.
- Tests: CLI probe 39 (T14 15 + T15 10 + T16 14) covering no-wait/background/
  follow-up field forwarding, wait output/terminal states, reconnect/requery/
  resubmit idempotency, cancel states/passivity, GUI-required/proxy,
  harness call/start/stop, passive absent no files, action usage/no state,
  source guard. Independent review `t16-review` PASS with only a docs/USAGE
  wording fix (stop/doctor not lumped into the not-running read error), applied
  and rechecked. Non-blocking notes: wait-reconnect bound param/doc minor
  duplication, accepted-state validation edge, leading-dash free-text
  strictness; CLI-level real-host run completion/cancel remains covered via
  fake-door/runtime probes.

**Dependencies:** T15, T13.  
**Files likely touched:** CLI command modules/`src/bin/warp-agent-cli.rs`,
`tests/cli_probe.rs`.  
**Estimated scope:** Medium/Large.

---

## T17 — warp-flow client autostart, protocol 4 and error taxonomy

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Update `warp-flow-core`'s agent door client and run dispatch:
require protocol 4, use the shared ensure helper only for actual run dispatch
(host driver and `warp-flow-cli`), keep catalog/passive reads passive, classify
pre-session startup/auth failures as `DoorUnavailable`, and preserve Flow's
session creation/send_prompt ownership path.

**Acceptance criteria:**
- [x] Flow run dispatch starts a fake headless CLI on demand and never launches
      a GUI; render/catalog paths do not spawn; missing CLI/spawn failure/v3
      owner/timeout become named `DoorUnavailable` and no session is created.
- [x] Endpoint/token rotation is retried while starting; post-session transport
      loss remains Flow's existing failed-attempt path; protocol 4 is required
      and v3 rejected.
- [x] `harness create`/`send_prompt` behavior is unchanged; Flow never calls
      run-prompt/open-workspace/new-chat; tests prove its session remains
      external/client-owned.

**Verification:**
- [x] `cargo test --locked -p warp-flow-core --test door_probe` — 30 passed.
- [x] `cargo test --locked -p warp-flow-core` — 345 lib + 13 bump + 4 chain +
      30 door + 19 merge + 48 review + 9 run + 12 template passed.
- [x] `cargo test --locked -p warp-flow` — full app suite passed, including
      `client_autostart_probe` (3/3).
- [x] `cargo clippy --locked --all-targets -p warp-flow-core -p warp-flow -- -D warnings`
      — clean.
- [x] `cargo fmt --all --check` — clean.
- [x] `cargo run --locked --bin warp-flow-cli -- run <issue-dir> --dry-run` —
      passed on tracked `.scratch/audit-fixes` in a temporary clean worktree
      (exit 0, "dry run: nothing was run"); `.scratch/bump-gate` was closed.

**Evidence and notes (2026-12-21):**
- `DoorClient::connect`/`local` now authenticate, ping, and require protocol 4
  plus app `warp-agent`; v3/unknown/foreign/missing-version owners fail with
  named `DoorUnavailable` and update/restart guidance. Pre-session auth/
  handshake failures are DoorUnavailable; post-session transport loss stays
  Flow's failed-attempt/Harness path.
- Added passive `local_in`/`local_endpoint_in`/`read_catalog_in`/
  `DoorHarnessFactory::local_in` seams and run-only `ensure_started*` APIs
  delegating to the T02 kit agent helper (shared registry-only companion
  resolution, detached spawn, protocol-4 probe, single-flight). Flow retries
  auth/token rotation while starting within the bounded deadline. Host driver
  and real `warp-flow-cli run` use ensure; dry-run, catalog, UI and gate-only
  paths remain passive. Wiring updated in `src/host.rs`/CLI; lazy per-step
  ensure in the factory.
- Home resolution mirrors kit platform precedence (`USERPROFILE` first on
  Windows, `HOME` elsewhere; empty skipped) so client, registry and spawned
  host use the same agent dir; cross-platform helper test added.
- Ownership path unchanged: Flow still uses `harness create`/`send_prompt`;
  runtime/source guards forbid run-prompt/open-workspace/new-chat/run/runs/
  cancel/adoption; fake-door records prove it. Tests cover v4 accept, v3/
  unknown/missing-app/ping-refused rejection, missing/spawn/timeout/auth
  failures -> DoorUnavailable with no session, token rotation retry, post-
  session failure, catalog/dry-run passivity, fake CLI once/no GUI, host+CLI
  autostart probes. Test HOME mutation serialized via HOME_LOCK.
- Independent review `t17-review` failed on Windows HOME/USERPROFILE
  precedence mismatch and unsafe parallel HOME mutation; both fixed and
  re-reviewed PASS. Coordination item (not T17 code): warp-flow pins
  kits-v0.2.203 / lock source while local path overrides carry protocol 4;
  kit tag/pin publication must align with T22/T25/CI.

**Dependencies:** T12, T14, T02.  
**Files likely touched:** `crates/warp-flow-core/src/door.rs`,
`crates/warp-flow-core/tests/door_probe.rs`, `src/host.rs`,
`src/bin/warp-flow-cli.rs`.  
**Estimated scope:** Medium/Large.

---

## T18 — warp-flow UI copy, docs and ownership/gate probes

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Update warp-flow's user/CLI copy and docs to the headless
runtime/auto-start world; verify Flow's workflow gates, waiting states and
retry budgets are unchanged; keep the titlebar Open Warp Agent action and its
independent server door untouched.

**Acceptance criteria:**
- [x] Waiting/error/catalog copy no longer requires a running Warp Agent GUI
      and names the headless CLI/update path; README/AGENTS/ADR-0011/app.toml
      reflect protocol 4, companion autostart and the Flow-owned session rule.
- [x] Flow's gate/question/approval/pause/retry tests remain unchanged and
      green; no new auto-approval or auto-allow is applied to Flow workflow
      gates; catalog reads remain passive.
- [x] Titlebar GUI link and warp-flow's own protocol-1 server are unchanged.

**Verification:**
- [x] `cargo test --locked -p warp-flow` — all passed (222 lib, 12 CLI unit,
      all probes; door 16, run 15, workflow 27, client_autostart 3).
- [x] `cargo test --locked -p warp-flow-core` — 345 lib + 13 bump + 4 chain +
      30 door + 19 merge + 48 review + 9 run + 12 template passed.
- [x] `cargo clippy --locked --all-targets -p warp-flow -p warp-flow-core -- -D warnings`
      — clean.
- [x] `cargo fmt --all --check` — clean.

**Evidence and notes (2026-12-21):**
- UI copy: door-wait reason and warning now say the headless Warp Agent
  runtime is unavailable; Resume starts the registered `warp-agent-cli` on
  demand and names `warp-agent-cli start` for a stopped runtime / update-
  reinstall for a missing or old companion. Catalog-empty copy names the
  headless runtime, `warp-agent-cli start`, and update/reinstall; read remains
  passive. Catalog note gained an accessible id/status/aria label.
- README/AGENTS/app.toml/ADR-0011 updated for protocol 4, CLI-owned headless
  host, companion autostart (run dispatch only), passive catalog/watchers,
  pre/post-session error taxonomy, Flow-owned external `harness create`/
  `send_prompt` sessions (no run-prompt/open-workspace/new-chat/adoption), and
  GUI only as a person-facing titlebar/About launcher. No run or client path
  launches the GUI.
- Flow's workflow gates/questions/approvals/pause/retry and retry budgets were
  not changed; no auto-approval/auto-allow; titlebar `Open Warp Agent` and
  Flow's protocol-1 server files untouched (source guard added). Tests updated
  only for copy/accessibility/passivity guards; old GUI-requiring strings are
  absent.
- Independent review `t18-review` failed only on a false absolute "only Flow
  path that launches the GUI" doc claim (About's generic Open button also
  launches the GUI); AGENTS/README wording scoped to run/client paths and the
  minor Resume copy clarified; rechecked with run_probe/fmt. No behavior drift.

**Dependencies:** T17.  
**Files likely touched:** `src/ui/actions.rs`, `src/ui/run.rs`,
`src/ui/screens/workflow.rs`, `src/ui/chrome.rs`, `tests/run_probe.rs` /
actions probes, `README.md`, `AGENTS.md`, `app.toml`, ADR-0011.  
**Estimated scope:** Medium.

---

## T19 — Warp Station headless AI client path

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Switch Warp Station's agent client to protocol 4 and the
headless CLI: resolve/ensure the companion for explicit background actions,
keep watchers/catalog passive, handle async run-prompt/run/cancel/subscribe via
durable ids and reconnect/idempotency, and never launch the GUI for background
work.

**Acceptance criteria:**
- [x] Background summary/wand/tag actions spawn/reuse a fake headless CLI and
      never the GUI; monitor/watcher and passive catalog paths never start a
      host; missing companion/driver errors are named/once.
- [x] Protocol-4 submit returns/uses a durable run id; completion is observed
      via push/query; cancel targets that id; reconnect after host loss
      re-queries/resubmits with the same idempotency key and does not duplicate
      the turn; empty-answer retry no longer creates a second run.
- [x] Old v3 doors are rejected; auth races/endpoint rotation retry while
      starting; Station settings, queued-run order, summaries/auto-commit and
      tagging behavior remain unchanged.

**Verification:**
- [x] `cargo test --locked --manifest-path crates/warp-station-core/Cargo.toml`
      — 318 lib + 8 cli + 12 git + 17 merge + 2 spawn + 17 warp_headless
      passed. (The standalone core crate is not a workspace member; the card's
      `-p warp-station-core` cannot resolve its dev-deps, so the repo's
      manifest-path form was used.)
- [x] `cargo test --locked -p warp-station` — full app suite passed (incl.
      `worktrees_probe`, new `warp_headless_probe` 5/5, `warp_approval_probe`
      1/1).
- [x] `cargo clippy --locked --all-targets -p warp-station -- -D warnings` and
      core manifest-path clippy — clean.
- [x] `cargo fmt --all --check` — clean.

**Evidence and notes (2026-12-21):**
- Warp Station commit `ef24e42` (version 0.1.166), paired with warp-agent
  cross-app door contract commit `f6388fc` (version 0.1.131). Core standalone
  `Cargo.lock` had stale 0.1.154 vs manifest 0.1.165; synced one version line
  so `--locked` core gates run.
- `warp-station-core/src/warp.rs`: protocol-4 auth+ping requires version 4 +
  app `warp-agent`, rejects old/unknown owners with guidance; passive
  `connect`/watchers/catalog vs new `connect_or_start*` using shared T02 kit
  ensure helper (registry companion, detached spawn, bounded wait, token
  rotation retry, single-flight, no GUI/PATH fallback); `PromptRun` with
  stable idempotency across reconnect/requery/resubmit; `run_prompt_durable`
  observes terminal through run-state/progress pushes and `run` queries;
  cancel targets durable run id before/after reconnect; typed Completed/
  Failed/Cancelled/Interrupted; empty completed answer is terminal/no retry.
  Existing model/harness/status shapes and permission/form reply connections
  preserved; legacy `connect_or_launch` documented as GUI-only for T20.
- `src/net.rs`/`src/store/mod.rs`: summary/wand/tag/bulk-tag background
  actions use ensure and PromptRun with one globally unique `next_ai_key`
  (pid+nanos+seq) per logical action; summary/wand append event id, bulk-tag
  attempts derive from one action key, single tags fresh. Store readiness
  resolves companion via kit; `warp_launch` remains GUI-only; queued order/
  summaries/auto-commit/tags/settings unchanged. `LoadModels` passive except
  explicit refresh; watcher/harness catalog passive.
- Hidden background asks: warp-agent door now forwards only permission/
  question ask lifecycle harness frames for hidden sessions and allows
  reply_permission/reply_form/permissions/forms while suppressing transcripts
  and other hidden frames; new door_wire test proves it. Station fake-door
  probes assert hidden permission/question asks surface named `WandApproval`
  cards with no auto-answer and replies reach the door; `warp_approval_probe`
  renders/answers cards in the real window.
- Tests: new core `warp_headless_probe` 17, app `warp_headless_probe` 5,
  `warp_approval_probe` 1, `tests/common` fake GUI+companion fixtures; updated
  existing probe fixtures and fake doors (per-connection threads in
  worktrees); split_probe fixture race fixed; source guards check background
  arm autostart/no GUI/forbidden verbs.
- Independent review `t19-review` failed on hidden background asks being
  dropped (dead approval flow) and idempotency keys reused across Station
  restarts; fixed via cross-app door contract and unique action keys, then
  re-reviewed PASS. Non-blocking follow-ups: tag runs still ignore harness
  events (unchanged; no card for tag asks), subscribe-before-submit is
  fire-and-forget, pending ask not replayed after a connection drop, T20 copy
  pending.

**Dependencies:** T12, T14, T02.  
**Files likely touched:** `crates/warp-station-core/src/warp.rs`, `src/net.rs`,
`src/store/mod.rs` (AI readiness/model loads), tests/fake wrappers.  
**Estimated scope:** Large.

---

## T20 — Warp Station UI actions, fixtures, copy and docs

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Update Station's window actions and readiness split: ensure
CLI + GUI for `open-workspace`/`new-chat`/worktree chats, handle
`gui-required:`/`gui-disconnected:`, keep titlebar GUI launch, update copy and
all test/probe fixtures for the companion binary and protocol 4.

**Acceptance criteria:**
- [x] Open/window/worktree UI actions ensure/launch the GUI (never treat
      headless start as opening a window), send the right command after attach/
      retry, and surface named errors instead of false success.
- [x] Titlebar/Open Warp Agent launches/focuses the GUI; background AI still
      requires only CLI; readiness/repair text names update/reinstall when the
      companion is missing.
- [x] Test fixtures include the companion beside fake `warp-agent`; existing
      probes pass; README/AGENTS/app.toml/copy are updated; no new Station
      setting or AI solve behavior changes.

**Verification:**
- [x] `cargo test --locked --manifest-path crates/warp-station-core/Cargo.toml`
      — 318 lib + 8 cli + 12 git + 17 merge + 2 spawn + 26 warp_headless
      passed (manifest-path form because the standalone core crate is not a
      workspace member).
- [x] `cargo test --locked -p warp-station` — full app suite passed (lib 128,
      `warp_headless_probe` 10, `warp_ui_actions_probe` 1,
      `warp_approval_probe` 1, `worktrees_probe` 17, all others green).
- [x] `cargo clippy --locked --all-targets -p warp-station -- -D warnings` and
      core manifest-path clippy — clean.
- [x] `cargo fmt --all --check` — clean.

**Evidence and notes (2026-12-21):**
- Warp Station commit `642e2ef` (version 0.1.167). Core `Cargo.lock` keeps only
  the required version line sync; no new dependencies.
- Core `warp.rs`: removed legacy `connect_or_launch`; split passive `connect`,
  CLI `connect_or_start*`, and explicit GUI helpers. `open_workspace_window*`
  ensures CLI, checks attach, sends open-workspace when attached, else launches
  registered GUI with folder and waits boundedly for attach, skipping duplicate
  open; `new_chat_window*` sends one new-chat with checkout workspace;
  `launch_gui_window` titlebar helper launches GUI directly without CLI/door.
  `gui_attached_within` bounds status probes by remaining `UI_ATTACH_DEADLINE`
  (15 s) and propagates errors; named "Warp Agent window could not be opened"
  errors for launch/attach failure; gui-required/gui-disconnected propagate.
- App: `WarpOpen`/`WorktreeNewChat` use window helpers, new `WarpAgentWindow`
  titlebar command; store readiness split `warp_ready` (companion CLI),
  `warp_launch` (GUI), `warp_window_launch` (GUI resolved/paired with
  companion; update/reinstall repair when missing), `open_warp_agent_window`
  (titlebar direct). Summary copy distinguishes switch-off vs enabled-but-
  companion-missing; settings/overview/worktrees/launchers/window copy updated
  to headless runtime/update-reinstall; no new settings or AI solve changes.
- Fixtures/probes: shared fake GUI+companion; worktrees probe protocol-4
  gui_attached; app headless probe + new `warp_ui_actions_probe` (real window
  titlebar/window actions, missing companion repair, summary states); core
  headless probe 26 includes UI helper/attach deadline/error tests; existing
  probes updated and green.
- README/AGENTS/app.toml updated; docs distinguish missing companion (copy
  names warp-agent-cli/update-reinstall) from old/unknown/stale companion
  (action connection refused with restart/update Warp Agent guidance), scope
  fixture claims, note folder-launch assumption and titlebar single-instance
  focus. Independent review `t20-review` failed on summary missing-companion
  copy and old-door/missing-companion doc conflation; fixed with probes and
  re-reviewed PASS. Non-blocking: UI_ATTACH_DEADLINE doc wording includes CLI
  ensure time (budget now starts before ensure).

**Dependencies:** T19.  
**Files likely touched:** `src/store/mod.rs`, `src/main.rs`,
`src/ui/{window,launchers,worktrees,settings,summary}.rs`, tests fixtures,
README/AGENTS/app.toml.  
**Estimated scope:** Large.

---

## T21 — GUI protocol-4 client adapter layer

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Build the GUI-side client layer for the existing store seam:
protocol-4 connection/auth, `gui-attach`, event/subscription bridge, runtime
session/run/settings/ask commands, reconnect/reply IDs, and fake-door probes.
It must not own harnesses or block the GPUI thread.

**Acceptance criteria:**
- [x] A fake protocol-4 door drives attach, status/settings/session snapshots,
      event subscriptions, runtime-owned prompt submission, run state/cancel,
      permission/question replies and GUI command forwarding through the
      adapter; no GPUI type is used in the core protocol code.
- [x] The adapter preserves event ordering/id correlations and handles door
      disconnect/timeout/auth rotation with named states; it never creates a
      session for an event or auto-answers an ask.
- [x] Legacy GUI runtime remains default during this task; tests prove the new
      adapter independently with scratch data and fake door/CLI.

**Verification:**
- [x] `cargo test --locked -p warp-agent` — 50 green result groups incl.
      `client_adapter_probe` 15/15; legacy app suite green.
- [x] `cargo test --locked -p warp-agent-core` — 391 tests; standalone
      manifest path same 391.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — clean; `cargo fmt --all --check` clean; `cargo build --locked --bins`
      passed; standalone tree has no GPUI/Flow; version `0.1.133` consistent.

**Evidence and notes (2026-12-21):**
- New `src/client.rs` exported as `pub mod client` (not wired into `run()`;
  legacy `oc::spawn_net_thread` + Store default untouched until T22). One
  dedicated OS thread/current-thread Tokio runtime owns the connection;
  endpoint files only read; no GPUI/Store imports, listener, harness/child
  spawn, filesystem writes, or `shutdown` send.
- Seam: `ClientRuntime::{spawn,spawn_with}` -> `ClientSender` commands
  (`request`, `reconnect`, `status`, `settings`, `settings_set`, `models`,
  `sessions`, `session`, `runs`, `run`, `run_prompt`, `cancel`, `subscribe`,
  `unsubscribe`, `harness_call`, `permissions`, `forms`, `reply_permission`,
  `reply_form`, `gui_reply`) returning `ClientReply`; ordered `ClientEvent`
  lane (`State`, `Push`, `GuiCall`, `Focus`, `AttachFailed`, `Shutdown`);
  `ClientState`/`ClientError` named states. Request IDs per connection with
  out-of-order answer matching; pushes preserve wire order.
- Protocol: auth welcome, exact protocol-4 + app `warp-agent` ping (v3/
  unknown -> OldOwner), exclusive gui-attach/refusal/focus, token rotation
  reread, total absolute connect/auth/ping/attach deadline, bounded frame reads
  (`MAX_LINE+1`), old connection closed/released before backoff/reconnect,
  request timeout drops connection, unexpected disconnect retries bounded,
  explicit shutdown stops retry, pending prompts never replayed, subscriptions
  per-connection (T23 reconciliation owns re-subscribe), no auto-answer/arming/
  session-from-event.
- Tests: new `tests/client_adapter_probe.rs` (15: attach/snapshots/run/cancel,
  second attach/focus, push order/id correlation, run-prompt disconnect no
  resend, explicit asks/no session-from-event, gui-call/reply, v3/unknown,
  auth rotation/timeouts, oversized frame, timeout+delayed-detach reconnect,
  pre-ping push deadline, unexpected disconnect/graceful shutdown, scratch
  HOME default endpoint, legacy-default/source guards) + fake protocol-4 door
  `tests/client_support/mod.rs`. Independent review `t21-review` failed on
  unbounded reads, stale connection during backoff/reconnect, per-op handshake
  deadlines, vacuous assertion, HOME test race, weak source guard; all fixed
  with regression probes and re-reviewed PASS. Non-blocking doc duplication/
  `reconnect` wording notes.

**Dependencies:** T12, T13.  
**Files likely touched:** `src/client.rs` (new), store/client event bridge
types, new test probe/support, core protocol types.  
**Estimated scope:** Medium/Large.

---

## T22 — GUI cutover: attach, remove embedded runtime/door, runtime-backed chats/settings/asks

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Cut the desktop app over to the runtime: ensure/attach the
CLI at startup, remove the in-process harness/net-thread/door/reaper owner,
use the client adapter for chat prompts (runtime-owned path), streaming,
models, settings read/write, permissions/questions, single-instance focus and
launch-folder forwarding; close only detaches. Move the Flow sheet to its
GUI-owned runtime. This is the central atomic cutover.

**Acceptance criteria:**
- [x] Cold start ensures/attaches a fake CLI and opens a working window; the
      GUI process spawns no harness/child, opens no door listener/endpoint and
      has no embedded runtime fallback; old v3 owner is refused with a clear
      error; no dual owner exists.
- [x] Chat send/stream/cancel, models, settings save (all existing save sites),
      permission/question cards and auto-allow display work through the runtime;
      UI never arms/auto-answers; runtime owns settings and UI writes only
      `ui.json`.
- [x] Closing the window leaves CLI/runtime work alive; reopening attaches and
      shows runtime-owned chats; single-instance focus/launch folders work;
      the Flow sheet still works via its own door runtime.
- [x] Existing business/UI tests updated only at transport seams pass; no
      direct writes to settings/cache/endpoint/runtime files remain in GUI.

**Verification:**
- [x] `cargo test --locked -p warp-agent` — 52 green result groups incl.
      `runtime_cutover_probe` 7/7, `startup_cutover_probe` 5/5,
      `client_adapter_probe` 15/15 and legacy UI/business probes.
- [x] `cargo test --locked -p warp-agent-core` — 14 groups incl. new door_wire
      ask test; standalone manifest same 14 groups.
- [x] `cargo build --locked --bins` — passed.
- [x] `cargo clippy --locked --all-targets -p warp-agent-core -p warp-agent -- -D warnings`
      — clean; `cargo fmt --all --check` clean; standalone tree has no
      GPUI/Flow; version `0.1.136` consistent.

**Evidence and notes (2026-12-21):**
- New `src/startup.rs`/cutover in `src/lib.rs`: production `run()` resolves/
  ensures `warp-agent-cli` through the shared kit helper (registry only),
  spawns T21 ClientRuntime, waits for attach, opens the window; missing
  companion/old v3/unknown/auth/timeout show a visible named GPUI startup error
  window (with close/quit handler) and never fall back to an embedded runtime.
  Second launch does not open a window: it forwards focus and launch folders as
  `open-workspace` via the attached GUI's gui-call/gui-reply path. Production
  startup no longer calls reaper/`try_forward`/`oc::spawn_net_thread` or owns a
  door/endpoint/harness child.
- Runtime store (`src/store/runtime.rs`, `Store::build` runtime mode): skips
  legacy local settings/cache reads and init, subscribes to runtime pushes,
  requests settings/status/models/asks snapshots, sends runtime-owned
  `run-prompt` first/follow-up turns with durable run id and idempotency,
  streams harness events into existing transcript state, maps run sessions to
  tiles/sidebar without duplicates, cancels by durable run id, opens runtime
  transcripts, routes all six settings save sites through `settings-set` with
  surfaced errors, and applies runtime settings (including theme/fonts/
  reduced motion/tooltip) without saving. UI writes only `ui.json`; runtime
  mode never writes settings/cache/endpoint/runtime files. Runtime snapshot
  status is authoritative for runtime-origin workspaces/sessions with
  provenance so presentation workspaces (General/ui.json/open-workspace/
  launch folders) survive; stale runtime rows/tiles are pruned without
  dropping in-flight prompts; mixed harness tags/external filtering/status
  pushes and runtime delete are handled.
- Asks/auto-allow: protocol 4 adds `asks` command, `status.asks`, `ask`
  asked/updated/resolved/reply-failed pushes with records/auto-allow policy
  (documented in docs/cli.md; door_wire/protocol tests). Runtime owns policy;
  GUI draws cards/countdowns, never arms/counts/auto-answers; manual replies
  go through harness `reply_permission`/`reply_form` using the asking session
  while placing subagent cards in the root; failed/withdrawn/reply-failed
  states keep cards retryable and countdown cleared; question replies covered.
- Close detaches only (stops local client/Flow worker, saves `ui.json`, no
  host shutdown/StopServer/settings.save); runtime work survives; reopening
  attaches and reloads runtime-owned chats/transcripts. Flow sheet unchanged
  on its own GUI-owned runtime/door. Existing legacy probes remain green via
  legacy store seam; T24 will remove legacy transport/features.
- Tests: runtime_cutover_probe 7 (subscription filtering/order; corrupt
  settings/cache untouched; runtime prompts/streaming/cancel/settings asks;
  reopen metadata/follow-up/subagent ask/ReplyFailed/question reply; cold start
  saved ui intentions/opencode-v2/theme; ask-before-status/owner-directory;
  status pruning/mixed/external/runtime delete; origin provenance/in-flight
  guard), startup_cutover_probe 5 (missing companion, v3 refusal, cold start,
  second-launch focus, actual launch-folder forwarding + visible error view
  close/quit), door_wire ask wire test, fake-door subscription support.
  Independent review `t22-review` failed over multiple rounds on subscription,
  legacy child spawns/local reads, session registration/open, ask dedupe/
  withdrawn/failed replies, model refresh, startup error surface, status
  authority, workspace pruning/General loss, subagent reply session and
  history metadata; all fixed with probes and re-reviewed PASS.
- Known T23/T24 handoffs (not T22 blockers): reconnect/re-subscribe/
  reconciliation, recovered run mapping/cancel, gui-call new-chat auto-send
  semantics, external Flow event filtering under wildcard subscribe, second-
  launch control race/pending-ask restoration; worktree prepare in runtime
  send, MCP/repo/agent/command catalogs and legacy Store/net/door cleanup and
  probe migration. Minor test gaps: door-level ask updated/reply-failed push
  and hidden-session ask-push suppression tests; `settings` Start-row probe
  folded into cold-start v2 test.

**Dependencies:** T21, T08 (and T06/T07/T12/T14).  
**Files likely touched:** `src/lib.rs`, `src/client.rs`, `src/store/mod.rs` and
store handlers, `src/settings.rs`, removal of legacy compatibility code from
`crates/warp-agent-core/src/{ipc,oc}.rs`, `src/flow*` runtime move, UI
startup/settings/permission wiring.  
**Estimated scope:** Large (atomic cutover; split internal commits along
chat/session transport, settings/asks, Flow-sheet relocation if needed; do not
land dual runtime owners).

---

## T23 — GUI reconnect/recovery, recovered sessions and UI-only commands

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Add runtime loss/reconnect handling and the attached-GUI
command server: reconcile after CLI crash/restart without duplicate prompts,
surface recovered runtime-owned chats and pending asks (hidden background runs
stay hidden), respect intentional host shutdown, and serve
`open-workspace`/`new-chat` via `gui-call`/`gui-reply`
plus focus/second-instance behavior.

**Acceptance criteria:**
- [x] Unexpected CLI loss triggers bounded reconnect/ensure and a full
      snapshot/re-subscribe reconciliation; no prompt is resent; recovered
      results/chats and pending asks appear once; graceful host shutdown is
      observed and not immediately undone.
- [x] UI-only forwarded commands are performed by the attached GUI with the
      same workspace/chat/prefill/model/focus semantics; mid-call GUI disconnect
      yields named error; no GUI means `gui-required:`; second launch focuses/
      forwards folders.
- [x] External Flow sessions are never shown as chats or auto-prompted; close
      window still detaches only; tests use fake CLI/door and existing UI
      assertions.

**Verification:**
- [x] `cargo test --locked -p warp-agent` — 52 green groups;
      `runtime_cutover_probe` 15/15, `startup_cutover_probe` 6/6,
      `client_adapter_probe` 15/15, existing UI/Flow/door probes green.
- [x] `cargo test --locked -p warp-agent-core` — 14 groups; standalone
      manifest same 14 groups.
- [x] `cargo clippy --locked --all-targets -p warp-agent-core -p warp-agent -- -D warnings`
      — clean; `cargo fmt --all --check` clean; `cargo build --locked --bins`
      passed; standalone tree no GPUI/Flow; version `0.1.138` consistent.

**Evidence and notes (2026-12-21):**
- Runtime reconnect/recovery (`src/store/runtime.rs`, `src/store/mod.rs`,
  `src/startup.rs`): unexpected loss triggers bounded ensure (max 3/outage,
  production shared kit helper via injectable seam) and adapter reconnect;
  graceful `Shutdown` sets intentional flag and never ensures/reconnects.
  On attach/reattach one serialized worker runs settings→status→subscribe→
  models→asks→runs with reconciliation buffering both Push and Ask events in
  wire order and replaying after the snapshot bundle; snapshots apply even if
  subscribe fails; status/external ownership applied before event/run
  filtering. Subscribe-before-slow-fetch; no prompt resend. (That order is from
  the time, 2026-12-21: a later change kept the fast bundle at
  settings→status→subscribe→asks→runs and moved the models and default-harness
  agents catalogues to a separate worker after it.)
- Initial attach and relaunch reconcile runs; runtime restore of saved
  `open_sessions` works in runtime mode with running/no-terminal/absent runs
  and waiting asks; newest-first run mapping keeps active latest run per
  session; cancel targets durable run id after reconnect; recovery marks
  only terminal/observed runs seen, dedupes recovered notes/in-flight detail
  fetches, falls back to summary error, queues closed-visible notes until
  open, surfaces recovered result/interrupted reason once; hidden background/
  external Flow filtered; pending asks snapshot diffs absent asks while
  buffered new/resolved asks replay correctly; opening-session guard clears
  on transcript failure; no debug output.
- Runtime UI-only commands: `gui-call open-workspace/new-chat` perform
  workspace/General selection/focus, prefill, auto_send, harness/model/variant
  in runtime mode (no legacy runtime gate), validate disabled harnesses with
  named error and no tile/send/focus, create General folder only in the CLI
  host (off UI thread), reply gui-reply; mid-call disconnect/gui-required/
  gui-disconnected remain door-owned and tested. Second launch requires
  explicit `gui-already-attached`, forwards focus/folders, retries normal
  startup if its control attach succeeds (race probe). Close still detaches
  only; Flow sheet independent.
- Core: `host::serve_at` creates General workspace directory off UI thread.
- Tests: runtime_cutover 15 (relaunch restore/recovered results, reconnect
  resubscribe/reconcile/asks/Flow hidden/graceful shutdown, active-then-
  terminal recovery, snapshot-window run completion and ask race, fresh
  General send, disabled harness gui-call, transcript retry, status pruning,
  reopen metadata, etc.), startup_cutover 6 (folder forwarding + race), fake
  door newest-first runs/asks/delays. Independent review `t23-review` failed
  across rounds on first-attach runs/restore, run mapping order, recovery
  dedupe/queueing, stale asks, request ordering, second-launch race, disabled
  harness, General ownership, then active-run seen suppression, opening guard
  leak, subscribe ordering/loss and ask buffering; all fixed with probes and
  re-reviewed PASS.
- Non-blocking handoffs: cross-launch persisted recovered notes not added;
  post-Attached delayed-detach retry; run-detail fallback not fault-injected;
  real-CLI General dir probe; parked withdrawn card draw path; T24 legacy
  cleanup remains.

**Dependencies:** T22, T13, T10/T11.  
**Files likely touched:** `src/lib.rs`, `src/client.rs`, store reconciliation/
UI command handlers, `src/ui/window.rs` (focus), new tests.  
**Estimated scope:** Large.

---

## T24 — GUI probe migration and legacy cleanup

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Rewrite/retire probes and test support that drove the old
in-process door/store/net runtime so the full existing UI assertion set runs
against the protocol-4 client/runtime seam; remove dead legacy code/features
and ensure no dual-owner path or old v3 handshake remains.

**Acceptance criteria:**
- [x] All existing UI probes run headless with a fake CLI/protocol-4 door and
      scratch home; obsolete embedded-door/Store-network test-only paths are
      removed, with equivalent coverage retained.
- [x] No production or test fallback can start an in-process agent runtime or
      old GUI door; Flow sheet tests prove its independent runtime.
- [x] The full Warp Agent app/core test, clippy and fmt gate passes and reports
      no ignored tests.

**Verification:**
- [x] `cargo test --locked -p warp-agent` — 348 passed, 0 failed, 0 ignored.
- [x] `cargo test --locked -p warp-agent-core` — 376 passed, 0 failed, 0
      ignored; standalone manifest same.
- [x] `cargo test --locked -p warp-agent --test door_probe --test flow_sheet_probe --test settings_permissions_probe`
      — 4 + 2 + 2 passed.
- [x] `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
      — clean; `cargo fmt --all --check` clean; `cargo build --locked --bins`
      passed; standalone tree no GPUI/Flow; version `0.1.141` consistent.

**Evidence and notes (2026-12-21):**
- T24a commit `4e784a5`: added shared runtime probe harness
  (`tests/client_support/runtime.rs` — scratch HOME/registry, fake CLI door,
  ClientRuntime attach, `Store::new_runtime`, deterministic event pump) and
  migrated 35 UI/business probes off legacy `Store::for_probe*`, preserving
  assertions. Runtime refresh loads agent presets; expanded workspace refresh
  re-reads runtime snapshots.
- T24b commit `33c2392`: deleted legacy `src/store/ipc.rs`,
  `src/store/harness_events.rs`, `tests/door_support`, core `src/ipc.rs`;
  removed NetCommand/NetSender/Store::new/for_probe/embedded door/reaper/
  worktree net paths/compat ipc and oc owner code; production uses only
  `Store::new_runtime`. Rewrote `door_probe` against the real protocol-4
  DoorServer/RuntimeService/FakeHarness and added `runtime_controls_probe`;
  stream unit tests retained via `src/store/stream_tests.rs`. Worktree worker
  runs prepare/attach/probe off the UI thread; runtime commands/compact/find/
  rename/MCP/commands/agent presets/harness start-stop/delete and draft slash
  commands route through protocol 4 (draft commands create/adopt runtime-owned
  sessions via additive `harness create ownership:"runtime"`, default external;
  T25 documents). Status carries parent/origin/timestamps and filters
  subagents/disabled harnesses; Flow independence probe fake door now under
  scratch HOME `~/.warp/flow`; auto-allow asks do not alert and dead local
  countdown auto-answer removed; composer agent picker restored; v1/v2 draft
  inheritance tests restored; dead state/docs/source guards cleaned.
- Core dependency `warpui-kit-worktree` removed from core manifest and both
  lockfiles (app lock refreshed by pre-commit/tooling; core lock refreshed).
  Full app probe suite headless with fake protocol-4 CLI/door; no ignored
  tests; Flow sheet remains independent.
- Independent review `t24-review` failed on draft slash routing/coverage,
  subagent/disabled status rows, Flow probe location, auto-allow alert filter
  and cleanup regressions; all fixed with probes and re-reviewed PASS.
  Non-blocking follow-ups: `default_workspace_harness` still picks first open
  tile in mixed workspaces for some refresh paths; sidebar `SessionItem`
  timestamps from status remain 0; minor stale doc phrases for T25.

**Dependencies:** T23.  
**Files likely touched:** `tests/**` probe seams/support, removed legacy
compatibility code/test support in `crates/warp-agent-core/src/{ipc,oc}.rs` if
not already gone, app test helpers.  
**Estimated scope:** Large.

---

## T25 — Architecture ADR, user docs and cross-app contract

- [x] **Task complete** — all acceptance criteria and verification evidence recorded.

**Description:** Record the accepted architecture in a warp-agent ADR and
update the user/agent docs and suite contract: CLI reference, README/AGENTS,
runtime/door ownership, protocol 4, durable recovery/ownership rules, companion
auto-start, and the cross-app contract text in warp-suite plus client docs.

**Acceptance criteria:**
- [x] ADR records the single CLI runtime, protocol 4, ownership/recovery,
      settings/state ownership, GUI-only commands and companion resolution.
- [x] `docs/cli.md` documents the actual commands/options/JSON/exit codes and
      auto-start rules; warp-agent README/AGENTS describe CLI-owned runtime,
      data paths, old GUI door removal and management commands; no stale
      "starting Warp Agent window enables AI" copy remains in the contract docs.
- [x] warp-suite README cross-app contract names CLI-owned protocol 4, session/
      run ownership and GUI-required commands; Station/warp-flow docs updated by
      their tasks; packaging/CI docs match the second bin and companion helper.

**Verification:**
- [x] `cargo fmt --all --check` in warp-agent, warp-station, warp-flow and
      warp-suite — all exit 0.
- [x] Documentation search shows no stale ownership/start instructions
      (targeted grep recorded): "starting Warp Agent window", "window enables
      AI", "start warp-agent", "Start Warp Agent", "protocol 3", "embedded
      runtime" = 0 hits; remaining protocol-3/old-v3/owns-the-door hits are
      intentional old-owner refusal/error copy.
- [x] CLI `--help`/`--version` and docs command list match (recorded output):
      help command list matches docs/cli.md; `--version` prints `Warp Agent
      0.1.142 (unknown) · dev` at check time; `cargo test --locked -p
      warp-agent --test cli_probe` 39 passed.

**Evidence and notes (2026-12-21):**
- warp-agent docs commit `4f32964` (with pre-commit version bump 0.1.143):
  new docs/adr/0015-the-cli-owns-the-runtime.md (supersedes 0014, ADR index
  updated) covering single CLI runtime, admission/protocol 4, durable runs/
  recovery, ownership, settings/state ownership, GUI attach/close/reconnect,
  hidden asks, companion resolution, GUI-only commands, alternatives/limits;
  rewritten README/AGENTS; docs/cli.md verified against actual CLI (commands,
  options, JSON shapes, exit codes, auto-start, read side effects, ownership
  optional field, ask/hidden contract, status projection); app.toml notes;
  SPEC.md and all spec/SPEC-agent-{ipc,app,cli}.md, flow/station/runtime/turn
  specs marked accepted and aligned with shipped behavior (asks/status.asks/
  ask pushes, ownership:"runtime" default external, status lineage, error
  view, reconnect, worktrees, Flow independence).
- warp-suite docs commit `44061fc9` (version 0.2.220): README cross-app
  contract for CLI-owned protocol 4, command/ask/ownership/recovery contract,
  companion resolver, GUI-required/disconnected errors, status lineage, GUI
  attach/close, dual Warp Agent bins and CI inputs; AGENTS + agent docs remove
  stale two-doors/ipc.rs/Store-owned-settings claims. Pre-existing unrelated
  sync/installer changes in warp-suite were preserved and NOT committed;
  untracked plans/app-consolidation.md untouched.
- Independent review `t25-review` failed on four small doc fixes (harness call
  --json framing, ensure helper attribution, General/Tasks naming, newer-schema
  + ownership optional/default details); all fixed and re-reviewed PASS.
- Known code follow-ups recorded, not T25 docs: CLI `status --json` projection
  omits ask/lineage fields that the door carries (chat list/show carry
  lineage); sidebar SessionItem status timestamps remain 0; stale comments in
  warp-suite kit door.rs and warp-agent store/alerts.rs mention old ownership;
  T24 mixed-workspace default harness nuance.

**Dependencies:** T01–T24.  
**Files likely touched:** `docs/adr/` (new ADR), `README.md`, `AGENTS.md`,
`docs/cli.md`, `warp-suite/README.md`, related doc notes.  
**Estimated scope:** Medium.

---

## Checkpoints

### Checkpoint A — After T01–T02 (contract and bootstrap)
- [x] `cargo test -p warpui-kit-platform`, clippy and the touched-package fmt
      check pass in warp-suite (run without `--locked` per suite AGENTS; record
      any unrelated dirty-linked-checkout fmt exclusions)
- [x] Protocol 4 constants/framing and companion resolve/ensure tests pass
      with fake executable and local fake door
- [x] No fallback to PATH/neighbours or GUI launch; the approved contract and
      implementation passed independent review (`t01-review`, `t02-review`)

### Checkpoint B — After T03–T04 (extraction)
- [x] Core crate builds/tests with zero GPUI dependency (standalone manifest
      and tree verified)
- [x] Flow sheet decoupled and probes pass; desktop app still builds/tests
      through the temporary legacy seam
- [x] No duplicated harness/transport implementations; independent review
      `t04-review` confirmed the crate boundary

### Checkpoint C — After T05–T08 (headless runtime paths)
- [x] Fake-harness tests prove harness lifecycle/catalog, prompt/cancel,
      permissions/questions/auto-allow and settings/cache ownership
- [x] Core/no-GPUI, app smoke/probes, clippy and fmt pass
- [x] Independent reviews `t05-review`–`t08-review` confirmed ownership,
      settings and auto-allow semantics (user approved the contract and asked
      to continue without per-task approval)

### Checkpoint D — After T09–T11 (durability and recovery)
- [x] Journal/idempotency/adoption/recovery state-machine tests pass
- [x] Completed/active turns are never re-prompted; external sessions are never
      auto-continued; bounded continuation and interrupt reasons are proven
- [x] Independent reviews `t09-review`–`t11-review` confirmed recovery safety
      before the door is exposed (user approved plan and asked to continue
      without per-task approval)

### Checkpoint E — After T12–T16 (door and CLI)
- [x] Protocol-4 raw-socket and GUI attach/proxy tests pass
- [x] CLI lifecycle/read/action probes, single-owner auto-start, old v3
      rejection and GUI-required errors pass; Linux/Windows bin builds configured
- [x] `cargo test --locked -p warp-agent`, core tests, clippy and fmt pass
- [x] Independent reviews `t12-review`–`t16-review` confirmed CLI UX/exit
      codes/auto-start policy before client migration (user approved plan and
      asked to continue without per-task approval)

### Checkpoint F — After T17–T20 (sibling clients)
- [x] Warp Station and warp-flow core/app tests, clippy and fmt pass
- [x] Fake-CLI probes show background Station work and Flow steps with no GUI
      launch, no host start on passive paths, and no external Flow session
      auto-continuation/auto-answer
- [x] Flow gates/retry and Station settings/queue behavior unchanged;
      independent reviews `t17-review`–`t20-review` confirmed copy/UX after
      fixes (protocol 4, autostart, hidden asks, idempotency, UI window split)

### Checkpoint G — After T21–T24 (GUI cutover)
- [x] GUI attach/close/reopen, runtime-backed chat/settings/asks, single
      instance and Flow sheet probes pass; no embedded runtime/door remains
- [x] Reconnect/recovery reconciles without duplicate prompts; UI-only commands
      work through an attached GUI and fail named without one
- [x] Legacy probe/test paths removed; full Warp Agent gate passes
      (348 app / 376 core, 0 ignored); independent reviews `t21-review`–
      `t24-review` confirmed the desktop test surface and user approved the
      plan (delegated review)

### Checkpoint H — Final (after T25)
- [x] All T01–T25 tasks checked with evidence; remaining unchecked checkboxes
      are only the final owner-assisted manual smoke and owner approval below
- [x] Warp Agent app/core tests, `cargo build --locked --bins`, clippy and fmt
      pass; Warp Station, warp-flow and warp-suite kit gates pass (T01–T24
      recorded gate outputs; T24 348 app / 376 core, 0 ignored)
- [x] CI YAML builds both Warp Agent bins on Linux and Windows (CI inputs
      `core_crate`/`build_bins`/`windows` configured; Linux bins and Windows
      core/CLI compile checks recorded; remote workflow not run here)
- [ ] Owner-assisted manual smoke recorded: real harness CLI run + restart
      recovery, GUI closed during Station wand/Flow step, reopen shows
      recovered runtime-owned chats (hidden background runs stay hidden),
      auto-allow countdown/instant/off and
      question-wait, old-v3 rejection, no orphan children/stale endpoint.
      Residual: automated headless probes cover lifecycle/recovery/asks/GUI
      attach/reopen/old-v3/no-orphan behaviour, but a live real-harness/manual
      desktop smoke was not executed in this session.
- [ ] Cross-app contract docs/ADRs match the shipped behavior; human approved
      the result (docs reviewed independently; owner approval pending)
