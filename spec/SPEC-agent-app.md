# Spec: Agent App (GUI Client) — V1

Status: accepted (implemented 2026-12-21)
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)
Follow-up delta: [`SPEC-prompt-wand.md`](SPEC-prompt-wand.md) — composer prompt
wand, optimizer settings and the shared prompt-template kit (implemented
2026-12-26).

## Objective

The GPUI application is a first-class client of the CLI-owned runtime without
losing the product's existing behaviour. The window stays the place for
workspaces, tiles, composers, permission/question cards, worktree chats and the
Flow sheet, but it no longer owns harness processes, the door endpoint, the
model cache, settings persistence or durable run state. Closing the window
leaves the headless runtime and its work running; opening it again attaches,
reconciles and shows runtime-owned chats (including recovered visible work;
hidden background runs stay hidden from chat lists).

The target user is the existing Warp Agent desktop user who should not have to
know where the runtime lives. Success is a normal-looking app that starts the
runtime on demand when it is missing, works as a client of an already-running
runtime, and never creates a second host or a second copy of a run.

## Before this change

The GUI process started logging and then owned the runtime: it spawned the net
thread, created harnesses, ran the door and wrote settings, the model cache,
UI state and the endpoint. Closing the window stopped the runtime and children.
`ui.json` and `settings.json` were both written by the GUI, and the Flow sheet
rode the agent net thread.

## Accepted behavior

### Startup and attachment

1. The GUI keeps its `--version`/startup support path and logging, but never
   reaps harness children and never probes or owns the agent door. Startup
   resolves the companion `warp-agent-cli` through the shared helper (same
   registered-app directory rule; no PATH/neighbour fallback), asks it to ensure
   the headless host, waits boundedly for the protocol-4 endpoint and attaches
   with `gui-attach`. If no host is running, launching the GUI is an explicit
   action that may start it. There is no embedded/in-process fallback and no
   second runtime owner.
2. A missing companion, spawn failure, old v3/unknown owner, auth refusal,
   timeout, refused attachment or shutdown during startup is a distinct named
   startup error (`StartupError`). It is printed to stderr and shown in a
   minimal visible startup error window with a close/quit handler, then the
   process exits; it never kills or steals an old owner.
3. A second GUI launch never opens a second window. Its `gui-attach` receives
   `gui-already-attached`; the host sends `focus` to the attached GUI. Launch
   folders from the second process are forwarded as `open-workspace` before the
   second process exits, preserving folder forwarding. If the old GUI detaches
   during the forwarding race, the second process retries normal attachment
   instead of forwarding over its own attachment.
4. The GUI owns only presentation state (`ui.json` plus its append-only
   `prompt_history.jsonl`): window geometry, layout/tiles/open-chat ordering,
   drafts, sidebar widths/visibility, favorites/pins and other pure UI state.
   Runtime-owned state
   (settings, workspaces/sessions existence, model cache, runs, asks) comes from
   the CLI. `ui.json`'s current schema stays; workspace/session entries in it are
   presentation intentions reconciled against the runtime snapshot, not the
   authority for session life.

### Runtime client

- A GUI-side client layer (`src/client.rs`, on its own OS thread/tokio runtime,
  never the GPUI main thread) speaks protocol 4 to the CLI: `gui-attach`,
  `settings`, `status`, subscriptions, harness methods, `asks`, `runs` and
  runtime-owned prompt submissions (`run-prompt` with or without an existing
  runtime-owned session). The store receives typed client events through
  channels; the adapter never auto-retries a request, never re-sends a pending
  prompt after reconnect, and never creates a session for an event.
