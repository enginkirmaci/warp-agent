# warp-agent — agent instructions

Read [`../warp-suite/AGENTS.md`](../warp-suite/AGENTS.md) first. This file adds
only the app-specific facts. The user-facing description is in
[`README.md`](README.md); the CLI reference is [`docs/cli.md`](docs/cli.md) and
the architecture decision is
[`docs/adr/0015-the-cli-owns-the-runtime.md`](docs/adr/0015-the-cli-owns-the-runtime.md).

## Shape

The package builds two binaries. `warp-agent` is the GPUI desktop app: a library
(`warp_agent`) plus a thin `src/main.rs` that carries the Windows console
attribute and calls `warp_agent::run()`. `warp-agent-cli` is the console
companion: `src/bin/warp-agent-cli.rs` plus its `actions.rs`/`read.rs` modules;
it imports only `warp_agent_core` and the suite platform crates, never this
library or GPUI, and never launches the GUI. Keep `default-run = "warp-agent"`
and `gui_bin = "warp-agent"` in `app.toml`.

`crates/warp-agent-core` is the UI-free runtime: paths, logging, settings and
model cache, harness adapters (`harness/`, `oc.rs`), the runtime
service and durable state/recovery, the protocol-4 door server and blocking
client, host lifecycle (`host.rs`), doctor (`doctor.rs`) and query payload
mapping (`query.rs`). The GUI is a client: `src/startup.rs` resolves and
attaches to the headless host, `src/client.rs` is the protocol-4 adapter,
`src/flow_runtime.rs` runs the Flow door client on its own worker, and
`src/store/**` is presentation/view state over runtime events and snapshots.

The runtime is the single writer of `~/.warp/agent/settings.json`,
`cache/models.json`, `runtime.json`, `runs/` and the door endpoint; the GUI
writes only `ui.json` and `prompt_history.jsonl` under `~/.warp/agent`.
`~/.warp/logs` is the suite's shared log directory and the General workspace
lives at `~/.warp/agent/general`. Current-schema versioned documents are the
only supported format: an unversioned, older-schema, non-object or newer
document is left untouched, read as defaults and named as unsupported, with no
importer. `runs/<run-id>.json` is the single durable source for runs: the run
index and idempotency map are derived from the run files on load and never
written to `runtime.json` (legacy `runs`/`idempotency` keys there are ignored
and dropped on host start or the next state save). Run files are compact JSON with base64
attachments; an accepted active run drops attachments but keeps the prompt
text for transcript observation, a terminal run drops the prompt body
(`prompt_stripped` trusts the submit-time fingerprint), and terminal runs are
pruned after 30 days or 500 records on host start. `ui.json` carries no prompt
history: the composer's ↑ history is the append-only, bounded
`prompt_history.jsonl` (100 entries, 8192 chars each, 131072 total); legacy
`prompt_history` and `deleted_sessions` keys are removed on load; drafts for
sessions no longer referenced by any workspace and `harness_by_session` rows
for unreferenced sessions are pruned. **Pinned sessions are exempt from every
pruning rule**: `pins` keys are part of the load-time reference set (never
dropped by draft/harness pruning), and run-record retention only ever selects
orphaned terminal runs whose session is no longer in the runtime session index,
so a live/pinned session's runs stay indefinitely. The session index itself has
no retention rule; only an explicit delete removes a session (and clears its
pin).

## Startup order

1. `logging::initialize()`; keep the guard. Then
   `services::install_panic_hook()`.
2. `startup::launch_folders` and `startup::prepare`: resolve the companion
   `warp-agent-cli` beside the registered `warp-agent` (shared
   `warpui_kit_platform::agent` helper, no PATH fallback), ensure the headless
   host, and attach as the one GUI (`gui-attach`) over protocol 4. A second GUI
   gets `gui-already-attached` (the host sends `focus` to the attached GUI),
   forwards its launch folders as `open-workspace`, and exits without a window. A
   missing companion, spawn failure, old/unknown owner, auth refusal or timeout
   shows the named startup error view and exits; there is no embedded fallback.
