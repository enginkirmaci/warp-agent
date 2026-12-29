# Spec: Runtime Core — V1

Status: accepted (implemented 2026-12-21)
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

All agent execution and runtime state live in a UI-free library crate,
`warp-agent-core`. The library lets a headless host start and supervise harness
backends, track workspaces and sessions, execute prompt turns, apply permission
policy and expose a typed event stream without opening a window or importing
GPUI. The desktop application keeps presentation and user interaction; the CLI
and the application both use this one runtime.

The target user is indirect: every client (GUI, Warp Station, warp-flow and the
CLI) depends on the runtime behaving the same with or without a window. Success
means one complete prompt turn, permission decision, model lookup and session
query work headlessly against the same adapters the app uses today.

## Before this change

- The GUI process starts everything: `warp-agent` builds a GPUI `Store`, spawns
  the net thread and starts the door inside `oc::net_main`; there is no
  runtime without a window.
- Harness adapters and transports (`src/harness/**`, `src/oc.rs`, `src/dsh.rs`)
  already avoid GPUI, but are shaped around `oc::UiEvent` sent to the Store.
- Door commands land in `Store::handle_ipc`; runs, tiles, backgrounds,
  pending asks, auto-allow countdowns, models and settings live in GPUI state.
- `src/settings.rs` mixes the versioned `AppSettings` with GUI state types;
  settings, UI state, model cache and the door endpoint are all written by the
  GUI process.
- `src/oc.rs` starts warp-flow's client loop (`crate::flow::drive`) inside the
  same net runtime. The Flow sheet is a client of warp-flow's own door, not of
  this runtime.
- Managed `opencode serve` children are per-workspace, `dsh web` is shared, and
  `opencode-v2` can attach to an external shared service. Orphans are reaped
  on startup by exact argv shape.

## Accepted behavior

### Crate boundary and layout

`crates/warp-agent-core` is the UI-free crate, with no `gpui` dependency. It
owns the UI-free cluster — `paths`, `AppSettings` (the former settings module
minus GUI-only `UiState`), `harness/**`, `dsh.rs`, `oc.rs`
transport/supervisor, `json`/test helpers that need no GPUI — and the runtime,
recovery, door and host modules:

```text
crates/warp-agent-core/src/
  lib.rs
  paths.rs
  logging.rs
  settings.rs            AppSettings + load/save/validation
  harness/               trait, types, registry, host, adapters and observation
  oc.rs, dsh.rs          transport, managed children, server supervision
  client.rs, host.rs     blocking protocol-4 client, serve/admission lifecycle
  doctor.rs, query.rs    read-only diagnostics, typed CLI report mapping
  door.rs, protocol.rs   protocol-4 server and wire payloads/ask contract
  runtime/
    mod.rs
    service.rs           command/event loop, supervision, lifecycle
    state.rs, persistence.rs, journal.rs
                          versioned workspace/session/run state and atomic journal
    sessions.rs, runs.rs, turns.rs
                          ownership, durable runs, prompt-turn tracking
    permissions.rs       pending asks and auto-allow scheduler
    settings.rs          runtime-owned settings mutation
  recovery/
    reconcile.rs, adopt.rs
                          recovery policy and managed-child adoption
```

`warp-agent-core` builds and tests without GPUI. The app re-exports the moved
`harness`/`oc` types; the GUI's `src/flow.rs` Flow-sheet client runs on its own
`src/flow_runtime.rs` worker, independent of the agent client.

### Runtime responsibilities

The runtime service is the only owner of:

1. **Harness lifecycle** — starting/stopping per-workspace `opencode serve`,
   shared `dsh web` and attached `opencode-v2` services; the adapter registry;
   health, readiness, model catalogs and caches; child reaping and graceful
   shutdown. All harness processes and file/network work run off any UI thread.
   Managed children use the existing kill-on-drop/no-`PR_SET_PDEATHSIG` rules,
   and every managed argv shape is in the stale-child sweep. The supervisor
   exposes enough persisted child identity for [`SPEC-turn-recovery.md`](SPEC-turn-recovery.md)
   to adopt a verified survivor instead of blindly reaping it.
2. **Sessions and workspaces** — tracking sessions discovered or created by
   the runtime, their harness, directory, title, parent/subagent relation,
   running state and **ownership** (`created_by: runtime | external | unmanaged`).
   Sessions created through `harness create` are external; runtime-owned
   prompt runs create a runtime-owned session or adopt an unmanaged one.
   `harness fork` inherits its parent's ownership. The runtime must never auto-
   prompt, auto-delete or otherwise take ownership of an external/unmanaged
   session; only an explicit runtime-owned prompt into an unmanaged session
   records that session as runtime-owned. A turn sent with `harness
   send_prompt` remains client-owned.