- **Ownership reconciliation:** on attach/reconnect the client fetches a fast
  state bundle in deterministic order — settings, status, a subscription, the
  `asks` snapshot and recent runs — while live pushes (including asks) are
  buffered and replayed after the bundle applies. Once that bundle is applied,
  an independent worker fetches the models catalogue and the default harness's
  agent presets (`harness agents`), applying each answer as its own outcome, so
  a cold or failing harness catalogue cannot delay or fail the fast bundle.
  Status is authoritative: external sessions are remembered and never
  shown as chats; rows whose harness is disabled are dropped; subagent rows
  (non-empty `parent` or `origin: subagent`) are filed under their parent
  instead of the sidebar; visible runtime rows refresh the workspace/session
  lists. Stale runtime-origin rows and workspaces are pruned, while
  presentation-only workspaces (General, `ui.json`, open-workspace) are
  preserved. Runtime-owned sessions are visible; hidden background sessions
  never appear.
- **Prompts:** a chat's first send uses the runtime-owned `run-prompt` path
  (creating a runtime-owned session), and follow-up sends use the same
  runtime-owned prompt path for the existing session. Each submission carries a
  durable GUI idempotency key; a reconnect/retry re-queries the durable run
  rather than creating a second turn. The GUI never uses `harness send_prompt`
  for chats it owns; that path remains client-owned for external clients such
  as warp-flow. The GUI maps the observed session to its tile and never creates
  a second session when the run's session appears.
  Composer attachments travel with the same `run-prompt` request as base64
  files; an attachment-only send carries an empty prompt. The user bubble draws
  its attachments immediately (image thumbnails and file chips) and a restored
  transcript folds the harness's `file` parts into the same bubble instead of
  drawing standalone rows. Sending consumes the composer copies; a rejected
  send returns them to the composer.
- **Draft slash commands and catalog sessions:** a draft's slash command or
  skill is an ordinary first send: `run-prompt` with the `command`/`skill`
  field, so it has a durable run. Only a catalog refresh that needs a session
  creates one first, through `harness create` with `"ownership": "runtime"`
  and a draft title, and adopts it into the tile. Without the runtime ownership
  flag the session would be external and never promptable from the GUI. Normal
  `harness create` calls for other clients keep the default external ownership.
- **Draft folder:** a draft runs in the folder it was opened in, whatever the
  sidebar selects before it is sent.
- **Launch:** the chats that were open last time are not reopened by
  themselves. A strip names how many there are until Restore or Ignore is
  pressed.
- **Remove workspace:** the confirm click names how many chats (pinned and
  working ones counted) it deletes for good. Working agents are stopped first.
  Another app's sessions in the folder and the folder on disk are not touched.
  The folder stays out of the sidebar (`ui.json` `removed_workspaces`) until it
  is opened again or a chat turns up in it, which includes one whose delete
  failed.
- **Sessions/workspaces:** the runtime snapshot/list is authoritative; the GUI
  renders runtime-owned sessions and workspaces and may still open unmanaged
  backend sessions for compatibility. A runtime-owned prompt into an unmanaged
  session adopts it as runtime-owned. External sessions (Flow's) are not shown
  as chats and are never taken over.
- **Permissions and questions:** the runtime owns pending asks and the
  auto-allow policy. It sends ask events (including whether/how a permission is
  armed for auto-allow and when it will be answered) and resolution events. The
  GUI draws the existing cards/countdowns from `auto_countdown` and sends manual
  replies through harness methods (`reply_permission`/`reply_form`), but never
  arms, counts down or auto-answers a permission itself. Questions never
  auto-answer and remain parked while no GUI is attached. An ask whose
  resolution marks it `auto_answered` does not raise a “Needs you” alert.
- **Settings:** on attach the GUI fetches `settings` and initializes its
  `AppSettings` from the runtime; all existing settings save points (settings
  page, composer model/variant/agent defaults, theme/text size, auto-allow,
  etc.) send `settings-set` to the runtime and apply the returned snapshot. A
  save error is shown and does not silently pretend to persist. The GUI never
  opens `settings.json` for writing.
- **Runtime events:** session/workspace changes, streamed harness events, run
  states (including recovered ones), ask events and status pushes feed the
  existing store/view model. `gui-call`/`focus` control pushes are typed client
  events. Run state/progress keep the durable run id; recovered visible terminal
  results appear as notes without duplicating rows.
- **Models and agent presets:** model catalogs and the selected harness's agent
  presets come from runtime requests (`models` and `harness agents`) and
  `models-loaded`/`agents-loaded` events; the runtime owns `cache/models.json`.
  A chat's own model and effort come from its transcript's message `info`
  (`providerID`, `modelID`, `variant`) when the per-session composer row has no
  real pick, and from the same `info` on a live `message` frame while a turn
  runs; a catalogue that lands after the transcript re-reads the tile's context
  limit so the header readout names a percentage.
  Switching a harness re-reads that harness's catalog and presets and clears a
  draft's model/variant/agent when they belonged to the old harness (a preset
  from one harness is not an agent on the other). The composer agent picker is
  fed from these presets.
