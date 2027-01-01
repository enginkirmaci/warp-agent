# Spec: Agent IPC — V1

Status: accepted (implemented 2026-12-21)
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

The warp-agent door is served by the CLI-owned headless runtime, not by the
GPUI process. The endpoint stays where every client already looks
(`~/.warp/agent/ipc.port` + `ipc.token`), with protocol 4 and the semantics of a
headless platform: durable prompt runs, GUI-required UI commands, an explicit
GUI attachment channel, pending asks, live subscriptions and a versioned
contract shared by the Warp Agent GUI, Warp Station and warp-flow.

The target users are the sibling applications and scripts that need to talk to
agent work without opening a window. Success is a protocol-4 client that can
discover, start and drive the headless runtime, follow durable runs and get a
clear named error for the two UI-only verbs.

## Context

Protocol 4 replaced the old in-process GUI door. Mixed old-GUI (v3) and CLI
operation is unsupported: a v3/unknown owner is never silently used, replaced or
killed. `open-workspace` and `new-chat` now have a defined headless answer
(`gui-required:`), and the CLI host owns the endpoint, harnesses, settings,
model cache, durable state and the auto-allow policy.

## Accepted behavior

### Transport and ownership

- The CLI host binds a loopback TCP listener, generates a fresh token for each
  host start, and publishes `ipc.token` then `ipc.port` under
  `~/.warp/agent`, both private (`0600` on Unix; owner-only where supported).
  The endpoint is the one source for clients; no other path or port is added.
