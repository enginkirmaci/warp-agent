# Spec: Warp Station Client — V1

Status: accepted (implemented 2026-12-21)
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

Warp Station's AI features run against the CLI-owned runtime without opening
the Warp Agent window. Background work (wands, daily summaries, tagging,
model/harness metadata) auto-starts the headless `warp-agent-cli` on explicit
actions and stays independent of any GUI. UI actions that remain window actions
(`open-workspace`, `new-chat`, worktree chats) ensure or launch the Warp Agent
GUI and surface the CLI's `gui-required:` / `gui-disconnected:` errors instead
of pretending a window opened.

Station's own settings, UI, queued runs and UX stay as they are apart from the
necessary labels, launch resolution and error text.

## Before this change

- `crates/warp-station-core/src/warp.rs` connects to `~/.warp/agent/ipc.*`.
  `connect_or_launch` launches the registered **GUI** `warp-agent` binary
  (optionally with a folder argument) and polls for 15 s when the door is
  closed.
- `src/net.rs` uses `connect_or_launch` for summaries, wands, tags and bulk
  tagging; it uses passive `Client::connect` for status watchers, model/harness
  catalogs and permission/form replies. `src/store/mod.rs` resolves
  `warp-agent` for readiness/launch (`warp_ready`, `warp_launch`) and gates the
  AI feature on its settings. `src/main.rs` includes `warp-agent` in the
  first-run registry repair list.
- UI actions call door `open-workspace` and `new-chat` (the latter for worktree
  chats), which open/require the Warp Agent window. The titlebar "Open Warp
  Agent" action calls `open_in_warp("general")` through the door.
- Station followed the earlier protocol (v3), read the endpoint/token fresh on
  each connect, used `hide_console` + detached spawn, and sent run-prompt
  requests that waited for their final answer; a run retried once if the model
  returned no text. Cancellation targeted the connection's request/run id.

## Accepted behavior

### Resolution and startup

- The AI feature remains gated by Station's existing `enable_warp_agent`
  setting, but readiness requires the companion `warp-agent-cli` resolved by
  the shared kit helper from the registered `warp-agent` app directory. The
  CLI is never registered as a separate suite app. A missing CLI is reported as
  "update/reinstall Warp Agent" (the registry repair list still names the
  `warp-agent` app); it is never replaced by launching the GUI for background
  work.
- Split launch resolution:
  - `warp-agent-cli` (companion) for all background runtime work,
  - `warp-agent` (GUI) only for explicit UI actions (open workspace/window,
    worktree chat).
- Background AI actions (summary, wand, tag/bulk-tag generation) call the
  shared `ensure_started` helper: spawn `warp-agent-cli serve` detached with
  null stdio and `CREATE_NO_WINDOW` on Windows, wait boundedly (same ~15 s
  budget, re-reading endpoint files on each attempt so a rotating token never
  strands a retry), require an authenticated protocol-4 ping, and single-flight
  starts per process. They never launch the GUI.
- Passive watchers and catalog loads (`status` watcher, model/harness loads
  outside an explicit "refresh" action) stay passive: no host auto-start. They
  use the shared passive `connect` and report unavailable/repair state when no
  protocol-4 host is running. A watcher must not spawn a daemon merely because
  a settings/render path ran. If an explicit manual refresh is wired to a
  start, it uses the same ensure helper, never the GUI.
- All client connections require protocol 4 and reject an old v3 host with a
  clear "restart/update Warp Agent" state. Auth failures/stale token while no
  session exists are retryable while waiting for a restart; a missing CLI is
  terminal for the action and shown to the user once (no busy-loop). Do not
  fall back to the old GUI-hosted door.

### Headless AI paths

- The agent door client is updated from the earlier protocol to protocol 4:
  - `run-prompt` now returns immediately with a durable run id; Station
    subscribes/queries to await terminal state and consumes run-state/progress
    frames plus existing harness events.
  - `cancel` targets the durable run id; a pending cancellation is honored
    before/after the submit answer.
  - `run`, `runs` and reconnect querying replace reliance on the old
    connection-local run-id mapping and the old "retry when no text" loop.
- Each AI action (wand, summary, tag batch) submits with a stable idempotency
  key and keeps the durable run id. If the connection drops or the CLI host
  restarts, Station reconnects (re-ensuring the headless host on an unexpected
  loss) and re-subscribes/queries the same run; it does not start a second turn.
  Cancellation after reconnect targets the same durable run. Terminal
  `failed`/`cancelled`/`interrupted` outcomes surface the runtime's named
  reason; `completed` delivers the result as today.
- Permission/form interactions continue through the existing harness methods
  on separate connections; model/harness metadata and `status` shapes are
  read compatibly from protocol 4. Station's queued-run order, summaries
  parsing, auto-commit handling and all existing feature behavior stay
  unchanged.
- A background run must complete with no Warp Agent window open and no launch
  of the GUI executable; status watchers may briefly report the host as
  unavailable until an action starts it.

### UI actions

