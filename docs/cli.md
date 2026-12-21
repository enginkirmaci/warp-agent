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
warp-agent-cli doctor [--json]          read-only diagnostics
warp-agent-cli help | --help | -h
warp-agent-cli --version | -V
```

`--help`/`--version` answer before any path lookup, door probe, state or
logging and create no files. `--version`/`-V` takes precedence wherever it
appears (including alongside help or a command); otherwise help is recognized
as the first argument (`help`, `--help`, `-h`) or as a subcommand `--help`.
Exit codes are `0` success, `1` command failure and `2` usage error. Normal data
goes to stdout, errors go to stderr; `--json` prints exactly one JSON document
on stdout. No command launches a GUI.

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
  live foreign/v3 owner on another port is refused.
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
reported with its real pid and `"started": false`. `stop --json` prints:

```json
{"status": "stopped", "endpoint": "127.0.0.1:12345", "port": 12345}
```

## Doctor

`doctor` is standalone and read-only: it starts no host, harness or GUI and
creates/modifies no data or log file. `--json` prints one array of checks, each
with a stable `id`, `level`/`status` (`ok`, `warn`, `fail`), `message` and
non-empty `hint`. Warnings do not change the exit status; any `fail` exits 1.

| Check id | What it inspects |
| --- | --- |
| `settings` | `settings.json` parse, current schema and value validation |
| `runtime_state` | `runtime.json` parse/schema through the read-only loader |
| `run_files` | `runs/*.json` parse/schema and referenced-run integrity |
| `permissions` | 0600 privacy of `ipc.token`, `runtime.json` and run files |
| `endpoint` | endpoint files and whether a live owner speaks protocol 4 (old v3 fails; stale files warn) |
| `harness_executables` | every enabled harness has an existing executable path |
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