3. Inside `application().run`: spawn the GUI-owned Flow worker and start
   `Store::new_runtime` over the attached client; run `bootstrap::init`, bind
   the composer/Flow keys, open launch folders, pump client events and Flow
   events on separate lanes, run the 1 Hz tick, start font-scale tracking, open
   the window, and on quit/window-close call `Store::shutdown` (local client and
   Flow worker only) and quit. Never send door `shutdown` from the GUI.

## Headless host and CLI

`serve` is the only command that initializes shared logging and owns a runtime.
It takes the OS lock `~/.warp/agent/instance.lock`, treats a live protocol-4
endpoint as idempotent success, refuses an old/unknown owner without stealing or
killing it, adopts/reaps/recover runtime state before publishing, and runs a
final port-aware admission before writing `ipc.token`/`ipc.port`. Fatal host
errors and panics are written at error level to the shared daily log
(`~/.warp/logs/warpagent-.log.<date>`, kept for 30 days). It installs signal
watchers before recovery and cleans up on a signal during startup.
`start` is a detached `serve` launcher with the short-lived `start.lock`
single-flight; `stop` is passive and never kills an old owner; `doctor` is
standalone/read-only and creates no file or log. Help, version and usage errors
answer before touching paths and create no files. Tests set
`WARP_AGENT_DISABLE_REAP=1` on spawned hosts so the machine-wide orphan sweep
never touches the developer machine (adoption still runs).
`warp_agent_core::client::DoorClient` is the shared blocking protocol-4 client
used by the CLI and headless commands.

`warpui_kit_platform::agent` is the shared companion resolver/ensure helper:
`companion_path` only accepts an executable `warp-agent-cli[.exe]` beside the
verified registered `warp-agent`; `probe` is passive; `ensure_started` blocks
single-flight, spawns `serve` detached with null stdio (no console on Windows),
re-reads endpoint files and waits for an authenticated protocol-4 ping. It never
launches the GUI. Call the blocking ensure off a UI thread.

## The protocol-4 door (CLI-owned)

The wire contract's shared constants live in `warpui_kit_platform::door`
(`PROTOCOL = 4`); the server is `warp_agent_core::door` and the headless client
is `warp_agent_core::client`. Endpoints stay
`~/.warp/agent/ipc.{port,token}`: one token line, then `{"id", "cmd", ...}`
requests/answers and unsolicited pushes.

- Commands: `ping`, `status`, `models`, `run-prompt`, `run`, `runs`, `cancel`,
  `harness`, `subscribe`/`unsubscribe`, `settings`/`settings-set`, `asks`,
  `shutdown`, `gui-attach`, `gui-reply`, and GUI-only
  `open-workspace`/`new-chat`/`open-session`.
- `run-prompt` answers immediately with a durable `{run, state}`; client
  idempotency keys dedupe before any prompt is sent. `run`/`runs`/`cancel` and
  run subscriptions use the durable id; snapshots never include prompts or
  transcripts. A prompt into an external session is refused with `invalid:`.
- Runtime MCP switch: `harness mcp_set` (`params`: `harness`, optional
  `directory`/`workspace`/`session` resolved by `command_directory`, required
  boolean `enabled`) turns a workspace's configured runtime MCP servers off or
  back on as one batch in `RuntimeService::set_mcp_enabled`. It reuses
  `mcp_servers`/`disconnect_mcp`/`connect_mcp` (`enabled: false` disconnects
  non-disabled servers and rolls back its own changes on failure;
  `enabled: true` reconnects what that took down and leaves a server the person
  switched off alone; without such a record, which lives as long as the host,
  it reconnects every disabled one) and answers `{ok, servers, changed}`. The
  GUI's MCP toggles use it too. It touches no config file and never calls
  `settings-set`. Adapters without runtime MCP management fail with
  `unsupported:`. For App-scoped multi-location `opencode-v2`,
  `Harness::set_mcp_location` scopes `mcp_servers`/`connect_mcp`/
  `disconnect_mcp` to `location[directory]` on the shared service so one
  workspace's toggle does not sever another workspace's servers.
- Ownership: `harness create` records an **external** session by default; the
  GUI's draft slash/catalog path passes `"ownership": "runtime"`. `fork`
  inherits the parent's ownership; `harness send_prompt` turns are client-owned.
  External/unmanaged sessions are persisted but never adopted, auto-continued
  or auto-deleted; an explicit runtime-owned prompt into an unmanaged session
  records it as runtime-owned.
