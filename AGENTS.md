# warp-agent — agent instructions

Read [`../warp-suite/AGENTS.md`](../warp-suite/AGENTS.md) first. This file adds
only the app-specific facts. The user-facing description is in
[`README.md`](README.md).

## Shape

A library (`warp_agent`) plus a thin GUI binary: `src/lib.rs` owns the module
list and `run()`, `src/main.rs` only carries the Windows console attribute and
calls `warp_agent::run()`. The boundary exists so a probe can open the real
`WarpWindow`. A second console binary, `src/bin/warp-agent-cli.rs`, imports only
`warp_agent_core` and the suite platform crates; it never imports this library
or the UI framework. Its host/client/doctor logic lives in the core
(`host.rs`, `client.rs`, `doctor.rs`), with the CLI contract in
[`docs/cli.md`](docs/cli.md). Keep `default-run = "warp-agent"` and
`gui_bin = "warp-agent"` in `app.toml`.

The app's files live at the current suite layout only: `~/.warp/agent` for
settings, UI state, the model cache, the General workspace and the door
endpoint, and `~/.warp/logs` for logs. `settings.json`, `ui.json` and the model
cache are versioned documents at the current `schema_version`; an unversioned,
older-schema or non-object file is unsupported — load logs it, reads defaults
and leaves the file untouched, with no importer.

## Startup order

1. `logging::initialize()`; keep the guard. Then
   `services::install_panic_hook()`.
2. `ipc::try_forward(&folders)` — a live instance takes the launch folders and
   this process exits; a second launch never opens a second window.
3. `Store::new`, `bootstrap::init` (the retheme closure re-derives
   `store.fonts` and `store.accent`), then the composer key bindings, the
   launch folders, the net-event pump and the countdown loop.

## Headless host and CLI

`serve` is the only command that initializes logging and owns a runtime. It
takes the cross-platform file lock `~/.warp/agent/instance.lock`, treats a live
protocol-4 endpoint as idempotent success, and refuses an old/unknown owner
without stealing it. `start` spawns `serve` detached only when no listener
answers; `stop` never auto-starts and never kills an old owner; `doctor` is
standalone, read-only and creates no file or log. The CLI prints the family
version line before touching paths, and its help/version/usage paths create no
files. Tests set `WARP_AGENT_DISABLE_REAP=1` on spawned hosts so the process
table sweep never touches the developer machine (adoption still runs).
`warp_agent_core::client::DoorClient` is the shared blocking protocol-4 client
for the CLI and later headless commands.

## The door (owned here)

The wire contract lives in `warpui_kit_platform::door`; warp-agent is the
server and Warp Station is the client. Endpoints are
`~/.warp/agent/ipc.{port,token}`: one token line, then one `{"id", "cmd"}`
request and one answer.

- Commands: `ping`, `open-workspace`, `new-chat`, `run-prompt`, `cancel`,
  `models`, `status`, and the `harness`/`subscribe`/`unsubscribe` namespace.
- `run-prompt`'s run id is the door's, not the client's: the answer keeps the
  client's `id` and adds the minted `run`. Two connections may both ask with
  id 1, so the door mints above the client namespace and translates a client's
  `cancel`/`run` filter back.
