# Spec: Agent CLI — V1

Status: accepted (implemented 2026-12-21)
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

`warp-agent-cli` is the console companion to the Warp Agent desktop app. It
runs the headless runtime in the foreground (`serve`), ensures a background host
on demand (`start`), stops it cleanly (`stop`) and drives the agent from a
terminal or script without needing a GUI. It follows the suite's CLI
conventions: hand-rolled strict argument parsing, `--help`/`--version`, stable
exit codes, human output on stdout, errors on stderr and `--json` for scripts.

The CLI is also the host other applications start. A client that needs the
runtime resolves and starts the `warp-agent-cli` companion, waits for the
protocol-4 ping and then speaks to the door. The CLI itself never launches the
GUI.

## Before this change

There was no `warp-agent-cli`; the GPUI app owned the runtime and door, and
closing its window stopped both. Sibling conventions (a second console binary
from the same package, exit `0`/`1`/`2`, help/version before state, one JSON
document) informed this CLI; Warp Agent differs in that its CLI owns the runtime,
so explicit start/action commands may start the background host while read-only
queries and `stop` never start anything.

## Accepted behavior

### Binaries, packaging and version

- `src/bin/warp-agent-cli.rs` (plus its `actions.rs`/`read.rs` modules) is a
  second binary of the `warp-agent` package. It depends on `warp-agent-core`
  and suite platform crates, not the GPUI library. `default-run = "warp-agent"`
  and `gui_bin = "warp-agent"` in `app.toml` keep launchers on the GUI.
- Both executables land in the same directory in every layout (dev target,
  Linux bundle/installed `bin/`, Windows `apps/warp-agent/` folder). The CLI is
  a console binary on Windows; the GUI keeps its windowed subsystem. Linux
  installs no desktop entry for the CLI.
- `warp-agent-cli` is not in `SUITE_APPS`/`apps.json`; it is a companion binary,
  not a suite app. `warpui-kit-platform::agent` resolves it from the registered
  `warp-agent` executable's directory, checks the platform executable name
  (`warp-agent-cli[.exe]`) and verifies it is executable. It never falls back
  to `PATH`, `current_exe()`, an arbitrary neighbour or the GUI when the
  companion is missing.
- A core build fact/`version_line()` helper lets both binaries print
  `Warp Agent <version> (<commit>) · <channel>` without the CLI linking GPUI.
- CI (`warp-agent/.github/workflows/ci.yml`) passes `core_crate:
  warp-agent-core`, `build_bins: true`, `windows: true` to the shared gate;
  `release.yml` calls the shared release pipeline with `app: warp-agent`. The
  suite build stages both binaries.

### Lifecycle and on-demand start

- `serve` initializes shared logging, logs fatal startup/host errors and
  panics at error level to the shared 30-day daily log, installs SIGINT/SIGTERM
  (Unix) or console close/shutdown (Windows) watchers before recovery, and
  takes exclusive host ownership through `~/.warp/agent/instance.lock` plus
  live protocol-4 endpoint admission. If a current protocol-4 host already owns
  the endpoint, it exits 0 without starting another. If an old
  v3/unknown/unresponsive owner holds it, it refuses without stealing or
  killing it: a named
  `old Warp Agent window owns the door ...; close/update it` error and exit 1.
  Once it owns the lock it adopts/reaps managed children (unless
  `WARP_AGENT_DISABLE_REAP=1`, which suppresses only the machine-wide sweep) and
  recovers durable runs, then re-probes before the door starts. The door
  performs a final port-aware publish admission: stale endpoint files naming the
  bound port are replaced, a foreign v3/unknown owner on another port is
  refused. On `shutdown`, signals or door loss it stops children, persists
  recoverable runs, unpublishes its endpoint and flushes logs. A startup failure
  shuts the runtime down so recovery-started children do not leak.