- GUI control: `gui-attach` is exclusive per live connection; a second attach
  gets `gui-already-attached` and the live GUI gets a `focus` push.
  `gui-call`/`gui-reply` proxy `open-workspace`/`new-chat`/`open-session` with
  bounded waits; without a GUI they answer `gui-required:`, and a mid-call
  disconnect answers `gui-disconnected:`. `open-session` (required `session`;
  an unknown or hidden one is `not-found:`) reveals an existing session as a
  focused live tile in the GUI without changing its runtime ownership or
  adopting it. A runtime-owned one opens as an ordinary chat. Otherwise: a revealed external (Flow)
  session stays out of the sidebar and `ui.json` `open_sessions` restore while
  its live harness events reach the open tile, and the tile is passive (no GUI
  auto-retry, queue drain or turn-finished alert, and no composer) until it is
  closed. Closing the GUI connection
  detaches it and never stops the runtime.
- Pending asks: `asks` (and `status.asks`, refreshed by status pushes) expose
  pending permissions/questions plus the runtime auto-allow policy; `ask`
  pushes carry `asked`/`updated`/`resolved`/`reply-failed`. Replies stay in the
  harness namespace (`reply_permission`/`reply_form`). The runtime arms and
  ticks auto-allow and never auto-answers questions; the GUI only renders and
  sends manual replies.
- Hidden background sessions stay out of `status`, `chat list`, `harness
  sessions`/`session` and all raw harness content, except the four ask lifecycle
  events (`permission-asked`/`permission-replied`/`question-asked`/
  `question-resolved`) and the ask reply/introspection methods (`permissions`,
  `forms`, `reply_permission`, `reply_form`); every other hidden-session call
  returns `not-found: session ...`.
- A line over `MAX_LINE` drops the connection, so neither side writes one: see
  `bounded_answer`/`write_pump` in `door.rs` and `oversize_request` in
  `client.rs`. Composer attachments are checked against it when attached.
- The reader owns its socket cancel-safely on its own task; never poll a
  `read_line` future that may be dropped. A dropped client connection must not
  cancel a durable mutation.
- **Changing a command, field, endpoint file or error prefix is a cross-app
  contract change: update `warp-suite/README.md`, the shared kit constants and
  Warp Station/warp-flow/GUI in the same landing window.**

## Ownership and recovery

Only runtime-owned prompt turns (door `run-prompt`, CLI `run`, GUI chat sends
through the runtime) auto-recover. Recovery is bounded and same-session: a
completed/active turn is never re-prompted, a waiting question stays waiting,
an idle turn gets a bounded continuation prompt, an unrecoverable turn is
explicitly `interrupted`/`failed`, and cancel wins. Clean `stop` preserves
recoverable runtime-owned runs for the next start; explicit `cancel` stays
cancelled. Verified surviving managed children are adopted before the exact-shape
reaper runs. Auto-allow follows current settings headlessly; questions are never
auto-answered; exactly-once tool side effects are not promised. Flow's harness
sessions and workflow gates are external to all of this. An active run is never
interrupted or settled for silence alone (matching the pre-split GUI behavior):
quiet tools and slow model turns run undisturbed. A live probe reconciles an
active run only on positive evidence — two consecutive matching `Completed`
transcript observations settle it with that result, two consecutive
`MissingSession` observations settle it `interrupted`, and observed asks are
reconciled into `state.asks`. Terminal transcript proof matches the prompt text
or, when the server rewrote it (an expanded slash command), the newest user
message created at or after the run's submit time; finished tool parts on the
final message are completed steps, only pending/running tools block proof.
Runs settled by an explicit cancel whose abort could not be confirmed (never by
silence) quarantine their session in memory against `SessionBusy` follow-ups
until real stop evidence: SSE `Idle`/`SessionDeleted`, a probe-confirmed
`Completed`/`IdleWithPrompt`, the harness instance stopping or exiting, or a
successful direct interrupt. The quarantine is written in the same transaction
as the failed-cancel settlement; accepted aborts never quarantine, and
quarantined rows are skipped by running-row healing. An explicit repeated
`cancel` retries a failed abort instead of waiting out the fallback bound.
Direct `harness interrupt` never cold-starts a stopped instance and clears the
session's running row/quarantine on success. Door `cancel` requests log their
`connection_id` and `client_kind` (`attached-gui` vs `non-gui-door-client`) so
external cancel sources are identifiable in logs.
Interrupts never hold `journal_gate` across HTTP, timed-out interrupt/release
blocking closures check a validity flag after acquiring the adapter lock and
never fire late `/abort` calls, `Busy`/`Retry` events do not spawn parallel
cancel workers once `interrupt_issued` is set, and `IdleWithPrompt` alone does
not confirm a turn stopped for cancel. Live probes keep running while `Waiting`
(so server-side ask pulls still clear asks whose SSE resolution was lost) without
stopping or interrupting the run. A cancelled run settles within the bounded wait
from cancel start even when its `Idle` event never arrives; an interrupt the
adapter accepted settles at a short confirmation grace (2 s). A freshly spawned
child's stale busy status is not an active turn; a fresh opencode v1 child with a
recorded prompt and no unfinished tool or assistant error continues once
(questions pull answered) instead of being interrupted. A session `running` row
is cleared when its last referenced run settles (excluding `settling` runs), and
a stale row referenced only by terminal or settling runs is healed at recovery
and GUI attach; rows the harness reports busy without a run are left alone.

