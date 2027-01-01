# warp-agent-cli

`warp-agent-cli` is the console companion to the Warp Agent desktop app. It
links only the headless `warp-agent-core` and suite platform crates, never the
UI library, and it never launches the GUI. Both binaries are built from the
`warp-agent` package; `default-run = "warp-agent"` and
`gui_bin = "warp-agent"` keep launchers on the desktop executable.

## Commands

```text
warp-agent-cli serve                    run the headless host in the foreground
warp-agent-cli start [--json]           ensure one background host
warp-agent-cli stop [--json]            stop the running host gracefully
warp-agent-cli run --prompt TEXT [--workspace PATH|general] [--session SESSION]
                  [--harness ID] [--model M] [--variant V]
                  [--background] [--no-wait] [--json]
warp-agent-cli status [--json]          read-only host snapshot
warp-agent-cli models [--harness ID] [--refresh] [--json]
warp-agent-cli runs [--limit N] [--json] | runs show <RUN> [--json]
warp-agent-cli cancel <RUN> [--json]    cancel a durable run (passive)
warp-agent-cli workspace list [--json] | workspace open <PATH> [--json]
warp-agent-cli chat list [--harness ID] [--json] | chat show <SESSION> [--json]
warp-agent-cli chat new --workspace PATH|general [--prefill TEXT] [--auto-send]
                       [--harness ID] [--model M] [--variant V] [--json]
warp-agent-cli harness list [--json] | harness health <ID> [--json]
warp-agent-cli harness start <ID> [--json] | harness stop <ID> [--json]
warp-agent-cli harness call <METHOD> [--params JSON] [--json]
warp-agent-cli doctor [--json]          read-only diagnostics
warp-agent-cli help | --help | -h
warp-agent-cli --version | -V
```

`--help`/`--version` answer before any path lookup, door probe, state or
logging and create no files. `--version`/`-V` takes precedence wherever it
appears (including alongside help or a command) and prints the family support
line `Warp Agent <version> (<commit>) · <channel>`; otherwise help is
recognized as the first argument (`help`, `--help`, `-h`) or as a subcommand
`--help`. Exit codes are `0` success, `1` command failure and `2` usage error.
Normal data goes to stdout, errors go to stderr; `--json` prints exactly one
JSON document on stdout. No command launches a GUI.

## Lifecycle

- **`serve`** initializes shared logging, takes the exclusive OS file lock
  `~/.warp/agent/instance.lock`, adopts/reaps/recover durable runtime state,
  starts the headless runtime and door, and stays in the foreground until door
  `shutdown`, Unix SIGINT/SIGTERM or Windows console close/shutdown, then stops
  children, unpublishes the endpoint and flushes logs. A live protocol-4 host
  makes it an idempotent exit 0. A live old v3/unknown owner is reported as
  `old Warp Agent window owns the door ...; close/update it` and exits 1 without
  stealing or killing it. Final publish admission is port-aware: stale endpoint
  files naming the loopback port the new host just bound are replaced, while a
  live foreign/v3 owner on another port is refused. Fatal startup/host errors
  and panics are also written at error level to the shared daily log
  (`~/.warp/logs/warpagent-.log.<date>`, kept for 30 days).
- **`start`** is passive first: a live protocol-4 host is returned as-is.
  Otherwise it spawns `warp-agent-cli serve` detached with null stdio
  (`CREATE_NO_WINDOW` on Windows), polls with bounded deadlines for an
  authenticated protocol-4 ping, and converges concurrent starts on one owner
  through the host lock. A short-lived `start.lock` flight serializes starters so
  concurrent invocations spawn at most one `serve`. A stale endpoint is replaced
  only by the new owner.
- **`stop`** never auto-starts. It authenticates to the live protocol-4 host,
  sends `shutdown`, and waits boundedly for the runtime/children/endpoint to
  disappear. Absent, old/unknown, refused or unresponsive owners exit 1 with a
  named explanation; `stop` never kills or steals an old owner.

`start --json` prints one object:

