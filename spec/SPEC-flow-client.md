# Spec: warp-flow Client — V1

Status: proposed
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

Update warp-flow's agent client so its workflow steps reach the CLI-owned
headless runtime and can start it on demand, without requiring a Warp Agent
window. Flow keeps owning every workflow decision: it creates its own harness
sessions, sends their prompts, observes their events and enforces every question/
approval gate and retry rule. The agent runtime must never auto-continue a
Flow-owned session or answer Flow's gates behind its back.

The target user runs flows from the warp-flow app or `warp-flow-cli` with Warp
Agent closed. Success is a step that starts the runtime when needed, preserves
the existing waiting/blocked/retry semantics when the runtime cannot start, and
never gains new automatic continuation or approval behaviour.

## Current Behavior

- `crates/warp-flow-core/src/door.rs` is the known client for warp-agent's
  door: `DoorClient::local`/`DoorClient::connect` read
  `~/.warp/agent/ipc.{token,port}` (1 s wait for a mid-write file) and speak
  protocol 3 framing. `DoorHarnessFactory::local`/`DoorHarness::local` connect
  per step.
- The app's host driver (`src/host.rs`) and `src/bin/warp-flow-cli.rs` use the
  local factory; the workflow editor's catalog (`src/ui/screens/workflow.rs`)
  uses the local client. Nothing in warp-flow starts warp-agent; a missing door
  becomes `Error::DoorUnavailable`, which the engine renders as the existing
  `waiting_for: warp-agent` gate (Resume waits for the user).
- Flow creates its harness sessions through `harness create`, subscribes before
  creating, learns the session id from pushes, and uses `harness send_prompt`
  with its own narrow subscription. It never calls `open-workspace` or
  `run-prompt`, deliberately keeping its sessions out of Warp Agent's chat UI.
  It does not reply to harness permission asks; its workflow gates and answer
  files are its own.
- Warp-flow has its own server door (protocol 1) for warp-agent's Flow sheet;
  that server is unrelated and must not change. The titlebar "Open Warp Agent"
  link launches the GUI; all other reachability text tells the user to start
  Warp Agent.

## New Behavior

### Reachability and protocol

- The client side requires protocol 4 and rejects a v3/old GUI door with a
  clear named error ("old Warp Agent door; close/update it"), rather than
  silently using it. It re-reads endpoint/token pairs on each attempt and
  retries an auth race while the CLI is starting.