- The reader owns its socket on a task of its own and hands over whole lines;
  the connection's `select!` must never poll a `read_line` future it may drop
  (tokio's `read_line` is not cancel safe).
- Quit waits (bounded) for the net thread to confirm its adapters and children
  are stopped and the door unpublished.
- The app works fully standalone; a missing client changes nothing.
- **Changing a command, a field or an endpoint file name is a cross-app
  contract change: update Warp Station in the same commit.**

## The Flow surface

`src/flow.rs` is the client of warp-flow's own door; warp-flow owns it and the
contract is [warp-suite's cross-app
contracts](https://github.com/enginkirmaci/warp-suite/blob/main/README.md#cross-app-contracts).
`runs` is pull-only, so it is polled every 3 s. The token is regenerated every
launch, so the endpoint files are re-read on every attempt and an absent door
is a normal, named state — never a panic, never a blocked UI.

**Starting a run has no verb on purpose**: it stays warp-flow's action. Do not
add a start verb, a tile kind or a second board here — the door exists so both
UIs answer one writer (ADR-0012).

## Harnesses

`oc.rs` owns the `opencode serve` children (one per workspace) and `dsh.rs` the
one shared `dsh web`; `harness/` holds the `Harness` trait, the registry and
the two adapters that translate each wire format into the typed
`HarnessEvent`. No store code parses a harness format.

- dsh's launch token is exchanged at `/connect` for a `dsh-auth-*` cookie that
  dies with its WebSocket, so every reconnect re-exchanges it.
- dsh's title projection has two shapes (`session/list` flattens the title, a
  follow snapshot carries the object); reading only one made every chat show
  "New chat".
- dsh's live `assistant-stream` frames are presentation, never replay: the
  follow opts in with `assistantStream: true` (an older server that refuses it
  is retried without, so a chat never goes dark for a nicer stream), live part
  ids follow `fold_assistant_message`'s numbering so the durable commit
  replaces them in place, and a chunk gap or an abandoned attempt retracts
  the rows instead of splicing text the log never committed.
- A reconnect rebuilds that presentation from the follow's own baseline
  (`assistantStream.activeAttempt.stream`, the compact runs the server keeps
  for reconnecting followers) by folding it through the same rule: the text
  that streamed while nobody was following is filled in rather than lost, and
  a chat opened mid-answer starts with the text so far. `nextIndex` stays the
  server's cursor; the replay only supplies what the deltas could not.
- The transcript's "Working…" line is the turn's status, not a row. The typed
  path draws it from a step part; dsh's raw follow stream has no typed payload,
  so `session.status`/`session.idle` carry it. One text
  (`store::notes::STEP_NOTE`) and one `tile_note_once`, or the drawer and the
  remover disagree and the line stays forever.
- A live part's first frame is the whole text; after that the tail travels as
  `message.part.delta` with the length the row must reach. The store appends
  and **refuses a delta whose length does not fit** (a transcript fetched
  mid-answer, a dropped frame), so the next full snapshot — a completed block,
  a 4 KiB keyframe, a reconnect — is what repairs the row. Never let a delta
  be the only form: it is lossy by construction.
- A settled attempt that committed no message (`assistant/attempt`: failed,
  interrupted, cancelled) still keeps its compact stream, so its text is
  written with the live rows' ids and stays on screen — and a reload folds the
  same record. The live `end` frame therefore must not retract: the durable
  record that follows writes the same rows, and removing them first would
  blink the answer.
- A streamed `tool-call-delta` draws the tool row before the call commits (id
  `tool-{callId}`, the durable `tool/call`'s own); its arguments may not parse
  until complete, so the row carries the name and state and the input lands
  when the prefix parses.
- All network work is on a dedicated OS thread with its own tokio runtime.
  Never do file IO, HTTP or process work on the GPUI main thread.

## Runs and their tree

A subagent is a session with a parent, and one running set answers "is this
session's agent working" for chats and runs alike.

- The rows are derived, never accumulated: `sync_run_rows` rebuilds
  `running_agents` from the running set, the parent map (`subagent_by_session`),
  the listed children (`subagent_chats`) and the pending cards, so no path can
  leave a row disagreeing with the state. Change the state, then call it.
- The parent link is additive. A `session/title` fold carries no `parentID`,
  and "the event did not mention a parent" is not "this session has no parent":
  pass `parent_known` and the mapping survives. Only an explicit no-parent row
  detaches a child.
- dsh's `api-session/added` is the live source of a child's parent, origin and
  running flag, so a subagent that starts and finishes inside one parent turn
  is seen without waiting for a list. `api-session/removed` clears the row.
- One tree, three readers: the flyout (`tile_agents`, re-based so a direct
  child reads depth 0), the title bar's panel (`panel_rows`), and the door's
  status. The chip and the OS title count **chats**, never runs.
- A subagent is never a sidebar chat, even when a list row forgot its parent:
  `origin: subagent` is enough.
- Every ask lands in the **root chat** of its lineage; a subagent's own chat
  shows *Needs you* on its row but draws no card. Closing a chat re-parks its
  pending cards (`repark_pending_cards`), because dsh has no pull that could
  restore one.
- Stop routes by depth: a child goes through `subagents/interruptByUser`,
  a chat through `session/cancel` (`harness/dsh.rs`'s `interrupt_call`).

## The silent-agent alerts

Three outlets, one decision. `notices.rs` is the service (the toast stack, the
desktop copy, the chime) and `store/alerts.rs` is the policy (what an event is).
The gate — categories, focus, the 5 s dedup — is
`warpui_kit_platform::desktop_notify`, shared with Warp Station and Warp Flow,
and the player is `warpui_kit_platform::alert`; neither grows here.

- The chime rides the **same** answer the desktop copy got, so a bell never
  arrives without the notice that explains it. Turning sound off silences the
  bell only, never the bubble.
- `only_when_unfocused` is the family's rule and needs a focus poll. It rides
  the existing 1 Hz countdown loop, **above** `tick_countdowns`'s early return —
  a store with no auto-allow countdown has no tick at all otherwise.
- Two filters are load-bearing: a subagent's `session.idle` is not its own
  event (its parent is still working), and a permission the auto-allow
  countdown armed is not an ask (the app is already answering it). Without them
  every turn rings and a self-answered card says "Needs you".
- `session.idle` hands its `(stopped, elapsed)` to both surfaces from one read
  (`note_turn_duration`), so the transcript's "done in …" line and the alert
  cannot disagree.

## Worktrees

A chat can run in a worktree of its repository; `warpui-kit-worktree` owns
every rule (create, list, remove, prune, attach, branch naming) and this app
never runs git itself. A worktree in `ui.json` is an ordinary workspace entry,
so the settings contract did not change.

## The patch folds

A tool call's diff and a permission's diff both draw through
`render_diff_with_scroll`, never the in-flow `render_diff`. The scrolling
entry owns the vertical viewport and the horizontal offsets; the plain one has
no viewport, so a fold drawn with it silently loses the pinned bar and lets a
wheel step be read as transcript scrolling.

- The handles live in `diff_scrolls`, keyed like `expanded`, because the
  scrolling entry's handles must outlive a frame or the offsets reset. A fold
  that closes drops its entry, so it reopens at the top.
- The kit does not size the scrolling body; `fold_diff_body` gives it a bounded
  band inside the family's `fold_body`, which is also what keeps a long patch
  from growing its transcript row without limit.
- `tests/diff_fold_probe.rs` asserts the mounted scroller, so a drift back to
  `render_diff` fails in a drawn window. `plans/diff-view.md` phase 6 and the
  kit's `diff_consumers_probe` name the same contract from the other side.

## Tests

`cargo test -p warp-agent` runs the probes; the capture hooks are
`WARP_AGENT_PAGE`, `WARP_AGENT_SHORTCUTS=1` and `WARP_AGENT_FLOW=1`.

The shared build cache and the `.cargo/config.toml` kit override are in
[`local-setup.md`](../warp-suite/docs/agents/local-setup.md).

## The title bar

One drag region, as in every sibling app: the bar carries
`WindowControlArea::Drag` as a whole, and every control on it occludes that
hitbox and stops the press. A control added to the bar without `.occlude()`
opens a dead zone where the window will not move on Windows and where the
press starts a move on Linux — the defect `tests/titlebar_probe.rs` pins.

- Windows answers the press through the bar's `HTCAPTION` hitbox, so
  `start_window_move` is a no-op there. Linux has no such hit test: a left
  press arms `titlebar_should_move`, and the first motion with the button
  still down starts the move, so a plain click never drags.
- The search is the sidebar's **filter**, drawn on the bar over the list it
  narrows: one field, one behaviour, `Ctrl K`. It is hidden with its list and
  keeps its slot, so the field stays centred when it comes back. The family's
  flex rule pays for that — two flexible columns either side of a fixed-width
  field, never padding on one side alone, or the field drifts off centre.

## Platform notes

- The packaged Windows exe uses `windows_subsystem = "windows"`; debug builds
  keep the console.
- Managed `serve`/`dsh` children are spawned from transient blocking workers,
  so Linux `PR_SET_PDEATHSIG` must not be used: it fires when the *parent
  thread* exits and killed every child ~20 s after launch. The app owns the
  child through `kill_on_drop`/`StopServer`, and `oc::reap_stale_children()`
  sweeps managed shapes orphaned by a SIGKILL on startup. **If you add a
  long-lived child, give it the same cleanup and add its argv shape to that
  sweep.**
- Composer key overrides are bound inside the bootstrap with `Some("Input")`
  and `Some("Composer > Input")` contexts. Do not make them global.

## Do not

- Swap the official crates.io `gpui`/`gpui_platform`/`gpui-kit` pins for a
  fork or remap; keep them in step with the suite's pins.
- Move network work onto the UI thread or make the store block on a request.
- Change the door contract without Warp Station in the same commit.
- Add a second markdown renderer or diff renderer; the kit owns both.
- Add a per-app build script or installer; the warp-installer engine and its shared
  installer template own those.