```json
{
  "endpoint": "127.0.0.1:12345",
  "port": 12345,
  "endpoint_dir": "/home/me/.warp/agent",
  "protocol": 4,
  "pid": 1234,
  "status": "ready",
  "started": true
}
```

`started` is true when this invocation spawned the host; an existing owner is
reported with its real pid and `"started": false`. `pid` is the host pid when
known and may be `null`. `stop --json` prints:

```json
{"status": "stopped", "endpoint": "127.0.0.1:12345", "port": 12345}
```

## Action commands and auto-start policy

Aside from the explicit `start` command and foreground `serve`, only `run`,
`workspace open`, `chat new` and `harness start` auto-start or ensure the host
(through the CLI's own `ensure_host_started` helper, which spawns
`warp-agent-cli serve` detached and waits for protocol 4). Read/query commands,
`cancel`, `harness stop` and `harness call` never auto-start; when no host is
running they print `Warp Agent is not running (run \`warp-agent-cli start\`)`
and exit 1. `stop` is passive and reports its own not-running error; `doctor`
is standalone, read-only and works without a host. Every command parses
arguments strictly before connecting or creating state; usage errors exit 2
and create no files. The CLI never launches a GUI:
`workspace open` and `chat new` require an attached Warp Agent window and
otherwise surface the door's `gui-required:` error (exit 1).

| Command | Auto-start | Output / behavior |
| --- | --- | --- |
| `run --prompt TEXT [--workspace PATH\|general] [--session SESSION] [--harness ID] [--model M] [--variant V] [--background] [--no-wait] [--json]` | yes | Submits a runtime-owned `run-prompt` through the door with a generated idempotency key. Without `--workspace` or `--session` the run uses the General workspace; `--workspace general` is forwarded as `general`; `--session` follows up without needing `--workspace` (external Flow sessions are refused by the door as `invalid:`, exit 1); `--background` is forwarded and hides the chat from GUI chat lists and status/chat listings. `--no-wait` prints `{run, state}` and exits 0 after acceptance. Default waits for a terminal snapshot: completed prints the final assistant text (human) or the snapshot JSON and exits 0; failed/cancelled/interrupted print the snapshot JSON (with `--json`) and state/error on stderr, exiting 1. Human completed output is just the assistant text; the prompt is never echoed. |
| `cancel <RUN> [--json]` | no | Door `cancel` by durable id. Pending cancels are polled boundedly (60 s); exit 0 only when the run is/ends `cancelled`. Unknown ids, already-terminal non-cancelled states, refusals and timeouts exit 1. JSON is `{run, state, cancelled, error?}`; human prints the same fields and state/error errors on stderr. |
| `workspace list [--json]` | no | Runtime workspaces from host status: durable folders used by runtime-owned sessions or runs. GUI-only folders kept in `ui.json` (including ones opened with `workspace open`) are presentation state and are not listed until a runtime session or run uses them; this is not a list of every sidebar folder. |
| `workspace open <PATH> [--json]` | yes | Door `open-workspace` proxied to the attached GUI; opens the folder in the GUI only and does not register a runtime workspace, so `workspace list` may still omit it. The GUI's result payload is printed as the JSON document (human output prints its fields). Without a GUI: `gui-required:` exit 1. |
| `chat new --workspace PATH\|general [--prefill TEXT] [--auto-send] [--harness ID] [--model M] [--variant V] [--json]` | yes | Door `new-chat` proxied to the attached GUI with the supplied fields (`workspace`, optional `prefill`/`harness`/`model`/`variant`, `auto_send: true` when `--auto-send`). Prints the GUI result payload (human fields); `gui-required:` exit 1 when unattached. |
| `harness start <ID> [--json]` | yes | Door `harness` method `start`; JSON `{harness, action: "start", ok, ...}` and human fields. |
| `harness stop <ID> [--json]` | no | Door `harness` method `stop`; same report shape with `action: "stop"`; passive. |
| `harness call <METHOD> [--params JSON] [--json]` | no | Low-level door `harness` namespace call. `--params` must be a valid JSON object (local usage exit 2 otherwise); omitted means `{}`. `--json` prints the method payload with the door framing (`id`/`ok`) stripped, human prints its fields. Unknown/refused methods exit 1 with the door prefix. |
  Example runtime MCP toggle for one workspace: `warp-agent-cli harness call mcp_set --params '{"harness":"opencode-v2","directory":"/path/to/ws","enabled":false}'` (`enabled:true` reconnects what the last `enabled:false` switched off).

