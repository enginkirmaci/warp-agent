# Spec: Warp Agent Headless Runtime and CLI — V1

Status: accepted (capability map approved 2026-12-20; implemented 2026-12-21)
Date: 2026-12-20
Capability map: [`spec/capability-map.md`](spec/capability-map.md)

Module specs:

- [`spec/SPEC-runtime-core.md`](spec/SPEC-runtime-core.md)
- [`spec/SPEC-turn-recovery.md`](spec/SPEC-turn-recovery.md)
- [`spec/SPEC-agent-ipc.md`](spec/SPEC-agent-ipc.md)
- [`spec/SPEC-agent-cli.md`](spec/SPEC-agent-cli.md)
- [`spec/SPEC-agent-app.md`](spec/SPEC-agent-app.md)
- [`spec/SPEC-station-client.md`](spec/SPEC-station-client.md)
- [`spec/SPEC-flow-client.md`](spec/SPEC-flow-client.md)

## Objective

Give Warp Agent a headless runtime and a first-class CLI, `warp-agent-cli`.
The CLI becomes the single owner of agent execution and of the local IPC door:
it starts and supervises the harness backends, runs prompts, owns model caches,
settings and durable workspace/chat/run state, and keeps working when no Warp
Agent window is open. The GPUI application becomes a client of that runtime;
Warp Station and warp-flow reach the same runtime through the CLI-hosted door.

Before this change the door and every harness lived inside the GPUI process, so
a closed window meant no agent work and every sibling app had to launch a
desktop window to run a background prompt. This initiative removed that
dependency; the accepted architecture is recorded in
[`docs/adr/0015-the-cli-owns-the-runtime.md`](docs/adr/0015-the-cli-owns-the-runtime.md).

Target users:

- A Warp Agent user who closes the window while agents keep working and sees
  the recovered runtime-owned chats when the window is opened again.
- A Warp Station user running wands, summaries and model lookups without a
  Warp Agent window being open.
- A warp-flow user whose workflow steps run through the headless runtime while
  Warp Flow keeps owning the workflow and its gates.
- A terminal user driving the agent through `warp-agent-cli` and scripts.

Success is observable behaviour:

- The Warp Agent window can be closed (or never opened) while Warp Station
  background work, warp-flow steps, CLI runs and runtime-owned turns complete.
- Any client that needs the runtime starts the CLI headless on demand; the
  runtime keeps running in the background until explicitly stopped.
- A CLI restart recovers runtime-owned prompt turns that were active at the
  exit (see [`spec/SPEC-turn-recovery.md`](spec/SPEC-turn-recovery.md)).