3. **Prompt execution** — create/attach a session, send a prompt, follow
   harness events, collect the final assistant text, track busy/idle,
   cancellation before and after session creation, queued/steered messages, and
   the existing background-run cleanup (background sessions are hidden from
   the GUI and retired after settling; their run record remains durable). The
   durable run record/recovery policy is owned by
   [`SPEC-turn-recovery.md`](SPEC-turn-recovery.md); the runtime supplies
   prompt, cancel, session and event primitives.
4. **Harness namespace operations** — the runtime implements the harness
   methods the door exposes (metadata, list/status, models, sessions/session,
   health, start/stop, create, fork, prompt, interrupt, permissions, forms,
   transcript, commands/skills, worktree-agnostic file/diff calls, MCP etc.)
   with the same typed error prefixes already used by the app.
5. **Permissions and questions** — hold pending asks, emit events for clients,
   accept replies, and apply the existing auto-allow policy in the runtime
   (not in the GPUI tick). The policy keeps the current semantics: when
   auto-allow is enabled, permission asks the runtime hosts arm the countdown,
   working-hours vs away ranges come from settings, `auto_allow_instant`
   answers on the next tick, and the answer is `always`; turning it off parks
   permissions for a client answer. Questions are never auto-answered.
   Auto-allow is the agent host's permission policy and applies in headless
   operation as configured, including for steps driven by other apps; it does
   not answer Flow's workflow questions/approvals or change Flow's stop files.
6. **Settings and model cache** — the runtime is the single writer of
   `~/.warp/agent/settings.json` and `~/.warp/agent/cache/models.json`.
   `AppSettings` keeps its current schema and fields; GUI changes go through
   the runtime API, which validates, applies live and writes atomically. A
   missing/invalid/unsupported settings document reads defaults and is left
   untouched until an explicit user-initiated settings change writes the
   current schema. The model cache remains regenerable, versioned and
   current-schema-only.
7. **Durable runtime state** — a versioned `~/.warp/agent/runtime.json` for
   workspaces, the session index/ownership and managed-child records, with
   atomic replacement and owner-only permissions. Run records (owned by
   turn-recovery) live under `~/.warp/agent/runs/` and are the single source
   of truth for runs and their idempotency keys: the derived run index and
   idempotency map are rebuilt from those files on load and are not written to
   `runtime.json`. Run files are compact JSON, drop attachment bytes once a
   turn is accepted and the whole prompt body once it is terminal, and terminal
   records are pruned after 30 days or 500 records on host start, but only
   when their session is no longer in the runtime session index: a live (and
   therefore every pinned) session keeps its run records indefinitely. Unsupported/
   corrupt files are logged, left untouched and not imported; the runtime
   starts without their data and `doctor` reports the condition.
8. **Runtime lifecycle primitives** — single-instance admission, readiness,
   graceful shutdown of children and event consumers, and runtime status
   snapshots. The door server and CLI policy are specified separately.

### Events and commands

The runtime exposes a typed command interface and an event stream to the host
that owns it (the CLI). It does not parse CLI arguments itself; the protocol-4
door is its socket layer.
Events carry harness and session identifiers and are enough for the GUI to
rebuild what it shows: session list/session changes, turn state, streamed
harness events, pending permissions/questions, model catalog changes, run
state changes and runtime status changes. The runtime must not require a GUI
subscriber for a headless run to finish.

### Preserved semantics

- Workspace folders are normalized; `general` names the built-in General
  workspace (shown as Tasks in the GUI sidebar). The runtime does not add a UI
  row for a prompt that carries its
  own context.
- Harness selection and model/variant resolution follow current defaults and
  settings.
- Worktree rules stay in `warpui-kit-worktree`; the app never runs git itself.
  The GUI creates worktree chats as a UI action and passes the resulting folder
  to the runtime. The runtime supports such a folder as an ordinary workspace
  and records its worktree-aware association, but does not gain its own git
  implementation.
- `run-prompt` with `background: false` does not require a GUI to run; when no
  GUI is attached it proceeds headlessly. A GUI that later attaches can list
  runtime-owned sessions and runs. Only `open-workspace` and `new-chat` are
  GUI-required commands.

## Commands

