# Spec: Agent IPC — V1

Status: proposed
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

Move the warp-agent door out of the GPUI process and make the CLI-owned runtime
its single server. The endpoint stays where every client already looks
(`~/.warp/agent/ipc.port` + `ipc.token`), but its semantics become those of a
headless platform: durable prompt runs, GUI-required UI commands, an explicit
GUI attachment channel, live subscriptions and a versioned contract shared by
Warp Agent GUI, Warp Station and warp-flow.

The target users are the sibling applications and scripts that need to talk to
agent work without opening a window. Success is a protocol-4 client that can
discover, start and drive the headless runtime, follow durable runs and get a
clear named error for the two UI-only verbs.

## Current Behavior

- `src/ipc.rs` runs inside the GUI's net thread and relays `IpcCommand` to the
  GPUI `Store`. Protocol 3 has `ping`, `open-workspace`, `new-chat`,
  `run-prompt`, `cancel`, `models`, `status`, `harness`, `subscribe` and
  `unsubscribe` (`warpui-kit-platform::door::cmd`).
- `run-prompt` blocks until the turn idles and mints a per-process numeric run
  id (`>= 2^32`). A connection maps its own request ids to those run ids;
  reconnecting loses the mapping. `cancel` and subscriptions use that mapping.
- `open-workspace`/`new-chat` set focus/UI state and create tiles; neither has
  a defined meaning when no GUI is attached.
- Endpoint files are written by the GUI; a second GUI launch forwards folders
  to the running door and exits. Shared framing/auth/endpoint constants live in
  `warpui-kit-platform::door` with `PROTOCOL = 3`.

## New Behavior

### Transport and ownership

- The CLI host binds a loopback TCP listener, generates a fresh token for each
  host start, and publishes `ipc.token` then `ipc.port` under
  `~/.warp/agent`, both private (`0600` on Unix; owner-only where supported).
  The endpoint is the one source for clients; no other path or port is added.
- Framing is the suite door's existing NDJSON contract: one `{"auth": token}`
  line, a welcome answer, then requests `{"id","cmd",...}` with answers
  `{"id","ok",...}` and unsolicited push frames. `MAX_LINE` stays 8 MiB; an
  oversized line drops the connection. `id`/`ok` are reserved framing fields.
- **Protocol 4.** `ping` answers `{"version": 4, "app": "warp-agent"}` and
  clients require exactly 4 for this contract. The shared constant and command
  names live in `warpui-kit-platform::door`. Mixed old-GUI (v3) and new-CLI
  operation is unsupported; a v3 owner is never silently used or replaced.
- Only the CLI host owns the endpoint. The GUI has no listener, and no second
  runtime may start while the endpoint has a live owner. Start-up admission
  and stale-file handling are owned by the CLI (see
  [`SPEC-agent-cli.md`](SPEC-agent-cli.md)); the door server unplugs only the
  files whose contents still name its own port/token.
- The token is the only gate (ADR-0007): any holder of the private token may
  call every command. Never log the token, prompt text or transcript contents.

### Command contract

All existing commands keep their names. Field names below are the protocol-4
contract; existing payload fields not mentioned stay as they are in protocol 3.