- `start` ensures the background host is running and healthy: it probes
  passively as protocol 4, returns an existing host as-is, or takes the
  short-lived `start.lock` flight and spawns `warp-agent-cli serve` detached
  with null stdio (process group on Unix; `CREATE_NO_WINDOW` on Windows). It
  polls with bounded deadlines for an authenticated protocol-4 ping, converges
  concurrent starters on one owner, and never opens the GUI. `--json` prints
  `{endpoint, port, endpoint_dir, protocol, pid, status: "ready", started}`;
  `started` is true only when this invocation spawned the host.
- `stop` talks only to an already-running host; it never starts or auto-starts
  one. It authenticates, sends `shutdown`, and waits boundedly for the host to
  close its endpoint; `--json` prints `{status: "stopped", endpoint, port}`.
  Absent, old/unknown, refused or unresponsive owners exit 1 with a named
  explanation; it never kills or steals an old owner.
- Read-only/query commands never auto-start the host. Actions that create work
  or UI state (`run`, `workspace open`, `chat new`, `harness start`)
  call the CLI's own ensure/start helper first. `stop`, `doctor`, `status`,
  `models`, list/show commands, `runs`, `run`'s reconnect/wait, `cancel`,
  `harness stop` and `harness call` never auto-start a host. When a
  host-required command has no host it reports
  `Warp Agent is not running (run \`warp-agent-cli start\`)` and exits 1.
- Short-lived commands (`--help`, `--version`, argument errors, `doctor`,
  read-only client commands) do not create data files or initialize the rolling
  host log. Only the host (`serve`) initializes logging.

### Command surface

Global behavior:

- `--version`/`-V` takes precedence wherever it appears and prints the family
  support line, exiting 0 before any state/logging/window. `--help`/`-h`/`help`
  is recognized as the first argument, and `--help`/`-h` as a subcommand
  argument; both print usage and exit 0. No arguments prints usage to stderr
  and exits 2. Unknown commands/flags, missing/unexpected positional arguments,
  invalid numbers/JSON and duplicate flags exit 2 without touching state.
- `--json` is accepted by every finite query/action (not help/version; `serve`
  has no result object). It prints exactly one JSON document to stdout and no
  progress lines; errors still go to stderr. Human normal output goes to
  stdout; errors and usage go to stderr.
- Exit codes: `0` success; `1` command/state/verification failure (not running,
  door refusal, GUI required, unknown run, failed doctor check, timeout);
  `2` usage error.
- Credentials/token/prompts/transcripts are never printed except the explicit
  text/result of `run`, `runs show`, or `chat show` output requested by the
  user; logs never contain them.