- **Flow sheet:** `src/flow.rs` remains a client of warp-flow's own door and
  runs on a GUI-owned background runtime/thread (`src/flow_runtime.rs`) with its
  own event lane. It is not a runtime-owned feature and does not open the agent
  door. Its protocol/behaviour is unchanged.
- **Notices/alerts:** desktop notices, focus-dependent alert policy and sound
  stay in the GUI; they observe runtime events. Auto-allow is not part of that
  UI policy.
- **Worktrees:** the GUI still uses `warpui-kit-worktree` (through its worktree
  worker, off the UI thread) to create/attach worktree chats; the first send of
  a draft with the toggle waits for the checkout, installs the folder as a
  workspace and passes it to the runtime as the prompt workspace. The GUI never
  runs git directly and the runtime does not own worktree policy. A missing
  worktree folder shows the restore affordance instead of sending; a worktree
  folder in `ui.json` is an ordinary workspace entry.

### Close, reconnect and recovery

- Closing the main window exits the GUI and detaches it from the runtime; it
  must **not** send `shutdown`, stop harnesses or stop the CLI host. The local
  client adapter and Flow worker are stopped and the process exits; the runtime
  continues headless.
- If the runtime connection drops unexpectedly while the GUI is open, the GUI
  shows a disconnected state and reconnects with bounded backoff. It may
  ensure/start the headless host on unexpected loss (re-ensuring through the
  shared companion helper, bounded attempts, with a test seam), but treats an
  explicit host shutdown (`subscribe-closed`/client `Shutdown`) as intentional
  and does not immediately restart it. While reconnecting, the GUI does not
  re-send prompts or answers; it reattaches as GUI, re-subscribes, fetches
  status/settings/runtime sessions, asks and run snapshots, then reconciles tiles
  and pending asks using durable run ids / idempotency keys. Recovered terminal
  results for chats that were open appear without duplicating rows.
- A GUI crash or close loses no runtime-owned work. On the next launch the GUI
  attaches and surfaces recovered runtime-owned visible chats; hidden background
  runs remain out of the chat list. A run still waiting on a question/permission
  shows its card from the recorded ask. A visible run marked `interrupted` shows
  its visible reason instead of a silently missing chat.
- Unmanaged/external sessions are never auto-prompted by the GUI's reconnection.
  Flow's sheet and Flow's own sessions stay controlled by warp-flow.

### UI-only commands

- While attached, the GUI receives `gui-call` pushes for `open-workspace` and
  `new-chat` from the CLI and performs them with the same behaviour as today's
  door commands (create/focus a workspace/chat, prefill, auto-send, model/harness
  selection, sidebar/focus behaviour), then sends `gui-reply` with the result or
  named error. If the GUI detaches mid-call, the CLI returns
  `gui-disconnected:` to the caller.
- The GUI's own "open in warp-agent" style launch paths remain possible via the
  GUI executable; background clients do not need a window.
- `focus` pushes raise/activate the window; they are not a new runtime.

### Existing feature parity

