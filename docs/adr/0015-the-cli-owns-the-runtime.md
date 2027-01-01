# The CLI owns the runtime, the door speaks protocol 4, and the GUI attaches as a client

_Status: accepted; supersedes ADR-0014's host-ownership decision and records the
shipped architecture around it._

Warp Agent has one runtime owner: `warp-agent-cli`, a console binary built from
the `warp-agent` package that imports only the headless core and the suite
platform crates. It never imports or launches the GPUI application. The desktop
app is a client of that runtime, as are Warp Station and warp-flow; there is no
embedded/in-process fallback and no second door owner. Both binaries ship side
by side, with `default-run = "warp-agent"` and `gui_bin = "warp-agent"` keeping
launchers on the windowed executable.

Host admission is two independent facts. The OS file lock
`~/.warp/agent/instance.lock` ensures one host process, and a live protocol-4
door at the published endpoint is the observable owner. `serve` checks the live
endpoint first: current protocol 4 is idempotent success; an old v3 or unknown
owner is refused without being replaced, killed or probed through new files.
Only when no owner answers does it take the lock and re-probe before creating a
runtime. A concurrent `serve` that loses the lock waits for the owner to
publish protocol 4 instead of starting a second runtime. The endpoint is
re-probed after adoption/recovery and the door repeats admission immediately
before writing `ipc.token`/`ipc.port`; the callback receives the bound port, so
endpoint files naming that port are stale (this host owns the port) and are
replaced, while a live foreign/v3 owner on any other port is refused. A
concurrent `start` is a detached `serve` launcher serialized by the short-lived
`start.lock` flight; only its leader spawns `serve` with null stdio (and
`CREATE_NO_WINDOW` on Windows), so concurrent starts converge on one host.
`stop` sends `shutdown` to a live protocol-4 host only and never auto-starts or
kills an old/unknown owner. `doctor` is standalone, read-only and creates no
file or log. Only `serve` initializes the shared rolling log; help, version and
usage paths touch no path before answering.

## Protocol 4 and ownership

The endpoint stays `~/.warp/agent/ipc.{port,token}` with the suite's
token-authenticated loopback NDJSON framing and the shared constants in
`warpui-kit-platform::door` (`PROTOCOL = 4`). `run-prompt` is an immediate
durable submission: it answers `{run, state}` with a stable run id, dedupes
client idempotency keys before sending, and is followed through `run`, `runs`,
`cancel` and run subscriptions that survive reconnects. Run snapshots and lists
never carry prompts or transcripts. `status` carries workspaces, enabled
harnesses, `gui_attached`, a run summary and pending `asks` plus the
auto-allow policy; status pushes rebuild the same snapshot. `asks` and the
`ask` lifecycle pushes expose pending permissions/questions without transcript
content. `harness` keeps the existing app-level method namespace; `harness
create` records an external session by default, while the GUI's draft
slash/catalog path passes `"ownership": "runtime"`; `fork` inherits its
parent's ownership and `send_prompt` turns stay client-owned. `open-workspace`,
`new-chat` and `open-session` (debug session tile reveal, which never changes
ownership) are GUI-only: without an attached window they answer
`gui-required:`, and an attached GUI receives a correlated `gui-call` push and
answers with `gui-reply`; a mid-call disconnect answers `gui-disconnected:`.
`gui-attach` is exclusive per live connection, a second attach gets
`gui-already-attached` and the live GUI receives `focus`. `settings` and
`settings-set` route GUI edits through the runtime.

Sessions carry explicit ownership (`runtime`, `external`, `unmanaged`) and
prompt runs record their runtime owner. Only runtime-owned prompt turns
(door `run-prompt`, CLI `run`, GUI chat sends through the runtime) recover
after a host restart. Recovery is bounded and same-session: it settles or
reattaches observed work, restores waiting asks, sends at most one bounded
continuation prompt per restart/without progress, never re-sends an accepted or
completed prompt, never guesses an outcome, and lets a persisted cancel win.
Externally owned harness sessions and client-owned turns are preserved but
never auto-continued, auto-answered or auto-deleted; an explicit runtime-owned
prompt into an unmanaged session adopts it. Questions are never auto-answered,
Flow's workflow gates remain outside the runtime, and auto-allow follows the
current settings identically with or without a GUI. A clean `stop` preserves
active runtime-owned runs for the next start; an explicit `cancel` stays
cancelled. Verified surviving managed children are adopted before the
exact-shape stale-child reaper runs. Exactly-once tool side effects are not
promised.

