# Spec: Agent App (GUI Client) — V1

Status: proposed
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

Turn the GPUI application into a first-class client of the CLI-owned runtime
without losing the product's existing behaviour. The window stays the place for
workspaces, tiles, composers, permission/question cards, worktree chats and the
Flow sheet, but it no longer owns harness processes, the door endpoint, the
model cache, settings persistence or durable run state. Closing the window must
leave the headless runtime and its work running; opening it again must attach,
reconcile and show runtime-owned chats (including recovered visible work;
hidden background runs stay hidden from chat lists as today).

The target user is the existing Warp Agent desktop user who should not have to
know where the runtime lives. Success is a normal-looking app that starts the
runtime on demand when it is missing, works as a client of an already-running
runtime, and never creates a second host or a second copy of a run.

## Current Behavior

- `src/lib.rs` runs logging, the panic hook, stale-child reaping,
  `ipc::try_forward`, then starts GPUI. Inside the window it spawns
  `oc::spawn_net_thread`, creates the GPUI `Store`, starts the door and runs all
  harnesses in that process. Closing the window stops the runtime and children.
- `src/store/**` owns both presentation and execution state: tiles, sidebar,
  drafts, queues, permission cards, auto-allow countdowns, model catalogs,
  sessions, background runs, pending harness calls and the Flow sheet polling.
- `src/settings.rs` holds `AppSettings` and `UiState`; the app writes
  `settings.json`, `ui.json` and `cache/models.json`.
- `src/ipc.rs` writes the endpoint; `ipc::try_forward` makes a second launch
  hand its folders to the running GUI before GPUI starts.
- `src/flow.rs` (the Flow sheet) is a client of warp-flow's own door and is
  spawned on the same net thread as the agent runtime.
- Existing headless probes drive the real `Store` and door/window paths; they
  are the regression bar for this migration.

## New Behavior

### Startup and attachment

1. The GUI keeps its `--version`/startup support path and logging, but stops
   reaping harness children and stops probing/owning the agent door. It removes
   the old embedded runtime startup entirely: one runtime owner, never a
   fallback to an in-process engine.
2. On launch it resolves the companion `warp-agent-cli` through the shared
   helper (same registered-app directory rule; no PATH/neighbour fallback), asks
   it to ensure the headless host, waits boundedly for the protocol-4 endpoint,
   connects and sends `gui-attach`. If no host is running, launching the GUI is
   an explicit action that may start it. If a v3/unknown owner holds the door,
   refuse to start a second runtime and report a clear "old Warp Agent window
   owns the door; close/update it" error; do not kill it.
3. A second GUI launch never opens a second window. Its `gui-attach` receives
   `gui-already-attached`; the CLI sends `focus` to the attached GUI. Launch
   folders from the second process are delivered as `open-workspace` to the
   attached GUI before the second process exits, preserving today's folder
   forwarding.
4. The GUI owns only presentation state (`ui.json`): window geometry,
   layout/tiles/open-chat ordering, drafts, sidebar widths/visibility, prompt
   history, favorites/pins and other pure UI state. Runtime-owned state
   (settings, workspaces/sessions existence, model cache, runs, asks) comes
   from the CLI. `ui.json`'s current schema stays; session/workspace entries in
   it are presentation intentions reconciled against the runtime snapshot, not
   the authority for session life.

### Runtime client

- A GUI-side client layer (on the existing off-UI runtime/thread model) speaks
  protocol 4 to the CLI: `gui-attach`, `settings`, `status`, subscriptions,
  harness methods, and runtime-owned prompt submissions (`run-prompt` with or
  without an existing runtime-owned session). All network/file/process work
  stays off the GPUI main thread; the store receives client events through
  channels just as it receives harness events today.
- **Prompts:** a chat's first send uses the runtime-owned `run-prompt` path
  (creating a runtime-owned session), and follow-up sends use the same
  runtime-owned prompt path for the existing session. The GUI does not use
  `harness send_prompt` for chats it owns; that path remains client-owned for
  external clients such as warp-flow. This is what lets runtime-owned GUI turns
  recover and keeps Flow sessions untouched. The GUI maps the observed session
  to its tile; it never creates a second session when the run's session appears.