| Command | Protocol-4 behavior |
|---|---|
| `ping` | Answers `{version: 4, app: "warp-agent"}`. Used by clients and the start helper to verify a live, current host. |
| `status` | Extends the existing payload (`workspaces`, `harnesses`) with `gui_attached` and runtime-owned run summary; existing fields/shapes are preserved. Status pushes remain. Must work with no GUI. |
| `models` | Same request/answer as today, including `refresh`; starts a harness when its catalog is needed. No GUI required. |
| `run-prompt` | Submits a **runtime-owned durable prompt turn**; answers immediately (not at turn idle) with `{run: "<opaque-id>", state: "queued"|"running"}`. Accepts optional `idempotency` key, optional `session` (a follow-up in a runtime-owned or unmanaged session; an external session is refused with `invalid:`), and existing `workspace`, `prompt`, `harness`, `model`, `variant`, `background` fields. A duplicate key returns the existing run and never starts a second turn. A run may finish before a later client queries it. |
| `run` | `{run: "<id>"}` → the durable run snapshot (see below). Works after reconnect/restart. |
| `runs` | Lists recent durable runs newest-first with an optional `limit`; returns summaries, not prompts/transcripts. |
| `cancel` | `{run: "<durable-id>"}` → cancels the run (idempotent). Works headless and across connections; a persisted cancel intent wins over recovery. |
| `subscribe` / `unsubscribe` | Existing subscription id and ack semantics, with optional `harness`/`session`/`run` filters. Besides existing `harness-event`/`status` pushes, a run subscription receives run progress/state frames carrying the durable `run` id. Overflow/shutdown are explicit (`subscribe-overflow`, `subscribe-closed`). |
| `harness` | Same method namespace as protocol 3. `create` records an **external** session; `fork` inherits the parent's ownership. Turns sent with `harness send_prompt` are client-owned, even in a runtime-owned session, and are never auto-continued. `sessions`/`session` metadata may include ownership but existing fields stay. |
| `open-workspace` | Requires an attached GUI. Without one answers `gui-required: no Warp Agent window is attached`. With one, the CLI proxies the command to the GUI and returns the GUI's result/error at the normal answer timeout. |
| `new-chat` | Same GUI requirement and proxying as `open-workspace`; request fields (`workspace`, `prefill`, `auto_send`, model/variant/harness) stay. |
| `settings` | Returns the current `AppSettings` snapshot (`{settings: <object>}`) from the runtime; used by the GUI instead of direct settings-file access. |
| `settings-set` | Accepts a full `AppSettings` object, validates it, applies it live (including auto-allow/model defaults), and writes `settings.json` atomically. Invalid input answers `invalid: ...` and changes nothing. Only the runtime writes settings. |
| `gui-attach` | Marks the calling connection as the one GUI control connection; exclusive while live. A second live attach answers `gui-already-attached` and the CLI sends a `focus` push to the existing GUI so the second window can exit. Closing the connection detaches. |
| `gui-reply` | GUI's reply to a forwarded UI command (`gui-call` push); correlates by the forwarded request id. The CLI acks the reply frame and answers the original caller. |
| `shutdown` | Requests a graceful host stop (same path as CLI `stop`): stop accepting work, persist recoverable runs, stop children, unpublish, exit. Used only by CLI lifecycle commands. |

### Durable run frames

`run-prompt` submission and completion are separate in protocol 4:

```json
{"id": 7, "cmd": "run-prompt", "workspace": "/repo", "prompt": "…", "idempotency": "client-key"}
{"id": 7, "ok": true, "run": "run_01J…", "state": "queued"}
```

A run subscription receives pushes with the durable id (for example
`{"event":"run-state","run":"run_01J…","state":"completed","result":"…"}` and
progress frames whose `run` is the same id). A client that missed frames
reconnects, re-subscribes and calls `run` to obtain the current snapshot; a
terminal result is never lost when a connection drops. Run snapshots include
at least `run`, `state`, `workspace`, `harness`, `model`, `variant`, `session`,
`background`, `created_at`, `updated_at`, `result`, `error`, and recovery/
attempt metadata. They do not include the stored prompt or transcript.

### GUI attachment and UI-only command proxying

- A GUI process opens a normal authenticated door connection and sends
  `gui-attach`. That connection stays open for its lifetime and receives
  runtime events it subscribes to plus control pushes (`gui-call` for
  `open-workspace`/`new-chat`, and `focus` when a second GUI tries to attach).
- The CLI keeps at most one live GUI attachment. When the connection closes or
  the GUI dies, the attachment is cleared and subsequent UI-only commands
  answer `gui-required: ...`.