`run` while waiting uses the durable run id/idempotency key. If the connection
drops after submission or mid-wait, the CLI reconnects passively (bounded to a
10 s reconnect window), requeries the durable run, and only if the host no
longer knows that run resubmits the original request with the same idempotency
key; it never starts a second turn. A waiting run has a finite 300 s deadline
with a named `timeout:` error. `cancel` has a finite 60 s wait for a pending
cancellation. Neither wait auto-starts a host on reconnect. `--no-wait` and
`--background` still ensure the host first. `harness call`/`stop` and `cancel`
never call the ensure helper (verified by source guard and fake-door probes).

## Read/query commands

All read commands open a passive protocol-4 connection to an already-running
host: they never start the host, create `start.lock`/`serve`/a host log or data
file, or launch a UI themselves. The connected host owns all state. Two
explicit queries can make that host do more work: `models` may start the
harness and rewrite the host model cache (`cache/models.json`) on a cache miss,
an empty catalog or `--refresh`; `chat show` may start that session's harness
through the harness namespace (the host may persist its child record).
`status`, `runs`, `workspace list`, `chat list`, `harness list` and
`harness health` do not start a harness; tests snapshot the whole home to prove
those reads write nothing. When no host is running read commands print exactly
`Warp Agent is not running (run \`warp-agent-cli start\`)` on stderr and exit 1;
an old v3/unknown owner, auth refusal or timeout is a named error and exit 1.
Unknown ids/refusals from the door keep their stable prefixes (`unknown:`,
`disabled:`, `unavailable:`, `unsupported:`, `invalid:`, `not-found:`,
`gui-required:`, `gui-disconnected:`, `gui-already-attached:`) and exit 1.
Strict argument errors exit 2 before any connection. `--json` prints one JSON
document on stdout; human output is built from the same typed values
(`warp_agent_core::query`).

| Command | JSON shape (fields preserved from the door) |
| --- | --- |
| `status [--json]` | object: `protocol`, `endpoint`, `pid`, `gui_attached`, `workspaces`, `harnesses`, `runs` and `run_summary` (door status counts). A `workspaces[].sessions[]` row forwarded here is `id/title/harness/running/ownership`; the door's own status payload also carries `parent`, `origin`, `created_ms`, `updated_ms` and `asks`. The CLI `status` document does not forward `asks` or those extra session fields; `chat list`/`chat show` carry the lineage and timestamps. |
| `models [--harness ID] [--refresh] [--json]` | object: `models` (flat keys), `catalog` (key/harness/variants/context_limit), `harnesses` (id/label). Omitted `--harness` lists enabled catalogs; the door requires `--harness` with `--refresh` |
| `runs [--limit N] [--json]` | object `{"runs": [...]}` newest-first summaries; default limit 20, `0` = all; no prompts/results/transcripts |
| `runs show <RUN> [--json]` | one run snapshot object including `result`/`error` when present; never the prompt/transcript |
| `workspace list [--json]` | object `{"workspaces": [...]}` from the host status (path/name/general/connected/running/sessions), covering durable runtime workspaces only. GUI-only sidebar folders in `ui.json` are not runtime records and are omitted until a runtime session or run uses them. |
| `chat list [--harness ID] [--json]` | object `{"chats": [...], "sessions": [...]}` with the same runtime-owned rows (`id`, `session`, `session_id`, `title`, `harness`, `workspace`, `directory`, `running`, `ownership`, `parent`, `origin`, `created_ms`, `updated_ms`); external/unmanaged and hidden background sessions are excluded |
| `chat show <SESSION> [--json]` | session metadata (flattened `id`/`session_id`/`title`/`harness`/`workspace`/`directory`/`running`/`ownership`/`parent`/`origin`/`created_ms`/`updated_ms` plus nested `session`), `messages` (bounded newest messages), `transcript` (`{"messages": [...], "message_count": N, "truncated": bool}`), `message_count`, `shown_messages`, `truncated`. The only read command that prints transcript bodies |
| `harness list [--json]` | object `{"harnesses": [...]}` with enabled harnesses: id/label/connection/enabled/available/state/executable/capabilities |
| `harness health <ID> [--json]` | object with `id`, metadata fields, `state`, `detail`, `health` (`{state, detail}`) and nested `metadata` |