## Settings, state and the GUI window

The runtime is the single writer of `settings.json`, `cache/models.json`,
`runtime.json`, `runs/<run-id>.json` and the door endpoint under
`~/.warp/agent`; it also owns the General workspace directory. The GUI writes
only `ui.json` (window/layout/presentation, pins, drafts and workspace
presentation) and its append-only prompt-history log
`prompt_history.jsonl`, and reads runtime state through the door. `runs/` is
the single source of truth for durable runs: `runtime.json` carries no derived
run index or idempotency map (those are rebuilt from the run files on load), and
terminal runs are pruned by age/count. Versioned JSON stays at the current
schema: unsupported, older, newer or non-object files are logged and left
untouched, never imported, and private runtime/auth files are written atomically
with private permissions; logs never contain tokens, prompts or transcripts.

On launch the GUI resolves `warp-agent-cli` through the shared
`warpui-kit-platform::agent` helper from the directory of the verified,
registered `warp-agent` executable (never `PATH`, `current_exe()` or an
arbitrary neighbour), ensures the host, and attaches with `gui-attach`.
A missing companion, spawn failure, old/unknown owner, auth refusal or timeout
is a named startup error view with no embedded fallback. A second launch is
refused an attachment, focuses the attached GUI and forwards its launch folders
as `open-workspace` before exiting without a window. Closing the window
detaches the GUI client and stops only its local Flow worker; it never sends
`shutdown`, so the runtime, its managed children and runtime-owned runs keep
working. If the connection drops unexpectedly while the window is open, the GUI
shows a disconnected state, ensures the host again within a bounded budget and
reconciles snapshots, subscriptions and durable run ids without re-sending
prompts or answers; an explicit host shutdown is treated as intentional and is
not immediately undone. Hidden background runs stay out of chat lists while
their results remain queryable and their asks (only) are exposed to clients.

Warp Station and warp-flow use the same companion resolver and passive/ensure
split: watchers and catalog reads probe passively, explicit actions ensure the
host, and background work never launches the GUI. Warp Station keeps its own
settings/UX and only launches the GUI for its explicit window actions; its
`open-workspace`/`new-chat` calls rely on the GUI attachment and surface
`gui-required:`/`gui-disconnected:`. warp-flow owns its harness sessions,
approval gates and retry policy; it prompts only through `harness`
`send_prompt` and never relies on runtime recovery for its sessions. Warp
Agent's Flow sheet remains an independent client of warp-flow's own protocol-1
door and is not a runtime feature.

Considered alternatives: keeping the runtime, harnesses and door inside the
GPUI process (a closed window would stop work and every sibling app would need
to launch a desktop UI); a separate daemon or OS login service (rejected for V1:
on-demand auto-start keeps installation and lifecycle simple, and no login
service is added); a new HTTP or WebSocket transport (the existing token-
authenticated loopback NDJSON door already carries the suite contract);
letting the GUI continue writing `settings.json`/caches (two writers would race
the headless host); and auto-continuing or auto-answering externally owned
harness sessions (would corrupt warp-flow's gates and ownership). The
file-lock plus protocol-4 admission and the shared companion helper are the
chosen mechanisms for single ownership and on-demand start.

Consequences: run artifacts are durable and queryable across host restarts and
client reconnects; a live old v3 GUI is a named refusal until it is closed or
updated, never a silent fallback; the GUI and sibling clients can be closed or
absent while runtime work continues; and any command, field, endpoint file or
error-prefix change is a cross-app contract change that updates the suite
contract, shared constants and all clients in the same landing window. The
`warp-agent-cli` help/version/usage paths and `doctor` remain file-free; tests
use scratch homes, fake harnesses and fake protocol-4 doors (no real harness,
window or developer `~/.warp/agent`), while CI builds and tests both binaries on
Linux and Windows and real-harness/host smoke checks are owner-assisted.