- For a UI-only request, the CLI holds the caller's answer while it sends a
  `gui-call` push containing a correlation id and the original command/params.
  The GUI performs the UI action and returns a `gui-reply` carrying that
  correlation id and the result/error. If the GUI disconnects before replying,
  the original caller receives `gui-disconnected: the Warp Agent window closed
  before answering`. GUI replies and forwards are bounded by the normal answer
  timeout; a disconnect is not treated as success.
- UI-only forwarding requires an authenticated GUI attachment; the token
  remains the only authentication gate, and a missing GUI is a named capability
  error, not an auth failure.
- The door never launches the GUI itself. Warp Station or a user may launch the
  GUI for a UI action; the GUI then attaches and the retry/command can succeed.

### Error and event vocabulary

- Preserve the existing harness error prefixes: `unknown:`, `disabled:`,
  `unavailable:`, `unsupported:`. Preserve existing success/error shapes.
- Add stable prefixes `gui-required:` and `gui-disconnected:` for the UI
  capability errors described above. Other new protocol-4 failures use
  `invalid:` for malformed/unsupported request values and `not-found:` for an
  unknown run/session id where appropriate. Do not return prompts/transcripts
  in error strings.
- Every request is answered once unless the connection closes; pushes are
  never counted as answers. Subscriptions are per connection and end with it.
- On a graceful host shutdown, attached subscribers receive the existing
  `subscribe-closed` frame with a shutdown reason before the connection closes,
  so a GUI can distinguish an intentional stop from an unexpected loss.
- The run-id rules and recovery ownership are owned by
  [`SPEC-turn-recovery.md`](SPEC-turn-recovery.md); the transport never mints a
  second id or rewrites durable ids per connection.

### Shared contract changes

- `warpui-kit-platform::door`: protocol 4 constant, command constants for the
  new shared verbs used by clients (`run`, `runs`; plus runtime commands where
  they are shared with the GUI/CLI), and tests for request/answer framing
  unchanged.
- `warpui-kit-platform` client helper: resolve the companion `warp-agent-cli`
  from the directory of the registered `warp-agent` executable (verified
  executable, never PATH or arbitrary-neighbour fallback), spawn it detached
  without a console, and wait for an authenticated `ping` with version 4. The
  CLI is not a second suite app. Passive `connect` must stay separate so
  watchers/settings probes do not start a daemon accidentally.
- Suite cross-app contract documentation names the CLI as the door owner,
  protocol 4, who owns sessions/runs, and the UI-only command errors.
- Both sibling apps and the Warp Agent GUI require protocol 4 and reject a v3
  owner with a clear "restart/update Warp Agent" message; they never fall back
  to the old GUI door.

## Commands

```sh
# warp-suite (no --locked: linked app checkouts extend its lockfile)
cargo test -p warpui-kit-platform
cargo clippy --all-targets -p warpui-kit-platform -- -D warnings

# warp-agent
cargo test --locked -p warp-agent-core
cargo test --locked -p warp-agent --test door_probe
cargo test --locked -p warp-agent
cargo clippy --locked --all-targets -p warp-agent-core -p warp-agent -- -D warnings
cargo fmt --all --check
```

The core door probe uses raw loopback sockets, a real runtime fake harness and
an attached fake GUI; it never opens a real window.

## Project Structure

```text
crates/warp-agent-core/src/
  door.rs              TCP accept, auth, NDJSON framing, subscriptions, GUI attach
  protocol.rs          agent-only command/run/frame types
  runtime/             used by the door; no GPUI
crates/warp-agent-core/tests/
  door_wire.rs         auth/framing/protocol/error probes
  door_gui.rs          GUI attach/proxy/timeouts
warp-suite/kits/warpui-kit-platform/src/
  door.rs              shared protocol/version/command constants
  agent.rs (new)       companion CLI resolution/start/ping helper (see agent-cli spec)
```