| Command | Arguments | Host | Auto-start | Output / behavior |
|---|---|---|---|---|
| `serve` | none | starts host foreground | — | Runs until stopped; idempotent if a v4 host is live; rejects a v3/unknown owner. |
| `start` | `[--json]` | starts background host | yes | Ensures one healthy host; `--json` returns endpoint/port/endpoint_dir/protocol/pid/status/started. |
| `stop` | `[--json]` | requires host | no | Graceful host shutdown; exit 1 when absent/unstoppable; `--json` status/endpoint/port. |
| `status` | `[--json]` | requires host | no | Protocol, endpoint, pid, GUI attachment, workspaces/sessions, harnesses and runtime run summary. Workspace-session rows forwarded by this command carry id/title/harness/running/ownership; the door's status also carries lineage/timestamps/asks. |
| `models` | `[--harness ID] [--refresh] [--json]` | requires host | no | Door `models`; omitted harness lists enabled harness catalogs; `--refresh` requires `--harness` and re-reads that backend. May start the harness/rewrite the host cache on a miss, empty catalog or refresh. |
| `doctor` | `[--json]` | standalone | no | Read-only checks; see below. |
| `run` | `--prompt TEXT [--workspace PATH\|general] [--session SESSION] [--harness ID] [--model M] [--variant V] [--background] [--no-wait] [--json]` | requires/creates host | yes | Submits a runtime-owned prompt through the door with a generated idempotency key (new chat, or a follow-up with `--session`; external Flow sessions are refused as `invalid:`). Default waits for terminal state (bounded 300 s, passive reconnect/requery bounded to a 10 s window), prints final assistant text (human) or snapshot JSON, and exits 1 on failed/cancelled/interrupted. `--background` hides it from GUI chat lists/status/chat list; `--no-wait` prints `{run, state}` and exits 0 after acceptance. |
| `runs` | `[--limit N] [--json]` | requires host | no | Lists durable runs newest-first (default 20, `0` = all); summaries include id/state/owner/timestamps/workspace/harness/model/session/error/cancel_requested/recovery_attempts, never prompt/result/transcript. |
| `runs show` | `<RUN> [--json]` | requires host | no | One durable run snapshot including result/error when present; exit 1 if unknown. |
| `cancel` | `<RUN> [--json]` | requires host | no | Door cancel by durable id, asserting the cancel and waiting boundedly (60 s) for a pending cancel; exit 0 when the run is/ends cancelled, 1 when unknown/already terminal non-cancelled/refused/timeout. JSON `{run, state, cancelled, error?}`. |
| `workspace list` | `[--json]` | requires host | no | Durable runtime workspaces from the host status (path/name/general/connected/running/sessions): folders used by runtime sessions or runs. GUI-only folders in `ui.json` are presentation state and are excluded until a runtime session or run uses them. |
| `workspace open` | `<PATH> [--json]` | requires/creates host | yes | Door `open-workspace`; opens in the attached GUI only and does not register a runtime workspace, so it does not by itself add an entry to `workspace list`. Needs an attached GUI, otherwise `gui-required:` exit 1. |
| `chat list` | `[--harness ID] [--json]` | requires host | no | Runtime-owned sessions/chats (`chats` and `sessions` arrays) with id/session/session_id/title/harness/workspace/directory/running/ownership/parent/origin/created_ms/updated_ms; external/unmanaged and hidden background sessions are excluded. Validates `--harness` with the read-only health method. |
| `chat show` | `<SESSION> [--json]` | requires host | no | Session metadata plus bounded transcript (newest 200 door messages); may start that session's harness through the harness namespace. Explicitly returns transcript bodies. |
| `chat new` | `--workspace PATH\|general [--prefill TEXT] [--auto-send] [--harness ID] [--model M] [--variant V] [--json]` | requires/creates host | yes | Door `new-chat` proxied to the attached GUI with the supplied fields (`workspace`, optional `prefill`/`harness`/`model`/`variant`, `auto_send: true` when `--auto-send`); prints the GUI result payload (human fields) or one JSON document; exits 1 with `gui-required:` when unattached or `gui-disconnected:` if the GUI detaches mid-call; never launches the GUI. |
| `harness list` | `[--json]` | requires host | no | Enabled harnesses with id/label/connection/enabled/available/state/executable/capabilities. |
| `harness health` | `<ID> [--json]` | requires host | no | Harness health/metadata for one enabled id (id, metadata fields, state, detail, health, metadata). |
| `harness start` | `<ID> [--json]` | requires/creates host | yes | Starts/attaches a harness through the runtime; report `{harness, action: "start", ok, ...}`. |
| `harness stop` | `<ID> [--json]` | requires host | no | Stops/detaches a harness through the runtime; same report with `action: "stop"`. |
| `harness call` | `<METHOD> [--params JSON] [--json]` | requires host | no | Low-level escape hatch to the harness namespace; `--params` must be a JSON object (usage exit 2 otherwise), omitted `{}`; prints the method payload (id/ok stripped) and exits 1 on door refusal. |
| `help` | — | standalone | no | Prints usage, exit 0. |
| `--version`/`-V` | — | standalone | no | Prints the family support line, exit 0. |