`runs` summaries never include prompt text, transcripts or the completed result
body; `runs show` may include `result`/`error` only for the explicitly named
run. `chat list`/`harness list`/`harness health` never include transcript
bodies. `chat show` is explicit and bounded: it fetches the transcript through
the door's harness namespace, then keeps the newest
`MAX_CHAT_SHOW_MESSAGES = 200` messages and reports `message_count`,
`shown_messages` and `truncated` when older messages are omitted; the bound
applies to CLI output after the door fetch, not to how much the host/harness
reads. Human output lists metadata and each retained message (`[role] id: text`,
including tool and file markers) plus a truncation line when applicable.
`chat list --harness` validates the id with the read-only harness-health method
(so unknown/disabled ids keep the door's prefixes) before filtering; regular
reads never print endpoint tokens. `harness health <ID>` uses the door's
default workspace resolution for a per-workspace harness (first workspace or
General); app-wide harnesses ignore the folder.

`models --refresh` without `--harness` is forwarded to the door, which refuses
it as `invalid: refresh requires a harness` (exit 1). Empty harness/run/session/
health ids are local usage errors (exit 2).

## Session ownership and the harness namespace

`harness create` records a session as **external** by default, which is what
warp-flow and other cross-app clients get. The GUI's draft slash-command and
catalog sessions pass `"ownership": "runtime"` so the runtime keeps the draft
session promptable and visible to the GUI's `run-prompt` path; a fork inherits
its parent's ownership. The `"ownership"` field is optional, defaults to
`external`, and accepts only `external` or `runtime` (any other value is
`invalid:`). `harness send_prompt` turns are client-owned even in a
runtime-owned session and are never auto-continued.

`run-prompt` (and therefore `run`) creates or adopts a runtime-owned session.
Prompting an external session is refused with `invalid:` and that session is
never shown by `chat list`, never adopted and never auto-continued. Hidden
background sessions are excluded from `status`, `chat list`, `harness sessions`
and `harness session`, but keep the ask-only contract below. The harness
namespace's `permissions`, `forms`, `reply_permission` and `reply_form` methods
remain callable for them; every other hidden-session harness call returns
`not-found: session ...`.

## Hidden background sessions (protocol-4 ask contract)

A background prompt run's session stays hidden from `status`, `chat list`,
`harness sessions` and `harness session`. Its raw harness-event pushes
(`session-*`, `message-*`, `part-*`, `command-output`, errors, catalogs and
other non-ask frames) are suppressed. The one allowed raw harness-event class
is the approval/question ask lifecycle: `permission-asked`,
`permission-replied`, `question-asked` and `question-resolved` are forwarded
on the existing `harness-event` subscription (with the hidden session id and
harness), so Warp Station can draw and resolve cards for the hidden background
run. Run-state/progress pushes keep carrying the stable durable run id.

The harness namespace likewise allows the ask reply/introspection methods
`permissions`, `forms`, `reply_permission` and `reply_form` for a hidden
session, so Station's replies reach the adapter. `send_prompt`, `transcript`,
`session`/listing and every other hidden-session harness call continue to
return `not-found: session ...`. `harness call`, `cancel` and the CLI's
passive actions remain passive; this is a cross-app protocol-4 contract
shared with Warp Station.

## Doctor

`doctor` is standalone and read-only: it starts no host, harness or GUI and
creates/modifies no data or log file. `--json` prints one array of checks, each
with a stable `id`, `level`/`status` (`ok`, `warn`, `fail`), `message` and
non-empty `hint`. Warnings do not change the exit status; any `fail` exits 1.

| Check id | What it inspects |
| --- | --- |
| `settings` | `settings.json` parse, current schema and value validation |
| `runtime_state` | `runtime.json` parse/schema through the read-only loader |
| `run_files` | `runs/*.json` parse/schema and payload integrity; run files are the source of truth for runs and idempotency |
| `permissions` | 0600 privacy of `ipc.token`, `runtime.json` and run files |
| `endpoint` | endpoint files and whether a live owner speaks protocol 4 (old v3 fails; stale files warn) |
| `harness_executables` | every enabled harness has an existing executable path |
| `harness_auth` | a managed harness recorded an interactive-login requirement (`auth-required-<id>.json`); warns, naming the harness, until the login completes or an explicit stop clears the record |
| `orphaned_children` | read-only report of orphan candidates and recorded managed children; nothing is signalled |
| `data_dir` | `~/.warp/agent` exists and is usable, or its nearest parent is |
| `log_dir` | `~/.warp/logs` exists and is usable, or its nearest parent is |

The doctor never kills orphaned harness processes; it reports them so the next
host start can adopt/reap exact-shape leftovers. Tests set
`WARP_AGENT_DISABLE_REAP=1` for a spawned host so its process-table sweep does
not touch the developer machine; adoption still runs.

## Protocol 4 client

`warp_agent_core::client::DoorClient` is the reusable blocking client behind
the CLI: it reads `ipc.port`/`ipc.token` passively, authenticates, verifies
`ping` reports protocol 4 and `app: "warp-agent"`, handles request/answer
frames while skipping (or returning) unsolicited pushes, bounds every wait with
a timeout, and offers `shutdown`. Protocol-3/unknown owners become
`OldProtocol`/`AuthRefused` instead of being replaced.

## Door protocol-4 ask contract

The host exposes pending permissions/questions and runtime-owned auto-allow state
to protocol-4 clients without ever including prompt or transcript bodies:

- `asks` request (no parameters) answers
  `{"asks": [<ask-record>...], "auto_allow": {<AutoAllowPolicy>}}`.
- `status` carries the same snapshot under `status.asks` (plus `status.runs`/
  `run_summary`), and status pushes (`{"event":"status","data":{...}}`) refresh
  it. Each ask record has `id`, `kind` (`permission`/`question`), `harness`,
  optional `directory`, `session` (the asking session), optional
  `owner_session` (the root chat that displays the card), `request` (permission
  action/resources/message/diff or form title/fields), optional
  `auto_countdown` (seconds; runtime-owned auto-allow armed only while
  enabled) and `created_ms`.
- Ask lifecycle pushes use `event: "ask"` with `action`:
  `asked`/`updated` carry `ask: <ask-record>` (an updated countdown tick is an
  `updated`), `resolved` carries `resolution` (`id`, `kind`, `harness`,
  `session`, `owner_session`, `outcome` including `permission` decision,
  `question` answer/summary or `withdrawn`, `resolved_by`, and
  `auto_answered`), and `reply-failed` carries `failure` (`ask`,
  `auto_attempt`, `error`; the ask remains pending and parked).
- Replies stay in the harness namespace: `reply_permission
  {harness,session,request,decision}` and `reply_form
  {harness,session,form,values}`. `session` is the asking session for a
  subagent ask even when the card is drawn in the root chat. The GUI never
  arms a countdown or auto-answers; the runtime ticks auto-allow and emits
  `updated`/`resolved` facts. Hidden background sessions still expose only
  their ask lifecycle (`permission-asked`/`question-asked` etc. plus these ask
  frames) and never transcript content.