## Code Style

- Request parsing validates required fields and types before touching runtime
  state; every rejection is a single `ok:false` answer with a stable prefix.
- Command handlers are small and delegate to the runtime; no UI/GPUI types or
  blocking waits on the connection's reader task. Each connection owns its
  socket/reader, matching the existing cancel-safety discipline.
- Never accept a second live owner of the endpoint or a run-id alias between
  connections. Durable run ids are opaque strings everywhere.
- Tests speak the published wire through sockets, not internal function calls,
  for protocol behavior.

## Testing Strategy

- **Wire/auth:** unauthenticated/wrong-token rejection, welcome, request frame
  validation, reserved `id`/`ok`, oversized line, malformed JSON, blank/unknown
  command, protocol ping version 4; reject/upgrade message for a fake v3 door.
- **Headless commands:** `ping`, `status`, `models`, `harness`, `run-prompt`,
  `run`, `runs`, `cancel`, `subscribe`/`unsubscribe` work with no GUI.
- **Durable run semantics:** immediate submit answer; idempotency key dedupes;
  completion delivered by push and query; reconnect/re-subscribe retrieves the
  same run/result; cancel wins over recovery; old per-connection aliasing is
  gone.
- **GUI commands:** no GUI → `gui-required:`; attached fake GUI → proxied
  `open-workspace`/`new-chat` answer; GUI disconnect/mid-call → named error;
  second attach gets `gui-already-attached` and existing GUI gets `focus`;
  events/pushes don't corrupt in-flight reads.
- **Settings:** get/set round trip through runtime, validation failure changes
  nothing, auto-allow change applies live without a GUI.
- **Contract tests:** shared kit protocol/constants and client helper tests;
  both sibling apps reject v3 and use protocol 4 in their probes.

## Boundaries

- **Always:** authenticate before any command; write endpoint files private and
  token-first; keep endpoint contents/ownership accurate on shutdown; update
  the shared contract, clients and docs together; use durable run ids in v4;
  test both GUI-absent and GUI-attached paths.
- **Ask first:** changing the endpoint path/port scheme, adding client scopes
  beyond the token, adding/unpublished protocol commands, changing protocol
  version past 4, or making a UI command work without a GUI.
- **Never:** let the GUI own the door; silently fall back to a v3 host; treat a
  dropped connection as a successful answer; log tokens/prompts/transcripts;
  rewrite durable run ids per connection; auto-continue a client-owned harness
  session; let an unauthenticated request reach the runtime.

## Success Criteria

- The CLI serves protocol 4 at the existing endpoint with the full command
  table above; all listed commands work headless and endpoint ownership is
  exclusive.
- `run-prompt` is durable and async, `run`/`runs`/`cancel`/subscriptions use
  stable run ids, and a reconnecting client can retrieve completed or active
  runs without duplicate turns.
- Without a GUI, `open-workspace`/`new-chat` return `gui-required:`; with an
  attached GUI they are executed by the GUI and proxied correctly; GUI loss
  yields `gui-disconnected:`.
- Malformed, unauthenticated and v3-host cases fail predictably; no command
  leaks prompts/transcripts into logs or status/runs payloads.
- Shared kit contract, both sibling clients and the GUI all speak protocol 4
  and reject v3; their probes pass.

## Out of Scope

- warp-flow's own protocol/consumer door (its `PROTOCOL = 1` is unrelated and
  unchanged).
- Transport changes (HTTP, WebSockets, TLS, remote binding).
- Per-client authorization or user identities beyond the existing token.
- Compatibility with a concurrently running old GUI door.
- GUI rendering and the UI-action implementations themselves (see
  [`SPEC-agent-app.md`](SPEC-agent-app.md)).

## Open Questions

None blocking. Exact push-field placement for run progress can be settled in
the first protocol-4 implementation task as long as the documented invariants
and stable ids hold.