`run` while waiting uses the durable run id/idempotency key: if the host
connection drops mid-wait, it reconnects passively, re-queries the durable run,
and only if that host no longer knows the run resubmits the original request
with the same idempotency key; it never starts a second turn. `--no-wait` and
`--background` still ensure the host first. `cancel`, `harness stop` and
`harness call` never call the ensure helper. `workspace open` and `chat new`
forward through the door and surface `gui-required:`/`gui-disconnected:`; the
CLI never launches a GUI.

`doctor` checks at least: current settings parse/schema/value validation;
runtime state and run record parse/schema; private permissions (0600) of
`ipc.token`, `runtime.json` and run files; endpoint files and whether a live
owner speaks protocol 4 (old v3 fails, stale files warn); enabled harness
executables exist; orphaned managed children and recorded managed children are
reported (never killed/signalled); data and log directories are usable. It
never starts the host, GUI or harness and never modifies files. Exit 0 on
clean/warnings, 1 when any check fails; `--json` is one array of checks with
stable `id`, matching `level`/`status` (`ok`/`warn`/`fail`), non-empty `message`
and non-empty `hint`.

### Shared client bootstrap

`warpui-kit-platform::agent` (std-only, next to `door.rs`/`sibling.rs`) owns:

- `companion_path`/`companion_path_in`: registry `warp-agent` entry → sibling
  `warp-agent-cli` in the same verified directory, executable-bit checked;
- `probe`/`probe_in`: passive endpoint probe (`Ready`/`NotRunning`/`OldDoor`/
  `AuthRefused`) that never spawns;
- `ensure_started`/`ensure_started_in`/`ensure_started_within`: spawn the
  companion detached with null stdio and `CREATE_NO_WINDOW` on Windows, poll
  endpoint + authenticated protocol-4 ping re-reading endpoint/token files each
  attempt, single-flight per process/endpoint directory, and return named
  `AgentError` values for missing companion, spawn failure, old/unknown door,
  auth refusal, timeout and aborted flight. It never launches the GUI; callers
  call it off a UI thread.

The Warp Agent GUI, Warp Station and warp-flow use this helper instead of each
hand-rolling spawn/poll logic. They keep passive watchers passive; only explicit
actions call `ensure_started`.

## Commands

```sh
cargo build --locked --bins
cargo test --locked -p warp-agent-core
cargo test --locked -p warp-agent
cargo test --locked -p warp-agent --test cli_probe
cargo test --locked -p warp-agent --test door_probe
cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings
cargo fmt --all --check
cargo run --locked --bin warp-agent-cli -- --help
cargo run --locked --bin warp-agent-cli -- --version
cargo run --locked --bin warp-agent-cli -- doctor --json
```

## Project Structure

```text
src/bin/warp-agent-cli.rs          console binary entry, parsing, lifecycle, doctor
src/bin/warp-agent-cli/actions.rs  run/cancel/workspace open/chat new/harness actions
src/bin/warp-agent-cli/read.rs     status/models/runs/workspace list/chat list/show/harness read
crates/warp-agent-core/
  build.rs                         version facts for both binaries
  src/lib.rs                       version_line + runtime/server exports
  src/host.rs                      serve/start-flight/lock admission
  src/doctor.rs                    read-only diagnostics
  src/query.rs                     typed CLI read-report mapping
  src/client.rs                    blocking protocol-4 client/probe
  src/runtime/                     host service used by serve
  src/door.rs                      protocol server used by the host
tests/cli_probe.rs                 spawns the real CLI in a scratch HOME
tests/door_probe.rs                protocol probes (headless protocol-4 host)
docs/cli.md                        CLI reference and exit/output contract
docs/adr/0015-the-cli-owns-the-runtime.md
warp-suite/kits/warpui-kit-platform/src/agent.rs
                                   companion resolution + ensure/probe helper
.github/workflows/ci.yml           shared gate inputs: core_crate/build_bins/windows
```

## Code Style