```sh
cargo build --locked -p warp-agent-core
cargo test --locked -p warp-agent-core
cargo test --locked --manifest-path crates/warp-agent-core/Cargo.toml
cargo test --locked -p warp-agent
cargo clippy --locked --all-targets -p warp-agent-core -- -D warnings
cargo fmt --all --check
```

Core tests must prove the crate has no GPUI dependency. The existing app
probes for settings, permissions, server controls and the door remain part of
the app gate.

## Project Structure

Core files are listed in the crate layout above. Tests live beside core modules
for pure state/unit cases and under `crates/warp-agent-core/tests/` for
harness/service/recovery/door integration probes. The app's UI tests remain in
`tests/`.

## Code Style

- No `gpui` imports, no window/store types and no UI-thread assumptions in the
  core crate.
- Commands and events are typed enums/structs; wire JSON conversion lives at
  the door/protocol boundary, not in harness adapters or state machines.
- Errors use typed harness errors or named strings with the existing prefixes
  (`unknown:`, `disabled:`, `unavailable:`, `unsupported:`); do not flatten
  errors to a generic failure.
- State transitions are explicit enum methods; do not encode lifecycle in
  booleans. A persisted state has one schema version and atomic replacement.
- Every new child-process mode adds its exact argv shape to the stale-child
  sweep and a cleanup probe.
- Tests inject a fake harness, scratch home and clock; no live backend.

## Testing Strategy

- **Unit:** adapter registry and harness types, model cache, AppSettings
  load/save/unsupported handling, runtime state schema and ownership,
  auto-allow clock/policy, session index reconciliation.
- **Integration:** start a fake managed harness; list models; create/attach a
  session; run a prompt; stream events; cancel before/after session creation;
  answer a permission; never auto-answer a question; stop and assert children
  are reaped; start again and ensure no orphan is adopted without identity
  proof.
- **Ownership:** runtime-created vs `harness create` vs discovered sessions;
  runtime-owned may be recovered, external/unmanaged never auto-prompted or
  auto-deleted.
- **Regression:** harness/adapter tests cover the moved modules, with
  store-dependent cases against runtime fakes or in the app.
- **No-GPUI check:** standalone
  `cargo tree --manifest-path crates/warp-agent-core/Cargo.toml --edges normal`
  must not contain `gpui`, `gpui-kit` or `gpui-platform` (or an equivalent CI
  guard). Do not use `-p` from the app root: app feature unification adds GPUI
  to that shared graph.

## Boundaries

- **Always:** run core tests and an app probe that imports the moved types;
  keep child cleanup and exact sweep shapes; preserve existing typed error
  prefixes; keep runtime settings/cache/state single-writer; record ownership
  explicitly.
- **Ask first:** adding dependencies, changing settings/runtime schemas,
  changing auto-allow semantics, moving worktree rules into the runtime, or
  taking ownership of externally created sessions.
- **Never:** import GPUI into the core crate; do file/network/process IO on the
  GPUI thread; auto-answer questions; auto-prompt external sessions; let the
  GUI write `settings.json`/model cache/runtime state concurrently; silently
  delete unsupported data.

## Success Criteria

- `warp-agent-core` builds and its tests pass without GPUI; the app still
  builds against it and existing non-door probes pass.
- A headless integration probe starts a fake harness, lists models, runs a
  prompt to completion, cancels a running turn, applies auto-allow to a
  permission, and leaves a question waiting.
- Session ownership is recorded and enforced in tests; unrecorded/external
  sessions are never auto-continued or auto-deleted.
- Managed children are stopped on shutdown and no orphaned child remains after
  a normal restart; the reaper does not remove a verified adopted child.
- Settings and model cache are written only by the runtime, with atomic
  versioned files; unsupported documents remain untouched.
- `cargo clippy --locked --all-targets -p warp-agent-core -- -D warnings` and
  format check pass.

## Out of Scope

- The door server, protocol 4 commands, GUI attachment and error prefixes (see
  [`SPEC-agent-ipc.md`](SPEC-agent-ipc.md)).
- Durable run journal, adoption and continuation policy (see
  [`SPEC-turn-recovery.md`](SPEC-turn-recovery.md)).
- CLI argument parsing, process lifecycle and human output (see
  [`SPEC-agent-cli.md`](SPEC-agent-cli.md)).
- GPUI view/store migration (see [`SPEC-agent-app.md`](SPEC-agent-app.md)).
- Changing warp-flow's own door or workflow gates.

## Open Questions

None.