## The Flow surface

`src/flow.rs` is the client of warp-flow's own door; `src/flow_runtime.rs` runs
it on a GUI-owned OS thread/tokio runtime with its own event lane, independent
of the agent client. warp-flow owns the contract (see warp-suite's cross-app
contracts). `runs` is pull-only and polled every 3 s; the token is regenerated
every launch, so endpoint files are re-read on every attempt and an absent door
is a normal, named state — never a panic, never a blocked UI.
**Starting a run has no verb on purpose**: it stays warp-flow's action. Do not
add a start verb, a tile kind or a second board here (ADR-0012).

## Harnesses

`crates/warp-agent-core/src/oc.rs` owns the `opencode serve` children (one per
workspace); `harness/` holds the `Harness` trait, the registry and the adapters
(opencode v1 and opencode v2) that translate each wire format into the typed
`HarnessEvent`. The host owns every managed child and its reaper; the GUI never
spawns or reaps a harness child, and no store code parses a harness format.

- opencode v1 lock-held REST calls use bounded `*_within` deadlines (control
  10 s, reads 15 s), never the 60 s default or 600 s `compact` timeout. `compact`
  runs off-lock on the adapter runtime and reports through `CommandOutput`
  (epoch-guarded). `send_prompt` validates `choice.agent` inside its spawned
  task and keeps the requested agent if the catalog pull fails or times out.
- opencode v1 `/question` and `GET /permission` pulls are authoritative on `Ok`
  for that session: they reconcile `pending` and emit the typed `tx` ask/resolution
  events so a missed SSE ask or reply self-heals without duplicating cards. A
  `GET /permission` 404 latches pull off for that adapter instance and falls
  back to cache; other pull errors never wipe `pending`. Permission error/warn
  child lines are logged at WARN.
- opencode v1 `/event` has a 120 s header timeout and a 90 s byte-read idle timeout
  (server heartbeats keep quiet streams alive). opencode v1 waits on instance
  bootstrap before sending headers and closes SSE cleanly on instance reload:
  pre-attach header timeouts retry quietly on a fixed pause without touching
  `stream_down`/health/ladder counters or `session_status`, clean EOF reconnects
  without failure-ladder penalties, and `server.instance.disposed` / clean EOF
  are logged at info. `V1StreamState` clears on every
  attach so post-reconnect deltas never splice onto pre-drop text, and part/session
  removal prunes it. Turn POST (`/message`, `/command`) client timeouts log WARN
  and leave settlement to probes/SSE instead of failing a possibly-running turn;
  `interrupt` bumps `send_epochs` on every attempt and `run_command` guards
  errors by epoch.
- Only sending (a prompt, a command, the session created for one, a resumed run)
  or an explicit Start may run `opencode service start` (ADR-0017). Every other
  path attaches: `Harness::start_attached`, `StartIntent` in
  `runtime/service.rs`, `sends_a_prompt` in the adapter.