- Hand-rolled strict argument parsing, no new parser dependency; parse into a
  typed command before side effects. Unknown flags are usage errors, not
  guesses. `--help`/`--version` are answered before any core/host/log setup.
- One JSON shape per command, serialized from a typed struct (no hand-built
  `format!` objects); one JSON document on stdout. Human and JSON output share
  the same data source.
- Commands translate to door calls through the core protocol client; no
  business logic or state machines in the CLI binary. Startup/auto-start and
  output formatting are the CLI's job.
- Tests assert exit codes, stdout/stderr separation and that scratch homes have
  no files after help/version/doctor.

## Testing Strategy

- **CLI process probes** (`CARGO_BIN_EXE_warp-agent-cli`, scratch
  `HOME`/`USERPROFILE`, no display): `--version`/`--help` before files/logs,
  no-arg/unknown/flag errors exit 2, JSON validity/one document, stderr
  separation, unknown ids and door refusals exit 1.
- **Lifecycle:** `serve` idempotence, `start` single-owner/auto-start, `stop`
  child cleanup + endpoint removal, concurrent starts, stale endpoint/old v3
  rejection, read-only commands never start a host, actions auto-start, signals
  stop cleanly. A fake harness executable and fake door stand in for real ones.
- **Commands:** models, run/runs/runs show/cancel, workspace list/open,
  chat list/new/show, harness list/health/start/stop/call; durable run
  reconnect/idempotency for a waiting `run`; `--background`/`--no-wait`; read
  commands' file side-effect assertions (models/cache and chat show harness
  start are explicit exceptions).
- **Headless guarantee:** no probe launches the GUI; no probe needs an attached
  display; a missing GUI yields `gui-required:` for only the two UI commands.
- **Doctor:** clean run, invalid settings/state, old v3 owner, missing
  executable; read-only assertion; stable check ids/JSON.
- **Windows/Linux:** CI builds and tests all bins on both platforms; Linux tests
  keep the CLI a console binary; Windows probes cover detached spawn with no
  console window.

## Boundaries

- **Always:** version/help before state; explicit exit-code/JSON contract;
  single owner; read-only/stop never auto-start; actions auto-start headless;
  detached spawn without GUI; companion resolved only from the registered app;
  docs and CI gates updated with the binary.
- **Ask first:** adding a CLI parsing dependency, changing exit codes or adding
  a flag that changes auto-start policy, adding OS startup services, exposing
  settings mutation on the CLI, or adding shell completions/remote access.
- **Never:** launch the GUI from the CLI; auto-start on status/models/doctor/
  stop/cancel/lists; steal or kill an old GUI door; register the CLI as a suite
  app or desktop entry; write logs/tokens/transcripts/prompt text outside
  requested output; let `--json` mix progress with the JSON document.

## Success Criteria

- `warp-agent-cli` builds as a second console binary on Linux and Windows and
  ships in the same directory as the GUI without an installer schema change.
- `serve`, `start`, `stop`, `status`, `doctor`, model/run/cancel/workspace/chat/
  harness commands and `--json` satisfy the exit-code/output/auto-start table.
- A background host starts on demand for actions, converges to one owner, is
  discoverable by protocol-4 clients, and stops cleanly without orphans or a
  stale endpoint.
- Read-only commands never launch a host; help/version never create files/logs;
  CLI tests run without a display or real harness.
- Stalled waits are bounded: start/ping/stop waits have finite deadlines
  and named errors; `run` reconnect uses idempotency instead of duplicating.
- CI (Linux + Windows, core crate + all bins) and docs/ADR are updated.

## Out of Scope

- Settings-editing CLI commands (the runtime protocol and GUI settings page own
  mutations in V1; `doctor`/read-only checks are included).
- Interactive ask/permission prompting; `harness call` remains the escape hatch.
- Shell completion, man pages, package-manager installers other than the suite.
- Launching the GUI, OS login services, daemon watchdogs and remote access.

## Open Questions

None.