All existing desktop features and probes remain the acceptance bar: tile grid,
sidebar/workspace nesting, composer queues/slash commands/history, streaming
markdown/diffs, permission/question cards and auto-allow display, subagent
trees, "Needs you"/notices, worktree chats, title bar/window controls, model/
variant/agent pickers and the Flow sheet. Existing probes are rewritten only
where their transport is the old in-process door/store; their UI assertions
stay. No probe launches a real harness, a real GUI window from a sibling app or
touches the developer's `~/.warp/agent`.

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
src/main.rs                 thin binary, windowed subsystem on Windows
src/startup.rs              companion ensure, attach, second-instance forwarding,
                            named startup error view
src/client.rs               GUI-side protocol-4 client/connection/events bridge
src/store/mod.rs            view model; client events; settings via runtime
src/store/runtime.rs        snapshot/reconciliation, run prompts, asks, UI calls
src/store/permissions.rs    renders asks/replies only; policy stays in core
src/settings.rs             UiState + GUI settings view (AppSettings from core)
src/flow.rs                 Flow sheet client on GUI-side background runtime
src/flow_runtime.rs         Flow worker OS thread/tokio runtime and event lane
src/ui/**                   unchanged views/behaviour, wired to client events
tests/**                    probes over the fake protocol-4 runtime seam
```

The app depends on `warp-agent-core` for shared types and protocol/client
helpers, never for an in-process server/harness host. The removed legacy
`src/store/ipc.rs`, `src/store/harness_events.rs` and in-process runtime paths
have no replacement.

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
  embedded fallback; v3 owner refused; startup error view shown for each named
  failure; second GUI focuses existing and forwards folders.
- **Client conversion:** new chat first prompt creates a runtime-owned session;
  follow-ups use the runtime-owned path; no duplicate session/tile when the
  session appears; streamed text/tool/permission/question events reconstruct
  the existing UI; model refresh, agent presets and sessions load via protocol 4;
  draft slash commands send `run-prompt` with their command field.
- **Settings/permissions:** each settings save path sends `settings-set` and
  applies the returned snapshot; failure surfaces; auto-allow cards/countdowns
  reflect runtime events only; no UI auto-answer; question cards wait and
  restore after reappear.
- **Lifecycle:** closing/relaunching GUI leaves runtime running; runtime
  continues a chat while GUI is closed; reopen shows recovered visible work
  while hidden background runs stay hidden; abrupt CLI loss
  reconnects/reconciles without duplicating prompts; explicit stop is not
  immediately undone; single-instance focus.
- **Regression:** all existing UI probes, Flow sheet probe, worktree probe,
  settings/permission probes and title bar probes pass after transport seam
  updates; no live harness/network.

## Boundaries

- **Always:** auto-start/attach the headless CLI on launch; use protocol 4;
  keep runtime work off the UI thread; send runtime-owned prompts through the
  runtime path; reconcile snapshots after reconnect; keep UI state in
  `ui.json`; send draft session creation with runtime ownership; test with fake
  door/scratch home.
- **Ask first:** changing `ui.json` schema or window-close semantics (e.g.,
  tray), adding a fallback in-process runtime, changing the Flow sheet, or
  exposing a new UI surface for recovery/asks.
- **Never:** own harnesses, children or the door in the GUI; write
  settings/cache/runtime state/endpoints directly; stop the CLI on window close;
  auto-answer questions or arm auto-allow in the UI; auto-continue external
  sessions; re-send prompts on reconnect; show external Flow sessions as chats;
  fall back to an in-process runtime when the CLI is missing.

## Success Criteria

- Cold-launching the GUI starts/attaches the headless CLI and opens a working
  window; a second launch focuses the existing window; no GUI process owns a
  harness child or endpoint file.
- Closing the window leaves the CLI host and active runtime work running;
  reopening attaches and shows runtime-owned chats, recovered runs and pending
  asks without duplicates.
- Chat sends, streaming, models, agent presets, permissions, questions,
  settings, worktrees, draft slash commands and the Flow sheet behave as today;
  auto-allow is runtime-owned and GUI cards reflect it; UI never auto-answers.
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

None.