- A harness error without a session is a warning and settles no run; a dead
  server is reported by `Exited`/`Disconnected`.
- opencode v2 stream loss is not service death: the pump emits `Reconnecting`
  and only reports `Disconnected` (which fails the runs) once, after
  `RECONNECT_MAX_ATTEMPTS` failed attaches. After a reattach `catch_up` re-reads
  every session whose turn was live and replays its parts, asks and recorded
  end (the transcript's `idle` row with its `outcome`). Text with a hole is
  never continued from deltas: it stays silent until `session.text.ended`, then
  is read whole. `probe_active_turn` uses the same bounded reads and never
  discovers or starts a service.
- The transcript's "Working…" line is the turn's status, not a row. The typed
  path draws it from a step part; a raw-only adapter has no typed payload, so
  `session.status`/`session.idle` carry it. One text
  (`store::notes::STEP_NOTE`) and one `tile_note_once`, or the drawer and the
  remover disagree and the line stays forever.
- Streamed text travels as whole `PartSnapshot`s today; the instance pump
  (`coalesce_text`) keeps only the newest version of each block per 50 ms and
  never lets another event overtake one. The delta path below is the store's
  contract for an adapter that sends tails.
- A live part's first frame is the whole text; after that the tail travels as
  `message.part.delta` with the length the row must reach. The store appends
  and **refuses a delta whose length does not fit** (a transcript fetched
  mid-answer, a dropped frame), so the next full snapshot — a completed block,
  a 4 KiB keyframe, a reconnect — is what repairs the row. Never let a delta
  be the only form: it is lossy by construction.
- Composer slash commands and skills on OpenCode v1 and v2 go through tracked
  `run-prompt` (optional `command` / `skill` fields on `Prompt` and `RunPrompt`),
  never raw `harness run_command` — so the turn has a durable Run, Stop/cancel,
  queueing, model/agent/variant and attachments. Commands send
  `POST /session/{id}/command` on v1 and `{name, text}` to `/api/session/{id}/command`
  on v2. v1 skills ride `/session/{id}/command` by their catalog name (v1's
  `GET /command` merges skill templates into the command map). v2 skills must
  never go to `/command` (v2 keeps skills in a separate registry and returns
  404 `CommandNotFoundError`): they ride `POST /api/session/{id}/prompt` with
  `skills: [{id}]` and the user's argument text — skill **id**, not display
  `name` (`id != name` is common: id is the folder name, name is frontmatter).
  App-scope v2 `commands()`/`skills()` resolve `location[directory]` from the
  session's own `location.directory` (or the explicit directory), never the
  server's default folder. v1 `/compact` is app-owned `compact`; v2 `/compact`
  (without a custom server command) calls the harness `compact` endpoint
  (`POST /api/session/{id}/compact`), not `run_command`.
- All network/file/process work stays off the GPUI main thread: the CLI host
  runs its own tokio runtime and manages children, while the GUI's protocol-4
  client has its own OS thread. Never do file IO, HTTP or process work on the
  GPUI main thread.

## Runs and their tree

A subagent is a session with a parent, and one running set answers "is this
session's agent working" for chats and runs alike.

- The rows are derived, never accumulated: `sync_run_rows` rebuilds
  `running_agents` from the running set, the parent map (`subagent_by_session`),
  the listed children (`subagent_chats`) and the pending cards, so no path can
  leave a row disagreeing with the state. Change the state, then call it.
- The parent link is additive. A title-only update carries no `parentID`, and
  "the event did not mention a parent" is not "this session has no parent":
  pass `parent_known` and the mapping survives. Only an explicit no-parent row
  detaches a child.
- One tree, three readers: the flyout (`tile_agents`, re-based so a direct
  child reads depth 0), the title bar's panel (`panel_rows`), and the door's
  status. The chip and the OS title count **chats**, never runs.
- The runtime status snapshot carries each session's `parent`, `origin`,
  `created_ms` and `updated_ms` plus ownership. The GUI uses those rows as the
  authority for its workspace/chat lists, drops external and disabled-harness
  rows and files subagent rows under their parent instead of the sidebar.
- A subagent is never a sidebar chat, even when a list row forgot its parent:
  `origin: subagent` is enough.
- Every ask lands in the **root chat** of its lineage (the ask contract's
  `owner_session`); a subagent's own chat shows *Needs you* on its row but
  draws no card. Closing a chat re-parks its pending cards
  (`repark_pending_cards`), because a harness may offer no pull that could
  restore one.
- Stop routes through the harness interrupt; a chat stops through
  `session/cancel`.
- A successful direct `harness interrupt` clears the GUI's optimistic running
  state and turn start locally (an already-idle server emits no `session.idle`);
  authoritative `status` with `running=false` also clears a stale busy once the
  session's latest durable run is terminal, even if a lost `session.idle` left
  the turn start recorded.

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
  the unconditional 1 Hz `Store::tick` loop: each tick calls `tick_notices`
  (focus poll and toast TTL) and then `drain_runtime` (`src/lib.rs`,
  `src/store/permissions.rs`). There is no countdown-gated early return; the
  runtime owns auto-allow countdowns and the GUI only renders them.
- Two filters are load-bearing: a subagent's `session.idle` is not its own
  event (its parent is still working), and a permission the runtime's
  auto-allow countdown owns is not an ask (the runtime is already answering
  it). Without them every turn rings and a self-answered card says "Needs you".
- `session.idle` hands its `(stopped, elapsed)` to both surfaces from one read
  (`note_turn_duration`), so the transcript's "done in …" line and the alert
  cannot disagree.

## Worktrees

A chat can run in a worktree of its repository; `warpui-kit-worktree` owns
every rule (create, list, remove, prune, attach, branch naming) and this app
never runs git itself. The GUI's worktree worker creates the checkout off the
UI thread before a draft's first send, installs the folder as a workspace and
passes it to the runtime as the prompt's workspace; the runtime accepts the
folder and never runs git. A worktree in `ui.json` is an ordinary workspace
entry, so the settings contract did not change.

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
  `render_diff` fails in a drawn window. warp-suite's `plans/diff-view.md`
  phase 6 and the kit's `diff_consumers_probe` name the same contract from the
  other side.

## Tests

`cargo test --locked -p warp-agent` and `-p warp-agent-core` run the probes;
the capture hooks are `WARP_AGENT_PAGE`, `WARP_AGENT_SHORTCUTS=1` and
`WARP_AGENT_FLOW=1`. Probes use a scratch `HOME`, fake protocol-4 hosts/doors
and fake harnesses; none opens a real Warp Agent window, launches a real
harness or touches the developer's `~/.warp/agent`.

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

- The packaged Windows GUI exe uses `windows_subsystem = "windows"`; debug
  builds keep the console. `warp-agent-cli` is a console binary with no
  `windows_subsystem`, and the suite build stages both executables beside each
  other.
- Managed harness children are spawned by the host's blocking workers, so
  Linux `PR_SET_PDEATHSIG` must not be used: it fires when the *parent thread*
  exits and killed every child ~20 s after launch. The host owns a child through
  `kill_on_drop`/`StopServer`; `oc::reap_stale_children_except` sweeps managed
  shapes orphaned to init by a SIGKILL on startup, and
  `recovery::stop_recorded_children` stops the children the dead host recorded
  (exact identity, any parent: desktop sessions reparent orphans to
  `systemd --user`), both skipping identity-verified adopted
  children. **If you add a long-lived child, give it the same cleanup and add
  its argv shape to that sweep.**
- Composer key overrides are bound inside the bootstrap with `Some("Input")`
  and `Some("Composer > Input")` contexts. Do not make them global.

## Do not

- Swap the official crates.io `gpui`/`gpui_platform`/`gpui-kit` pins for a
  fork or remap; keep them in step with the suite's pins.
- Move network work onto the UI thread or make the store block on a request.
- Add an embedded/in-process runtime or a GUI-owned door, harness child,
  endpoint write or settings/cache/runtime write.
- Change the protocol-4 door contract, endpoint path or error prefixes without
  updating warp-suite's cross-app contract and Warp Station/warp-flow/GUI in
  the same landing window.
- Auto-continue or auto-delete an external/unmanaged session, auto-answer a
  question, or re-send an accepted prompt on reconnect/recovery.
- Add a second markdown renderer or diff renderer; the kit owns both.
- Add a per-app build script or installer; the warp-installer engine and its
  shared installer template own those.