- Externally owned harness sessions (warp-flow's own sessions) retain their
  owner and gates; the runtime never auto-continues or auto-answers them.
- The GUI remains fully functional as a client and surfaces runtime-owned
  recovered/visible chats; hidden background runs stay out of chat lists as
  today.

## Scope decisions

The following choices were confirmed by the user before specification:

| Decision | V1 behaviour |
|---|---|
| Runtime ownership | The CLI hosts one runtime; the GUI attaches to it. No second harness/door owner. |
| Lifecycle | On-demand auto-start, background host, stays alive until explicitly stopped. No OS login service in V1. |
| CLI surface | Full headless CLI: service lifecycle plus agent commands, `--json`, stable exit codes. |
| Durable state | Workspace/chat/session/run state is durable. Runtime-owned active turns auto-recover after a CLI restart. |
| GUI-only commands | `open-workspace` and `new-chat` require an attached Warp Agent GUI and return a named `gui-required` error otherwise. Other door commands work headless. |
| Permissions | Existing auto-allow settings apply identically in the CLI. Questions are never auto-answered. Other apps' gates and settings do not change. |
| Recovery ownership | Only runtime-owned prompt turns auto-recover. Harness sessions created by an external client (warp-flow) are preserved but never auto-continued. |
| Door | Endpoint stays `~/.warp/agent/ipc.*`; the CLI owns it; protocol 4; all clients update together; mixed old-GUI/new-CLI operation is unsupported. |
| Clients | Warp Agent GUI, Warp Station and warp-flow are migrated in the same landing window. |

### Ownership definitions

- A **runtime-owned prompt turn** is a prompt submitted through a runtime-owned
  path: door `run-prompt` (a new chat or a follow-up in an existing runtime-
  owned/unmanaged session), `warp-agent-cli run`, or a chat prompt sent from the
  GUI through the runtime. Its session is created or adopted by the runtime and
  recorded as `created_by: runtime`.
- A **harness-owned session** is created by a client through the `harness`
  namespace (`harness create`). It is recorded as `created_by: external`; its
  owner drives its prompts and questions. A turn submitted through `harness
  send_prompt` is client-owned, even if it targets a runtime-owned session. The
  runtime must not auto-continue, auto-delete or adopt external harness turns.
- A session discovered from a backend with no ownership record is `unmanaged`.
  It may be listed/opened for GUI compatibility, but it has no recoverable
  runtime-owned turn until an explicit runtime-owned prompt is accepted into it,
  which records it as runtime-owned. Recovery never guesses ownership for
  pre-existing work; cleanup never auto-deletes it.

## Tech Stack

- Rust edition 2024.
- GUI: GPUI `=0.3.0`, `gpui-kit 1.0`, existing `warpui-kit-*` kits pinned by
  tag in `Cargo.toml`; the app remains the `warp-agent` package.
- New headless crate: `crates/warp-agent-core`, no GPUI dependency, with the
  existing harness adapters (opencode v1/v2, dsh), transport, runtime state,
  door server and protocol helpers. The CLI binary is
  `src/bin/warp-agent-cli.rs` in the `warp-agent` package and links the headless
  crate, not the GPUI application library.
- Existing third-party stack: `tokio`, `serde`/`serde_json`, `reqwest`,
  `tokio-tungstenite`, `anyhow`, `tracing`, `chrono`; `warpui-kit-platform`
  owns the shared door framing and companion-CLI resolution/launch helper.
- `warp-agent-cli` is a companion binary resolved beside the registered
  `warp-agent` executable; it is not a second suite app or desktop entry.
- Wire protocol: protocol 4 on the existing token-authenticated loopback
  NDJSON endpoint. No HTTP listener, TLS or remote binding.
- Persistence: versioned JSON under `~/.warp/agent` with atomic replacement,
  no database and no import of older/unsupported documents.
- Targets: Linux and Windows.

## Commands

All commands are run from the repository root unless stated otherwise. App
repositories run cargo gates with `--locked`. warp-suite runs its gates without
`--locked`: linked app checkouts extend its shared lockfile, and its CI does
not commit that extension. When unrelated uncommitted work in a linked app
checkout makes `cargo fmt --all --check` fail, run the touched package's scoped
fmt check and record the excluded paths; never reformat unrelated files.

### Warp Agent

```sh
cargo build --locked
cargo build --locked --bin warp-agent-cli
cargo test --locked -p warp-agent
cargo test --locked -p warp-agent-core
cargo test --locked -p warp-agent --test door_probe
cargo test --locked --manifest-path crates/warp-agent-core/Cargo.toml
cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings
cargo fmt --all --check
cargo run --locked --bin warp-agent-cli -- --help
cargo run --locked --bin warp-agent-cli -- doctor --json
```

The default run still opens the desktop app:
`cargo run --locked` / `cargo run --locked --bin warp-agent`.

### Warp Station

```sh
cargo test --locked --manifest-path crates/warp-station-core/Cargo.toml
cargo test --locked -p warp-station
cargo clippy --locked --all-targets --manifest-path crates/warp-station-core/Cargo.toml -- -D warnings
cargo clippy --locked --all-targets -p warp-station -- -D warnings
cargo fmt --all --check
```

### warp-flow

```sh
cargo test --locked -p warp-flow-core
cargo test --locked -p warp-flow
cargo clippy --locked --all-targets -p warp-flow -p warp-flow-core -- -D warnings
cargo fmt --all --check
cargo run --locked --bin warp-flow-cli -- run <issue-dir> --dry-run
```

### warp-suite (shared contract and packaging)

```sh
cargo test -p warpui-kit-platform -p warp-installer
cargo clippy --all-targets -p warpui-kit-platform -p warp-installer -- -D warnings
cargo fmt --all --check
```

Exact focused test names are added by the module specs and the task plan.

## Project Structure

```text
SPEC.md                              this umbrella spec
spec/
  capability-map.md                  approved module map and build order
  SPEC-runtime-core.md               headless runtime and harness ownership
  SPEC-turn-recovery.md              durable runs and restart recovery
  SPEC-agent-ipc.md                  protocol 4 and door server
  SPEC-agent-cli.md                  CLI binary, lifecycle and command surface
  SPEC-agent-app.md                  GPUI app as a runtime client
  SPEC-station-client.md             Warp Station migration
  SPEC-flow-client.md                warp-flow migration
crates/warp-agent-core/              UI-free runtime crate (new)
  src/lib.rs
  src/harness/                       moved adapters, trait, registry, host
  src/oc.rs, src/dsh.rs              transport and managed children
  src/runtime/                       service, state, journal, sessions, runs, permissions
  src/door.rs, src/protocol.rs       CLI-owned door and wire helpers
  src/recovery/                      adoption, reconciliation
  tests/                             core integration and multi-process probes
src/
  lib.rs, main.rs                    GPUI startup and window
  bin/warp-agent-cli.rs              new headless CLI binary
  store/, ui/                        GUI view model and views (client only)
  flow.rs                            Flow sheet client of warp-flow's own door
tests/                               existing GPUI/door probes and new client probes
packaging/, build.rs, app.toml       binaries, desktop entry, Windows resources
```

Runtime data paths after this change:

| Path | Owner | Purpose |
|---|---|---|
| `~/.warp/agent/settings.json` | runtime (single writer; GUI/mutators through door) | versioned settings, including auto-allow and harness choices |
| `~/.warp/agent/ui.json` | GUI | window, layout and presentation state |
| `~/.warp/agent/prompt_history.jsonl` | GUI | append-only composer prompt history, bounded |
| `~/.warp/agent/cache/models.json` | runtime | versioned model catalog cache |
| `~/.warp/agent/runtime.json` | runtime | versioned workspace/session index, ownership and managed children (no run index/idempotency) |
| `~/.warp/agent/runs/<run-id>.json` | runtime | one durable runtime-owned run record |
| `~/.warp/agent/ipc.port`, `ipc.token` | runtime | CLI-owned loopback door endpoint |
| `~/.warp/logs/` | suite | rolling logs; never tokens or transcripts |

Existing current-schema documents keep their format. No old-schema importer is
added. GUI state that is not runtime state stays in `ui.json`; the composer's
prompt history lives in its own append-only `prompt_history.jsonl`.

## Code Style

The runtime boundary is the design rule: no `gpui`, no window/store types and no
UI-thread blocking in `warp-agent-core`. Commands are typed, durable runs carry
explicit states, and errors keep the existing named prefixes plus the new
`gui-required:` and `gui-disconnected:` prefixes.

```rust
// crates/warp-agent-core/src/runtime/runs.rs
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// A durable prompt turn owned by the runtime.
/// Only `RunOwner::Runtime` turns are eligible for automatic recovery.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub state: RunState,
    pub owner: RunOwner,
    pub workspace: String,
    pub session: Option<String>,
    pub prompt: String,
    pub result: Option<String>,
    pub error: Option<String>,
}
```

Conventions:

- Module/file names are snake_case; types are UpperCamelCase; wire fields and
  on-disk JSON are snake_case.
- Keep the existing prose-comment style: comments explain why, not what.
- New door/harness failures use `unknown:`, `disabled:`, `unavailable:`,
  `unsupported:` or the new `gui-required:` / `gui-disconnected:` prefixes.
- No `unwrap`/`expect` on request, file, network or child-process paths.
- One source of truth per contract: shared door constants live in
  `warpui-kit-platform::door`; agent-only protocol details live in
  `warp-agent-core::protocol`; UI never redefines either.

## Testing Strategy

- Use the repository's existing Rust unit tests and integration probes
  (`cargo test`, GPUI headless probes with `gpui-kit` test support).
- All default tests use scratch `HOME`/data directories, fake harness
  executables or local stub HTTP/WS servers. Never start a real user session,
  call a real model or touch the developer's `~/.warp/agent`.
- Core tests cover the door wire contract over raw loopback sockets, run
  lifecycle and recovery state transitions, settings/permission policy,
  ownership guards and atomic versioned persistence.
- Multi-process CLI tests spawn the real `warp-agent-cli` with a fake harness,
  assert endpoint publication, on-demand start, single-owner behaviour,
  graceful shutdown and restart recovery.
- GUI probes attach to a fake protocol-4 door where UI work is under test; no
  probe requires a live GUI window opened by a sibling app.
- Warp Station and warp-flow probes use fake CLI executables/doors in a scratch
  `HOME` and assert that background work never launches the GUI, while UI-only
  actions open/require the GUI and surface `gui-required` when unavailable.
- Recovery tests inject crashes/restarts at journal boundaries and assert:
  completed turns are not re-sent; active runtime-owned turns continue in the
  same session; cancelled runs stay cancelled; external sessions are never
  auto-prompted; questions wait; auto-allow follows the current settings.
- Existing probes for door, permissions, settings, Flow sheet, worktrees and
  server controls must pass after the migration.

## Boundaries

### Always

- Run the focused tests and the app/core lint and format gates before finishing
  a task; record the real command evidence in `tasks/todo.md`.
- Keep the cross-app contract in step: a wire, endpoint, field or error change
  updates `warp-suite` docs, the shared kit contract and both client apps in
  the same landing window.
- Keep runtime work off the GPUI main thread; keep harness children supervised
  and cleaned up on stop, with exact shapes added to the stale-child sweep.
- Persist versioned JSON atomically, keep private runtime/auth files private,
  and never log tokens or transcript text.
- Make runtime-owned vs external session ownership explicit and test it.
- Use a scratch home or fake CLI/harness in tests.

### Ask first

- Adding a third-party dependency or a new crate that changes the build graph.
- Changing Warp Flow's gate/approval semantics, Warp Station's settings/UX, or
  any other app's policies.
- Changing the endpoint location, protocol version beyond 4, data schema after
  it ships, or adding an OS login/auto-start service.
- Deleting or rewriting an unsupported/older data document.
- Any change that lets the runtime open a GUI or answer a human question on its
  own.

### Never

- Let the GUI own a harness, a door port/token or a second runtime while the
  CLI is hosting.
- Start the GUI implicitly for a background command.
- Auto-answer questions, or auto-continue a harness session owned by an external
  client.
- Re-send the original prompt for completed or in-flight runtime-owned work, or
  silently drop an interrupted run.
- Put GPUI types in the runtime crate or block the UI thread with file, HTTP or
  process work.
- Rename/delete another app's data or silently replace an older schema.
- Leave a harness child orphaned or kill a verified adopted child.

## Success Criteria

- `warp-agent-cli` builds and ships on Linux and Windows beside the GUI, is
  staged beside the registered `warp-agent` executable and resolved from its
  directory (not a separate suite-app registry entry), and answers
  `--help`/`--version` without starting the runtime.
- `warp-agent-cli start` starts one headless host on demand; repeated/client
  starts converge on the same endpoint; `stop` gracefully shuts down children,
  preserves recoverable runtime-owned runs and retires the endpoint.
- The door is served by the CLI at `~/.warp/agent/ipc.*` with protocol 4;
  Warp Station and warp-flow require protocol 4 and work with the Warp Agent
  GUI closed.
- `run-prompt`, `run`, `runs`, `cancel`, `models`, `status`, `harness`,
  `subscribe`/`unsubscribe` and `ping` work headless. `open-workspace` and
  `new-chat` return a stable `gui-required:` error without an attached GUI and
  are handled when the GUI attaches.
- Warp Station's background wands/summaries and warp-flow's step sessions work
  with no Warp Agent window running; Station and warp-flow only launch the GUI
  for UI actions.
- Warp Agent opens, starts/attaches to the CLI, lists runtime-owned sessions,
  runs prompts/permissions/questions and survives GUI close/reopen and CLI
  restart without duplicating work; hidden background runs remain hidden and
  their results remain queryable through the run APIs.
- Runtime-owned active turns recover after a CLI restart. Completed turns are
  not re-sent; interrupted sessions continue in the same session with a
  bounded recovery prompt; cancelled turns stay cancelled; externally owned
  harness sessions are preserved but never auto-continued.
- Auto-allow behaves the same in headless operation; questions always wait for
  a person; Flow's gates and Station's settings/UX are unchanged.
- The full gate passes for Warp Agent, Warp Station, warp-flow and the suite
  pieces changed, and the cross-app contract documentation describes the CLI
  runtime rather than the old GUI door.

## Out of Scope (Deferred)

- OS login service/systemd/Windows service autostart; V1 starts on demand or
  from the CLI.
- GUI-less `open-workspace`/`new-chat` and a headless UI surface.
- Automatic continuation of externally owned harness sessions (warp-flow).
- Changing Warp Flow's question/approval gates, Warp Station's AI settings, or
  other apps' policies.
- Remote/multi-user runtime access, TLS or binding beyond loopback.
- Importing older settings/runtime schemas or migrating old GUI-hosted runs.
- Running the old GUI-owned door concurrently with the CLI-hosted door.
- macOS packaging and RPC transport other than the suite door.
- Exactly-once side effects for tool calls interrupted inside a harness child;
  recovery is explicit, bounded and never silently repeats provably completed
  work.

## Open Questions

None.