- **Sessions/workspaces:** the runtime snapshot/list is authoritative; the GUI
  renders runtime-owned sessions and workspaces and may still open/unmanaged
  backend sessions for compatibility. A runtime-owned prompt into an unmanaged
  session adopts it as runtime-owned. External sessions (Flow's) are not shown
  as chats and are never taken over.
- **Permissions and questions:** the runtime owns pending asks and the
  auto-allow policy. It sends ask events (including whether/how a permission is
  armed for auto-allow and when it will be answered) and resolution events. The
  GUI draws the existing cards/countdowns and sends manual replies through
  harness methods (`reply_permission`/`reply_form`), but never arms, counts
  down or auto-answers a permission itself. Questions never auto-answer and
  remain parked while no GUI is attached.
- **Settings:** on attach the GUI fetches `settings` and initializes its
  `AppSettings` from the runtime; all existing settings save points (settings
  page, composer model/variant/agent defaults, theme/text size, auto-allow,
  etc.) send `settings-set` to the runtime and apply the returned snapshot.
  A save error is shown and does not silently pretend to persist. The GUI never
  opens `settings.json` for writing.
- **Runtime events:** session/workspace changes, streamed harness events, run
  states (including recovered ones), ask events and status pushes feed the
  existing store/view model. The runtime must provide enough initial snapshot
  and replay/query data for a newly attached or reattached GUI to reconstruct
  chats and pending cards.
- **Models:** model catalogs come from `models`/events; the runtime owns
  `cache/models.json`. The GUI may request a refresh through the door.
- **Flow sheet:** `src/flow.rs` remains a client of warp-flow's own door and
  moves onto a GUI-owned background runtime/thread (it is no longer started by
  the agent net thread). It is not a runtime-owned feature and does not open
  the agent door. Its protocol/behaviour is unchanged.
- **Notices/alerts:** desktop notices, focus-dependent alert policy and sound
  stay in the GUI; they observe runtime events. Auto-allow is not part of that
  UI policy.
- **Worktrees:** the GUI still uses `warpui-kit-worktree` to create/attach
  worktree chats; it passes the resulting folder to the runtime as a workspace.
  The GUI never runs git directly and the runtime does not own worktree policy.

### Close, reconnect and recovery

- Closing the main window exits the GUI and detaches it from the runtime; it
  must **not** send `shutdown`, stop harnesses or stop the CLI host. The runtime
  continues headless. The GUI's `shutdown`/net-thread stopping logic is removed.
- If the runtime connection drops unexpectedly while the GUI is open, the GUI
  shows a disconnected state and reconnects with bounded backoff. It may
  ensure/start the headless host when the loss was unexpected, but it treats an
  explicit host shutdown (`shutdown`/`subscribe-closed` reason) as intentional
  and does not immediately restart it. While reconnecting, the GUI does not
  re-send prompts or answers; it reattaches as GUI, re-subscribes, fetches
  status/settings/runtime sessions and run snapshots, then reconciles tiles and
  pending asks (using durable run ids / idempotency keys). Recovered terminal
  results for chats that were open appear without duplicating rows.
- A GUI crash or close loses no runtime-owned work. On the next launch the GUI
  attaches and surfaces recovered runtime-owned visible chats; hidden
  background runs remain out of the chat list. A run still waiting on a
  question/permission shows its card with the recorded ask. A visible run
  marked `interrupted` shows its visible reason instead of a silently missing
  chat.
- Unmanaged/external sessions are never auto-prompted by the GUI's reconnection.
  Flow's sheet and Flow's own sessions stay controlled by warp-flow.

### UI-only commands

- While attached, the GUI receives `gui-call` pushes for `open-workspace` and
  `new-chat` from the CLI and performs them with the same behaviour as today's
  door commands (create/focus a workspace/chat, prefill, auto-send, model
  selection, sidebar/focus behaviour), then sends `gui-reply` with the result
  or named error. If the GUI detaches mid-call, the CLI returns
  `gui-disconnected:` to the caller.
- The GUI's own "open in warp-agent" style launch paths remain possible via the
  GUI executable; background clients do not need a window.
- `focus` pushes raise/activate the window; they are not a new runtime.

### Existing feature parity

All existing desktop features and probes remain the acceptance bar: tile grid,
sidebar/workspace nesting, composer queues/slash commands/history, streaming
markdown/diffs, permission/question cards and auto-allow display, subagent
trees, "Needs you"/notices, worktree chats, title bar/window controls, model
pickers and the Flow sheet. Existing probes are rewritten only where their
transport is the old in-process door/store; their UI assertions stay.

## Commands

```sh
cargo build --locked --bins
cargo test --locked -p warp-agent-core
cargo test --locked -p warp-agent
cargo test --locked -p warp-agent --test door_probe
cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings
cargo fmt --all --check
```

Probes must run headless with a fake protocol-4 CLI/door and a scratch
`HOME`/registry; no test may open a real GUI window from a sibling app.

## Project Structure

```text
src/lib.rs                  startup, ensure/attach, window startup, close detach
src/main.rs                 thin binary, --version, windowed subsystem on Windows
src/client.rs (new)         GUI-side protocol-4 client/connection/events bridge
src/store/mod.rs            view model; client events; settings via runtime
src/store/ipc.rs            removed/retired; client event handlers replace it
src/store/permissions.rs    renders asks/replies only; policy moved to core
src/settings.rs             UiState + GUI settings view (AppSettings from core)
src/flow.rs                 Flow sheet client on GUI-side background runtime
src/ui/**                    unchanged views/behaviour, wired to client events
tests/**                    rewritten transport seams; UI assertions preserved
```

The app depends on `warp-agent-core` for shared types and protocol/client
helpers, never for an in-process server/harness host.

## Code Style

- The UI thread never blocks on the door, file IO, harness or settings.
  Client requests and event delivery use the existing async-channel/background
  runtime discipline.
- Presentation state is separated from runtime state: never cache a runtime
  session's ownership/status as truth in `ui.json`; reconcile from runtime
  snapshots/events.
- No direct writes to `settings.json`, `runtime.json`, `runs/`, model cache or
  endpoint files. UI code asks the client; the client asks the runtime.
- Keep existing store/view derivation rules (permission ownership, subagent
  cards, background hiding, queued messages) where they are pure presentation;
  move only authority to the runtime.
- Tests use a fake door with protocol 4 and fake events; a client attach test
  asserts no harness child is spawned by the GUI process.

## Testing Strategy

- **Startup/attach:** cold start starts CLI headlessly, attaches; running CLI
  attaches without a second start; missing companion produces a clear error, no
  embedded fallback; v3 owner refused; second GUI focuses existing and forwards
  folders.
- **Client conversion:** new chat first prompt creates a runtime-owned session;
  follow-ups use the runtime-owned path; no duplicate session/tile when the
  session appears; streamed text/tool/permission/question events reconstruct
  the existing UI; model refresh and sessions load via protocol 4.
- **Settings/permissions:** each settings save path sends `settings-set` and
  applies the returned snapshot; failure surfaces; auto-allow cards/countdowns
  reflect runtime events only; no UI auto-answer; question cards wait and
  restore after reappear.
- **Lifecycle:** closing/relaunching GUI leaves runtime running; runtime
  continues a chat while GUI is closed; reopen shows recovered visible work
  while hidden background runs stay hidden;
  abrupt CLI loss reconnects/reconciles without duplicating prompts; explicit
  stop is not immediately undone; single-instance focus.
- **Regression:** all existing UI probes, Flow sheet probe, worktree probe,
  settings/permission probes and title bar probes pass after transport seam
  updates; no live harness/network.

## Boundaries

- **Always:** auto-start/attach the headless CLI on launch; use protocol 4;
  keep runtime work off the UI thread; send runtime-owned prompts through the
  runtime path; reconcile snapshots after reconnect; keep UI state in
  `ui.json`; test with fake door/scratch home.
- **Ask first:** changing `ui.json` schema or window-close semantics (e.g.,
  tray), adding a fallback in-process runtime, changing the Flow sheet, or
  exposing a new UI surface for recovery/asks.
- **Never:** own harnesses, children or the door in the GUI; write
  settings/cache/runtime state/endpoints directly; stop the CLI on window close;
  auto-answer questions or arm auto-allow in the UI; auto-continue external
  sessions; re-send prompts on reconnect; show external Flow sessions as chats;
  fall back to an embedded runtime when the CLI is missing.

## Success Criteria

- Cold-launching the GUI starts/attaches the headless CLI and opens a working
  window; a second launch focuses the existing window; no GUI process owns a
  harness child or endpoint file.
- Closing the window leaves the CLI host and active runtime work running;
  reopening attaches and shows runtime-owned chats, recovered runs and pending
  asks without duplicates.
- Chat sends, streaming, models, permissions, questions, settings, worktrees
  and the Flow sheet behave as today; auto-allow is runtime-owned and GUI cards
  reflect it; UI never auto-answers.
- Unexpected CLI loss reconnects/reconciles without duplicate prompts; graceful
  host stop is respected and not immediately restarted.
- External GUI commands (`open-workspace`/`new-chat`) are performed by the
  attached GUI and `gui-disconnected:` is returned on mid-call loss.
- Existing UI probes and the full Warp Agent/core gate pass.

## Out of Scope

- New UI features, tray/background-window mode, multiple windows or a UI
  redesign.
- Changing warp-flow's own door or the Flow sheet's protocol.
- GUI-owned settings editing beyond routing the existing settings mutations to
  the runtime.
- Hosting the runtime inside the GUI or supporting a mixed old/new door.
- Reworking desktop notification/alert semantics beyond consuming runtime
  events.

## Open Questions

None blocking.