- Framing is the suite door's existing NDJSON contract: one `{"auth": token}`
  line, a welcome answer, then requests `{"id","cmd",...}` with answers
  `{"id","ok",...}` and unsolicited push frames. `MAX_LINE` stays 8 MiB; an
  oversized line drops the connection. Neither side writes one: both clients
  refuse an oversized request with `invalid:` before sending it, the door
  answers `unavailable:` in place of an oversized answer (a transcript first
  gives up its oldest attachments' data URLs and keeps their names), and an
  oversized push is not sent. `id`/`ok` are reserved framing fields.
- **Protocol 4.** `ping` answers `{"version": 4, "app": "warp-agent"}` and
  clients require exactly 4 for this contract. The shared constant and command
  names live in `warpui-kit-platform::door`. Mixed old-GUI (v3) and new-CLI
  operation is unsupported; a v3 owner is never silently used or replaced.
- Only the CLI host owns the endpoint. The GUI has no listener, and no second
  runtime may start while the endpoint has a live owner. Start-up admission
  (`instance.lock`, the `start.lock` flight, live-endpoint probes and stale-file
  handling) is owned by the CLI (see [`SPEC-agent-cli.md`](SPEC-agent-cli.md));
  the door server unplugs only the files whose contents still name its own
  port/token.
- The token is the only gate (ADR-0007): any holder of the private token may
  call every command. Never log the token, prompt text or transcript contents.

### Command contract

All existing commands keep their names. Field names below are the protocol-4
contract; existing payload fields not mentioned stay unchanged.
`run-prompt` is asynchronous and durable; all other commands keep their
ordinary request/answer shape.

| Command | Protocol-4 behavior |
|---|---|
| `ping` | Answers `{version: 4, app: "warp-agent"}`. Used by clients and the start helper to verify a live, current host. |
| `status` | Extends the existing payload (`workspaces`, `harnesses`) with `gui_attached`, `pid`, runtime-owned `runs`/`run_summary` counts, and `asks`. Each `workspaces[].sessions[]` row carries `id`, `title`, `harness`, `running`, `ownership`, `parent`, `origin` (`"subagent"` or null), `created_ms` and `updated_ms`. Hidden background sessions are omitted; clients decide how to present external, subagent and disabled-harness rows. Status pushes (`{"event":"status","data":{...}}`) refresh the same snapshot. Must work with no GUI. |
| `models` | Same request/answer as before: `{models, catalog, harnesses}` filtered to enabled harnesses and an optional requested `harness`. `refresh: true` re-reads that harness's backend (starting it when needed); it requires `harness` (`invalid: refresh requires a harness`). An omitted harness reads the host cache and may refresh the default harness once when the cache is empty. May start a harness and rewrite the host cache. No GUI required. |
| `run-prompt` | Submits a **runtime-owned durable prompt turn**; answers immediately (not at turn idle) with `{run: "<opaque-id>", state: "queued"|"running"}`. Accepts `prompt`, optional `idempotency` key, optional `session` (a follow-up in a runtime-owned or unmanaged session; an external session is refused with `invalid:`), optional `workspace` (a folder or `general`; without workspace/session the General workspace is used), optional `harness`, `model`, `variant`, `agent`, `background`, optional `attachments` (`[{filename, mime, data}]`, `data` base64; the whole request is bounded by the door's 8 MB frame), and optional slash-routing fields: `command` (`{"name": "<command>", "text": "<args>"}` or a command name string, with optional `command_text`) or `skill` (a skill **id** string, with optional `skill_text`). Specifying both `command` and `skill` answers `invalid:`. When `command` or `skill` is present `prompt` may be omitted or empty and is only the display label; adapters dispatch to the harness's command or skill mechanism (`POST /session/{id}/command` for OpenCode v1 commands and skills; `POST /api/session/{id}/command` for OpenCode v2 commands and `POST /api/session/{id}/prompt` with `skills: [{id}]` for OpenCode v2 skills). Omitting them keeps plain-message behavior. `prompt` may be empty without a command/skill only when at least one attachment is present; malformed attachments answer `invalid:`. A duplicate key returns the existing run and never starts a second turn. A run may finish before a later client queries it. |
| `run` | `{run: "<id>"}` → the durable run snapshot: `run`, `state`, `owner`, `harness`, `workspace`, `model`, `variant`, `session`, `background`, `created_at`, `updated_at`, `result`, `error`, `recovery_attempts`, `cancel_requested`, `accepted`, `sent`, `last_progress`. Never the stored prompt or transcript. Works after reconnect/restart. |
| `runs` | Lists recent durable runs newest-first with optional `limit` (default 20, `0` = all, non-negative integer); returns `{runs: [summaries]}`. Summaries omit prompt, transcript and result bodies. |
| `cancel` | `{run: "<durable-id>"}` → `{run, cancelled, state}`. Cancels the run (idempotent); `cancelled` reflects a persisted cancel intent or terminal `cancelled` state. Works headless and across connections; a persisted cancel intent wins over recovery. |
| `subscribe` / `unsubscribe` | Existing subscription id and ack semantics, with optional `harness`/`session`/`run` filters. Besides existing `harness-event`/`status`/`ask` pushes, a run subscription receives `run-state` frames (the snapshot plus `event`) and `run-progress` frames carrying the durable `run` id. Overflow/shutdown are explicit (`subscribe-overflow`, `subscribe-closed`). |
| `harness` | Same method namespace as before. A `transcript` answer's `messages[].message` and a live `harness-event` `type: "message"` frame carry one `info` object: `id`, `session`, `role`, `time.created`, optional `time.completed`, optional `providerID`, `modelID`, `variant`, `tokens`, `cost` and `error`. The effort tier (`variant`) travels with history so a chat reopened from its own transcript restores the tier it last ran on; absent fields are omitted, never empty strings, and no other field was removed or renamed.  `create` records an **external** session by default; the optional `"ownership": "runtime"` value (used by the GUI's draft slash/catalog path) records a runtime-owned session, and any other value is `invalid:`. `fork` inherits the parent's ownership. Turns sent with `harness send_prompt` are client-owned, even in a runtime-owned session, and are never auto-continued. `sessions`/`session` metadata includes `ownership`, `parent`, `origin`, `created_ms` and `updated_ms`. Hidden sessions are refused (`not-found: session ...`) except for the ask methods below. |
| `asks` | No parameters. Answers `{"asks": [<ask-record>...], "auto_allow": {<AutoAllowPolicy>}}` for the runtime's pending permissions/questions. See “Pending asks” below. |
| `settings` | Returns the current `AppSettings` snapshot (`{settings: <object>}`) from the runtime; used by the GUI instead of direct settings-file access. |
| `settings-set` | Accepts a full `AppSettings` object (either nested under `settings` or as the request object), validates it, applies it live (including auto-allow/model defaults), and writes `settings.json` atomically. Invalid input answers `invalid: ...` and changes nothing. Only the runtime writes settings. |
| `gui-attach` | Marks the calling connection as the one GUI control connection; exclusive while live. Success is `{"attached": true, "gui_attached": true}`. A second live attach answers `gui-already-attached: another Warp Agent window is attached` and the host sends a `focus` push to the existing GUI so the second window can exit. Closing the connection detaches; it does not stop the runtime. |
| `gui-reply` | GUI's reply to a forwarded UI command (`gui-call` push); carries the forwarded correlation id plus `result` or `error`. The CLI acks `{correlation, acknowledged: true}` and answers the original caller. Object results pass through; non-object results are wrapped as `{"result": <payload>}`. Unknown/duplicate correlations answer `not-found: gui call ...`. |
| `open-workspace` | Requires an attached GUI. Without one answers `gui-required: no Warp Agent window is attached`. With one, the CLI proxies the command to the GUI and returns the GUI's result/error at the normal answer timeout. |
| `new-chat` | Same GUI requirement and proxying as `open-workspace`; request fields (`workspace` folder or `general`, `prefill`, `auto_send`, model/variant/harness) stay. |
| `open-session` | Same GUI requirement and proxying. `session` is required, `harness`/`workspace`/`title` are optional hints. Opens an existing session as a focused live tile without changing its ownership; a session the host does not know or keeps hidden answers `not-found: session ...`. A runtime-owned session opens as the ordinary chat it is. An external one is watched: no sidebar row, no restore, no composer, and its asks can be answered. |
| `shutdown` | Requests a graceful host stop (same path as CLI `stop`): answer `{shutting_down: true}` then stop accepting work, persist recoverable runs, stop children, unpublish and exit. Used only by CLI lifecycle commands. |

### Durable run frames

`run-prompt` submission and completion are separate in protocol 4:

```json
{"id": 7, "cmd": "run-prompt", "workspace": "/repo", "prompt": "…", "idempotency": "client-key"}
{"id": 7, "ok": true, "run": "run_01J…", "state": "queued"}
```

A run subscription receives pushes with the durable id (for example
`{"event":"run-state","run":"run_01J…","state":"completed","result":"…"}` and
`{"event":"run-progress","run":"run_01J…", ...}`). A client that missed frames
reconnects, re-subscribes and calls `run` to obtain the current snapshot; a
terminal result is never lost when a connection drops. Run snapshots include at
least `run`, `state`, `owner`, `harness`, `workspace`, `model`, `variant`,
`session`, `background`, `created_at`, `updated_at`, `result`, `error`, and
recovery/attempt metadata. They do not include the stored prompt or transcript.
The run-id rules and recovery ownership are owned by
[`SPEC-turn-recovery.md`](SPEC-turn-recovery.md); the transport never mints a
second id or rewrites durable ids per connection.

### Session ownership and `harness create`

An ownership record (`ownership`: `runtime`, `external` or `unmanaged`) travels
with every session row. `harness create` defaults to `external`; the GUI's
draft slash-command and catalog path explicitly passes `"ownership":
"runtime"` so the runtime keeps that draft session promptable and visible to
`run-prompt`. A fork inherits its parent's ownership. A session discovered from
a backend without a record is `unmanaged`; an explicit runtime-owned prompt into
it records it as runtime-owned. A turn sent through `harness send_prompt` is
client-owned even when its session is runtime-owned. External/unmanaged
sessions are never auto-continued, auto-answered, auto-deleted or adopted by
recovery, and `run-prompt` refuses an external session with `invalid:`.

### Pending asks, auto-allow and hidden background sessions

The host exposes pending permissions/questions and runtime-owned auto-allow
state to protocol-4 clients without ever including prompt or transcript bodies:

- `asks` answers `{"asks": [<ask-record>...], "auto_allow": {<AutoAllowPolicy>}}`.
- `status` carries the same snapshot under `status.asks` (plus `status.runs`/
  `run_summary`), and status pushes refresh it. Each ask record has `id`, `kind`
  (`permission`/`question`), `harness`, optional `directory`, `session` (the
  asking session), optional `owner_session` (the root chat that displays the
  card), `request` (permission action/resources/message/diff or form
  title/fields), optional `auto_countdown` (seconds; runtime-owned auto-allow
  armed only while enabled) and `created_ms`.
- Ask lifecycle pushes use `event: "ask"` with `action`:
  `asked`/`updated` carry `ask: <ask-record>` (an updated countdown tick is an
  `updated`), `resolved` carries `resolution` (`id`, `kind`, `harness`,
  `directory`, `session`, `owner_session`, `outcome` including `permission`
  decision, `question` answer/summary or `withdrawn`, `resolved_by`
  `runtime`/`auto_allow`/`harness`, and `auto_answered`), and `reply-failed`
  carries `failure` (`ask`, `auto_attempt`, `error`; the ask remains pending and
  parked).
- Replies stay in the harness namespace: `reply_permission
  {harness,session,request,decision}` and `reply_form
  {harness,session,form,values}`. `session` is the asking session for a
  subagent ask even when the card is drawn in the root chat. The GUI never arms
  a countdown or auto-answers; the runtime ticks auto-allow and emits
  `updated`/`resolved` facts. Questions are never auto-answered, and Flow's
  workflow gates (its own approvals and questions) remain outside the policy.
  The harness permissions of Flow's external sessions are inside it. With
  auto-allow off they wait, and the GUI names the waiting session in a strip
  that opens it.
- A hidden background run's session stays hidden from `status`, `chat list`,
  `harness sessions` and `harness session`. Its raw harness-event pushes
  (`session-*`, `message-*`, `part-*`, `command-output`, errors, catalogs and
  other non-ask frames) are suppressed. The one allowed raw harness-event class
  is the ask lifecycle: `permission-asked`, `permission-replied`,
  `question-asked` and `question-resolved` are forwarded on the existing
  `harness-event` subscription with the hidden session id and harness, so a
  client can draw and resolve cards for the hidden run. Run-state/progress pushes
  keep the stable durable run id.
- The harness namespace allows `permissions`, `forms`, `reply_permission` and
  `reply_form` for a hidden session; `send_prompt`, `transcript`, `session`,
  session listings and every other hidden-session harness call still answer
  `not-found: session ...`.

### GUI attachment and UI-only command proxying

- A GUI process opens a normal authenticated door connection and sends
  `gui-attach`. That connection stays open for its lifetime and receives
  runtime events it subscribes to plus control pushes (`gui-call` for
  `open-workspace`/`new-chat`, and `focus` when a second GUI tries to attach).
  `gui-call` carries an opaque `correlation`, the normalized `cmd` and the
  original fields at top level except the framing `id`, plus a clean `params`
  object with `id`/`cmd` removed.
- The CLI keeps at most one live GUI attachment. When the connection closes or
  the GUI dies, the attachment is cleared and subsequent UI-only commands
  answer `gui-required: ...`. A closing GUI never stops the runtime.
- For a UI-only request, the CLI holds the caller's answer while it sends a
  `gui-call` push. The GUI performs the UI action and returns a `gui-reply`
  carrying that correlation id and the result/error. If the GUI disconnects
  before replying, the original caller receives
  `gui-disconnected: the Warp Agent window closed before answering`. GUI replies
  and forwards are bounded by the normal answer timeout
  (`unavailable: gui call timed out`); a disconnect is not treated as success.
- UI-only forwarding requires an authenticated GUI attachment; the token
  remains the only authentication gate, and a missing GUI is a named capability
  error, not an auth failure.
- The door never launches the GUI itself. A user or another client may launch
  the GUI for a UI action; the GUI then attaches and the retry/command can
  succeed.

### Error and event vocabulary

- Preserve the existing harness error prefixes: `unknown:`, `disabled:`,
  `unavailable:`, `unsupported:`. Preserve existing success/error shapes.
- Stable prefixes: `gui-required:`, `gui-disconnected:`,
  `gui-already-attached:`, `invalid:` for malformed/unsupported request values
  and `not-found:` for an unknown run/session/gui call where appropriate.
  Timeout is `unavailable: gui call timed out`. Do not return prompts or
  transcripts in error strings.
- Every request is answered once unless the connection closes; pushes are
  never counted as answers. Subscriptions are per connection and end with it.
- On a graceful host shutdown, attached subscribers receive the existing
  `subscribe-closed` frame with a shutdown reason before the connection closes,
  so a GUI can distinguish an intentional stop from an unexpected loss.
- The token, prompt and transcript contents are never logged or echoed by the
  door; status/runs payloads carry no prompt/transcript text.

### Shared contract changes

- `warpui-kit-platform::door`: protocol 4 constant, command constants for the
  shared verbs used by clients (`run`, `runs`; plus runtime commands where they
  are shared with the GUI/CLI), and tests for request/answer framing unchanged.
- `warpui-kit-platform::agent`: resolve the companion `warp-agent-cli` from the
  directory of the verified registered `warp-agent` executable (never PATH or
  arbitrary-neighbour fallback), spawn it detached without a console, and wait
  for an authenticated `ping` with protocol 4. The CLI is not a second suite
  app. Passive `probe`/connect must stay separate from `ensure_started` so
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

The core door probes use raw loopback sockets, a real runtime fake harness and
an attached fake GUI; they never open a real window.

## Project Structure

```text
crates/warp-agent-core/src/
  door.rs              TCP accept, auth, NDJSON framing, subscriptions, GUI attach/asks
  protocol.rs          agent-only command/run/frame/ask types
  client.rs            blocking protocol-4 DoorClient and endpoint probes
  host.rs              serve/start/stop admission and lifecycle
  runtime/             used by the door; no GPUI
crates/warp-agent-core/tests/
  door_wire.rs         auth/framing/protocol/error/asks/hidden-session probes
  door_gui.rs          GUI attach/proxy/timeouts
warp-suite/kits/warpui-kit-platform/src/
  door.rs              shared protocol/version/command constants
  agent.rs             companion CLI resolution/ensure/probe helper
```

## Code Style

- Request parsing validates required fields and types before touching runtime
  state; every rejection is a single `ok:false` answer with a stable prefix.
- Command handlers are small and delegate to the runtime; no UI/GPUI types or
  blocking waits on the connection's reader task. Each connection owns its
  socket/reader, matching the existing cancel-safety discipline, and a dropped
  client connection never cancels a durable mutation.
- Never accept a second live owner of the endpoint or a run-id alias between
  connections. Durable run ids are opaque strings everywhere.
- Tests speak the published wire through sockets, not internal function calls,
  for protocol behavior.

## Testing Strategy

- **Wire/auth:** unauthenticated/wrong-token rejection, welcome, request frame
  validation, reserved `id`/`ok`, oversized line, malformed JSON, blank/unknown
  command, protocol ping version 4; reject/upgrade message for a fake v3 door.
- **Headless commands:** `ping`, `status`, `models`, `harness`, `run-prompt`,
  `run`, `runs`, `cancel`, `subscribe`/`unsubscribe`, `asks`,
  `settings`/`settings-set` and `shutdown` work with no GUI.
- **Durable run semantics:** immediate submit answer; idempotency key dedupes;
  completion delivered by push and query; reconnect/re-subscribe retrieves the
  same run/result; cancel wins over recovery; old per-connection aliasing is
  gone.
- **Ownership and asks:** `harness create` defaults external, optional
  `"ownership":"runtime"` works and invalid values fail; fork inherits; an
  external prompt target is refused; `asks`/`status.asks`/`ask` pushes carry the
  ask contract and auto-allow policy; a hidden background session exposes only
  its ask lifecycle and ask reply/introspection methods, with everything else
  `not-found: session ...`.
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
  session; auto-answer a question; let an unauthenticated request reach the
  runtime.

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
- Pending asks, status lineage (`parent`/`origin`/timestamps) and ownership are
  visible through the protocol-4 contract; hidden background asks work without
  leaking transcript content.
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

None.