- For **run dispatch** (the app Host's step driver and `warp-flow-cli`) the
  client uses the shared companion-CLI ensure helper when no protocol-4 host is
  reachable: resolve `warp-agent-cli` from the registered `warp-agent` app
  directory (no PATH/neighbour fallback), spawn `warp-agent-cli serve`
  detached with null stdio and `CREATE_NO_WINDOW` on Windows, wait boundedly
  for an authenticated protocol-4 ping, and retry with fresh endpoint files.
  It starts the runtime headlessly and never launches the GUI. Starts are
  single-flight per process; no render path triggers them.
- **Passive reads** (the workflow editor's harness/model catalog and any
  status/metadata lookups on a UI path) stay passive: they use `connect`
  without launching a daemon and report unavailable/repair state. Only actual
  run dispatch (and an explicit user refresh, if one is wired) may start the
  host.
- Error taxonomy before a step session exists:
  - missing companion / spawn failure / old v3 owner / timeout / auth race
    while starting are `Error::DoorUnavailable` with a named reason, so the
    engine keeps its existing `waiting_for: warp-agent` pause and a later
    Resume can retry; no session is created when the runtime was unavailable.
  - An auth failure that persists after retries is classified as unavailable
    (not a harness failure) while no session exists, so token rotation during a
    CLI restart does not fail a run.
- After a Flow session exists, transport loss remains a failed step attempt
  under Flow's existing retry policy (`Error::Harness`/step failure path). Flow
  does not gain silent reconnect/auto-resume; it does not reattach to a CLI's
  recovery of its sessions because the runtime must not recover them.

### Ownership and gates (must not change)

- Flow's harness calls remain the same: `harness metadata`/models, `harness
  start`, `subscribe`, `harness create`, `harness send_prompt`, transcript
  observation, `harness interrupt`/forget where Flow already uses them. Flow
  never calls `run-prompt`, `open-workspace`, `new-chat` or the runtime's
  durable-run queries to drive steps.
- Sessions Flow creates through `harness create` are recorded as external/
  client-owned by the runtime. The runtime must never auto-continue, auto-
  answer, auto-delete or adopt their turns. If the CLI restarts while a Flow
  step is in flight, Flow's connection loss follows its existing failure/retry
  rules; the runtime does not continue the turn behind Flow's back.
- All Flow workflow gates, question/answer files, pause/blocked/held-result
  behaviour, approval rules and retry budgets stay exactly as they are. The
  CLI's configured auto-allow policy applies to harness permission asks as the
  current app applied it, including headless flows; it never answers Flow's
  workflow questions/approvals or changes Flow's stop files, and skipping a
  permission because auto-allow is off parks it for a client resolution under
  existing limits. Auto-allow settings remain read from the same settings
  document and do not require a GUI.
- Flow's own door protocol/version, its engine, and the warp-agent Flow sheet
  client are out of scope and unchanged.

### UI and CLI presentation

- `warp-flow-cli` gains the same headless autostart for its run dispatch; its
  existing exit codes, `--dry-run`, resume rules and argument surface do not
  change. A missing/unstartable CLI still reports the named unavailable state.
- UI text that currently says "Warp Agent is not running; start it" / "waiting
  for the warp-agent door" is updated to the CLI world: the runtime/CLI is
  started on demand for a run, and a persistent failure names the missing CLI
  or old door and the repair/update step. Keep the titlebar "Open Warp Agent"
  action opening the GUI; it is not required for a run.
- README/AGENTS/ADR-0011 and app.toml notes are updated to describe the
  headless CLI runtime, the protocol-4 requirement and the CLI companion
  resolve/start contract.

## Commands

```sh
cargo test --locked -p warp-flow-core
cargo test --locked -p warp-flow
cargo test --locked -p warp-flow-core --test door_probe
cargo clippy --locked --all-targets -p warp-flow -p warp-flow-core -- -D warnings
cargo fmt --all --check
cargo run --locked --bin warp-flow-cli -- run <issue-dir> --dry-run
```

## Project Structure

```text
crates/warp-flow-core/src/door.rs       protocol-4 client, passive connect vs ensure_started, errors
crates/warp-flow-core/src/harness.rs     step harness uses external-session path unchanged
crates/warp-flow-core/tests/door_probe.rs
src/host.rs                             run dispatch uses ensure path; no GUI
src/bin/warp-flow-cli.rs                run dispatch uses ensure path
src/ui/screens/workflow.rs              catalog remains passive; copy update
src/ui/actions.rs, run.rs, chrome.rs    waiting/error/link copy; titlebar GUI link unchanged
tests/run_probe.rs, actions probes      updated copy and autostart/ownership assertions
README.md, AGENTS.md, app.toml, docs/adr/0011-...
```

The shared companion resolution/spawn/ping helper lives in
`warpui-kit-platform` and is shared with Warp Station and the GUI; Flow does
not duplicate the retry/detached-spawn logic.

## Code Style

- Keep one explicit distinction in the client API: passive `connect`/`local`
  (safe for UI/queries, may return DoorUnavailable) versus run-dispatch
  `ensure_started` (may spawn the headless CLI once, bounded wait). Never hide
  process spawning inside a render-time lookup.
- Preserve `Error::DoorUnavailable` for pre-session reachability so existing
  engine gates remain; do not turn startup failures into `Error::Harness`.
- Step sessions stay Flow-owned: do not add run-prompt, durable-run queries,
  resume helpers or permission auto-replies to Flow's harness path.
- Tests use fake CLI executables/doors in scratch homes; never launch the GUI
  or a live harness.

## Testing Strategy

- **Door contract:** protocol 4 accepted; v3 host rejected with named error;
  auth/endpoint rotation retried while starting; missing CLI/spawn failure/
  timeout map to `DoorUnavailable` and no session is created; passive catalog
  never spawns; run dispatch spawns the fake CLI headless (and never the GUI).
- **Ownership:** a Flow session created through `harness create` is external;
  CLI restart/recovery leaves it untouched/not auto-prompted; Flow's existing
  step failure/retry path is unchanged; spying on the door proves no
  run-prompt/cancel/auto-answer is sent on Flow's behalf.
- **Gates/engine:** existing question/approval, pause/resume, retry, held-result
  and dry-run tests remain unchanged and green; no CLI auto-allow is applied to
  Flow-owned gates.
- **UI copy:** waiting/error texts and titlebar launch behavior update; no
  test opens a GUI window.
- **Regression:** app host, warp-flow-cli and workflow editor catalog all work
  with the shared ensure/passive split; existing probe suite passes.

## Boundaries

- **Always:** use protocol 4; auto-start headless only for run dispatch/explicit
  refresh; keep passive reads passive; preserve DoorUnavailable waiting gates;
  keep Flow sessions external/client-owned; keep all workflow gates and retry
  semantics; use scratch homes/fake CLI.
- **Ask first:** changing Flow's error taxonomy after session creation, adding
  reconnection/resume to Flow steps, adding auto-approval or auto-allow to
  Flow-owned sessions, changing the Flow sheet protocol, or changing how a
  run starts.
- **Never:** launch the GUI for a run; auto-continue Flow's harness sessions;
  send run-prompt/open-workspace/new-chat for Flow steps; auto-answer Flow
  questions/approvals; silently fall back to a v3 door; start a daemon from a
  render/catalog path.

## Success Criteria

- With Warp Agent closed, warp-flow app and `warp-flow-cli` start the headless
  CLI on demand for a run step and complete it without opening a GUI; passive
  catalog/path display does not start a host.
- The client requires protocol 4, retries auth races while starting, and maps
  missing/old CLI conditions to the existing `waiting_for: warp-agent` gate
  without creating a session.
- Flow-owned sessions are never adopted, auto-continued, auto-answered or
  auto-deleted by the CLI; Flow's post-session failure/retry rules and every
  workflow gate remain unchanged.
- UI/CLI copy and docs describe the headless runtime; titlebar GUI launch is
  preserved for users; tests and the full warp-flow core/app gate pass.

## Out of Scope

- Changing warp-flow's workflow engine, gates, approval files, retry budgets,
  held results, exit codes or the Flow sheet protocol.
- Adding automatic reconnect/resume or auto-approval to Flow's step sessions.
- Starting the GUI from warp-flow or replacing its titlebar window action.
- Registering the CLI as a separate suite app or adding new Flow settings.

## Open Questions

None blocking.