- `open-workspace`, worktree `new-chat` and titlebar "Open Warp Agent" are
  window actions:
  - Ensure the headless host/CLI (so the door exists), then ensure/launch the
    Warp Agent GUI using the registered GUI binary, with the folder argument
    where the existing UX expects it.
  - Wait boundedly for the GUI to attach (protocol-4 `gui-attach` visible via
    `gui-required:` errors/status); send `open-workspace`/`new-chat` and handle
    success or a named `gui-required:`/`gui-disconnected:` error. Launching the
    GUI with a folder may open that workspace directly; avoid sending a second
    duplicate open for that launch.
  - If the GUI cannot be started/attached, show one named error ("Warp Agent
    window could not be opened"), never claim success and never silently use a
    headless chat for a UI action. Do not loop indefinitely launching windows.
- The titlebar "Open Warp Agent" action may launch/focus the GUI directly; if
  an attached GUI exists, a second GUI launch focuses it. It must not require a
  door `open-workspace` call just to raise the window, though using
  `open-workspace("general")` when attached is acceptable.
- `new-chat` for a worktree checkout keeps its single-call folder semantics
  (`workspace: <checkout folder>`) and relies on the attached GUI to add the
  workspace row, so the user sees the chat in the existing worktree UX.

### Docs and tests

- Station README/AGENTS/app.toml notes, UI copy, summary disabled text,
  settings labels/tooltips and test fixtures describe the CLI/runtime world.
  The user's settings and AI controls are unchanged apart from required copy.
- Probes install the companion CLI alongside the fake GUI in their registries/
  directories; probes that only created `warp-agent` add the companion or
  assert the missing-CLI error.
- Probes cover:
  - a background wand/summary/tags action spawns `warp-agent-cli` and never
    spawns the GUI;
  - no auto-start on passive watcher/catalog paths;
  - old-door refusal and missing-CLI repair error;
  - `open-workspace`/`new-chat` ensures/launches the GUI and returns/surfaces
    `gui-required:` when unattached; worktree chat path;
  - run-prompt protocol 4: immediate run id, terminal push/query, cancel by
    durable id, reconnect with the same idempotency key, no duplicate prompt;
  - existing station tests (queued wands, tagging, summaries, worktrees,
    settings) stay green with the updated fakes.

## Commands

```sh
cargo test --locked --manifest-path crates/warp-station-core/Cargo.toml
cargo test --locked -p warp-station
cargo clippy --locked --all-targets --manifest-path crates/warp-station-core/Cargo.toml -- -D warnings
cargo clippy --locked --all-targets -p warp-station -- -D warnings
cargo fmt --all --check
```

## Project Structure

```text
crates/warp-station-core/src/warp.rs       protocol-4 client, ensure/passive connect, run lifecycle
crates/warp-station-core/src/process.rs    detached spawn/hide console (reused or replaced by kit helper)
src/net.rs                                 network loops use CLI for background, GUI for UI actions
src/store/mod.rs                           launch/readiness split, error/status handling
src/main.rs                                first-run registry repair remains GUI app; copy
src/ui/**                                  UI-action launch, error and copy
tests/**                                   fake companion CLI/GUI fixtures and probes
```

## Code Style

- Keep the existing `warp.rs` client API readable: split `connect` (passive)
  from `connect_or_start` (ensures CLI) from GUI-launch helpers, rather than a
  single `connect_or_launch` with implicit GUI behavior.
- Run IDs are opaque strings from protocol 4; never assume numeric/request-id
  aliasing. Terminal outcomes are typed, not inferred from an empty text body.
- Auto-start only on explicit actions; watcher loops never spawn. No
  busy-wait; use the shared bounded retry helper.
- UI strings use the runtime vocabulary (CLI/headless) while keeping the
  existing product terms for wands/summaries.

## Boundaries

- **Always:** use protocol 4; start CLI headlessly for background actions; keep
  passive paths passive; launch GUI only for UI actions; surface named
  errors; update probes for companion resolution; keep Station settings/UX
  unchanged.
- **Ask first:** changing Station AI settings or queue semantics, adding a new
  setting, auto-starting on watcher/render paths, or changing worktree/chat
  UX.
- **Never:** launch the GUI for a background action; fall back to the old GUI
  door; treat `gui-required` as success; re-submit a run on connection loss
  without the same idempotency key; auto-start from render/watcher paths;
  modify Warp Flow's gates or the agent's auto-allow settings.

## Success Criteria

- With Warp Agent closed, Station summaries, wands and tag actions auto-start
  the headless CLI and complete; the GUI process is never spawned for them.
- Passive watchers/settings catalog paths never start a daemon; missing CLI and
  old v3 door states are visible named errors.
- Protocol-4 run-prompt/cancel/query/subscription and reconnect/idempotency work
  without duplicate turns; Station's current queued-run, cancellation, summary
  and auto-commit UX remains.
- Open-world/worktree UI actions ensure/launch the GUI and report
  `gui-required:`/`gui-disconnected:` correctly rather than falsely succeeding.
- Station tests and headless/GUI-action probes pass; lint/format
  gates pass.

## Out of Scope

- Changing Warp Station's AI settings, wand prompt content, summary parsing,
  tag algorithms or job UI.
- Making Warp Station host agent work itself.
- Starting/keeping a GUI hidden for UI commands.
- Changing warp-flow or the agent's internal gate/auto-allow policy.

## Open Questions

None.
