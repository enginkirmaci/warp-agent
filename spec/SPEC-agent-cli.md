# Spec: Agent CLI — V1

Status: proposed
Parent spec: [`SPEC.md`](../SPEC.md)
Capability map: [`spec/capability-map.md`](capability-map.md)

## Objective

Ship `warp-agent-cli`, the console companion to the Warp Agent desktop app. It
must be able to run the headless runtime in the foreground (`serve`), ensure a
background host on demand (`start`), stop it cleanly, and drive the agent from a
terminal or script without needing a GUI. It must feel like the suite's other
CLIs: hand-rolled strict argument parsing, `--help`/`--version`, stable exit
codes, human output on stdout and errors on stderr, and `--json` for scripts.

The CLI is also the host other applications start. A client that needs the
runtime starts `warp-agent-cli serve` detached, waits for the protocol-4 ping
and then speaks to the door. The CLI itself never launches the GUI.

## Current Behavior

- There is no `warp-agent-cli`. The only binary is the GPUI app; closing its
  window stops the runtime and door.
- Sibling convention (Warp Scribe) is a second binary from the same package:
  console subsystem, links only the headless core crate, hand-parsed arguments,
  exit `0` success / `1` command failure / `2` usage error, help/version before
  any state/logging, one JSON document on stdout for `--json`.
- Sibling lifecycle commands never launch an app. Warp Agent is different by
  design: its CLI owns the runtime, so explicit start/actions may start the
  background host, while read-only queries and `stop` never start anything.
- The suite installer already stages every binary target in a package, and the
  app registry has one entry per app (`warp-agent → GUI`). Packaging therefore
  needs no installer-engine schema change; it needs a second bin, an explicit
  `gui_bin`, and a way to find the companion binary beside the registered GUI
  executable.

## New Behavior

### Binaries, packaging and version

- Add `src/bin/warp-agent-cli.rs`; Cargo discovers `warp-agent-cli` as a second
  binary of the `warp-agent` package. It depends on `warp-agent-core`, not the
  GPUI library. Set `default-run = "warp-agent"` and `gui_bin = "warp-agent"`
  in `app.toml` so launchers/desktop entries always pick the GUI.
- Both executables land in the same directory in every layout (dev target,
  Linux bundle/installed `bin/`, Windows `apps/warp-agent/` folder). The CLI is
  a console binary on Windows (`windows_subsystem` is not set); the GUI keeps
  its existing windowed subsystem. Linux installs no desktop entry for the CLI.
- Do not add `warp-agent-cli` to `SUITE_APPS`/`apps.json`: it is a companion
  binary, not a suite app. `warpui-kit-platform::sibling` gains a documented
  companion resolver that starts from the registered `warp-agent` executable's
  directory, checks the platform executable name (`warp-agent-cli[.exe]`), and
  verifies it is executable. It never falls back to `PATH`, `current_exe()`,
  an arbitrary neighbour filename, or the GUI when the companion is missing.
- Add a small core build fact/`version_line()` helper (like
  `warp-scribe-core`) so both binaries can print the family support line
  `Warp Agent <version> (<commit>) · <channel>` without the CLI linking GPUI.
- Update `.github/workflows/ci.yml` to pass `core_crate: warp-agent-core`,
  `build_bins: true`, `windows: true` to the shared gate; add `docs/cli.md`,
  an architecture ADR, and README/AGENTS/app.toml updates.

### Lifecycle and on-demand start

- `warp-agent-cli serve` runs the headless host in the foreground: initialize
  the shared logging facility, acquire exclusive host ownership, load/repair
  runtime state, start the runtime and door, handle termination signals
  (SIGINT/SIGTERM on Unix; console shutdown on Windows) and shut down cleanly
  (persist recoverable runs, stop harness children, unpublish its endpoint,
  flush logs). If a current protocol-4 host already owns the endpoint, exit 0
  without starting another. If an old v3/unknown owner holds it, do not steal
  or kill it: print a clear "old Warp Agent window owns the door; close/update
  it" error and exit 1.
- `warp-agent-cli start` ensures the background host is running and healthy
  (spawning `serve` detached with null stdio and no console window on Windows),
  waits boundedly for an authenticated protocol-4 ping, and exits 0 once ready.
  It is idempotent and single-flight; concurrent starts converge on one host.
  It never opens the GUI. `start` itself may be invoked by users; the shared
  client helper may equivalently spawn `serve` detached and wait.
- `warp-agent-cli stop` talks only to an already-running host; it never starts
  one. It sends the `shutdown` control command, waits for the host to stop
  children and remove its endpoint, and exits 0. No running host/old v3 owner/
  timeout is an error (exit 1) with a named explanation; it never kills a v3
  GUI or steals its endpoint.
- Read-only/query commands never auto-start the host. Actions that create work
  or UI state (`workspace open`, `chat new`, `run`, `harness start`) call the
  same ensure/start helper first. `stop`, `doctor`, `status`, `models`, list/
  show commands, `runs`, `cancel` and `serve` never auto-start a background
  host. When a host-required command has no host it reports
  `Warp Agent is not running (run \`warp-agent-cli start\`)` and exits 1.
- Short-lived commands (`--help`, `--version`, argument errors, `doctor`,
  read-only client commands) do not create data files or initialize the
  rolling host log. Only the host (`serve`) initializes logging.

### Command surface

Global behavior:

- `--help`/`-h` and `help` print usage and exit 0; `--version`/`-V` prints the
  family support line and exits 0 before any state/logging/window.
- No arguments prints usage to stderr and exits 2 (a missing verb, like Warp
  Scribe). Unknown commands, unknown flags, missing/unexpected positional
  arguments, invalid numbers/options exit 2 without touching state.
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
| `serve` | none | starts host foreground | — | Runs until stopped; idempotent if a v4 host is live; rejects v3 owner. |
| `start` | `[--json]` | starts background host | yes | Ensures one healthy host; `--json` returns endpoint/protocol/pid/status. |
| `stop` | `[--json]` | requires host | no | Graceful host shutdown; exit 1 when absent/unstoppable. |
| `status` | `[--json]` | requires host | no | Protocol, GUI attachment, workspaces/chats, harnesses and runtime run summary. |
| `doctor` | `[--json]` | standalone | no | Read-only checks; see below. |
| `models` | `[--harness ID] [--refresh] [--json]` | requires host | no | Door `models`; omitted harness lists enabled harness catalogs; `--refresh` re-reads backends. |
| `run` | `--prompt TEXT [--workspace PATH\|general] [--session SESSION] [--harness ID] [--model M] [--variant V] [--background] [--no-wait] [--json]` | requires/creates host | yes | Submits a runtime-owned prompt turn through the door (new chat, or a follow-up with `--session`); default waits for terminal state, prints final assistant text (or snapshot JSON). `--background` hides it from GUI chat lists; `--no-wait` prints the durable run id/snapshot and exits 0 after acceptance. Exit 1 on failed/cancelled/interrupted terminal state. |
| `runs` | `[--limit N] [--json]` | requires host | no | Lists durable runs newest-first (default 20, `0` = all); summaries include id/state/timestamps/workspace/harness/model/error. |
| `runs show` | `<RUN> [--json]` | requires host | no | One run snapshot including result when completed; exit 1 if unknown. |
| `cancel` | `<RUN> [--json]` | requires host | no | Door cancel by durable id; exit 0 when the run is/ends cancelled, 1 when unknown or already terminal (prints state). |
| `workspace list` | `[--json]` | requires host | no | Runtime workspaces from `status`. |
| `workspace open` | `<PATH> [--json]` | requires/creates host | yes | Door `open-workspace`; needs an attached GUI, otherwise named `gui-required:` error exit 1. |
| `chat new` | `--workspace <PATH\|general> [--prefill TEXT] [--auto-send] [--harness ID] [--model M] [--variant V] [--json]` | requires/creates host | yes | Door `new-chat`; GUI-required error when unattached. |
| `chat list` | `[--harness ID] [--json]` | requires host | no | Runtime-owned sessions/chats with title, harness, workspace, running state (external Flow sessions are not shown as chats). |
| `chat show` | `<SESSION> [--json]` | requires host | no | Session metadata and transcript through the harness namespace; exit 1 if unknown. |
| `harness list` | `[--json]` | requires host | no | Enabled harnesses with availability/state/connection/capabilities. |
| `harness health` | `<ID> [--json]` | requires host | no | Harness health/metadata for one enabled id. |
| `harness start` | `<ID> [--json]` | requires/creates host | yes | Starts/attaches a harness through the runtime. |
| `harness stop` | `<ID> [--json]` | requires host | no | Stops/detaches a harness through the runtime. |
| `harness call` | `<METHOD> [--params JSON] [--json]` | requires host | no | Low-level escape hatch to the existing `harness` namespace (e.g. list/reply permissions or forms, transcript, commands); validates JSON and prints the method's payload. |

`run` while waiting uses the durable run id/idempotency key: if the host
connection drops mid-wait, it reconnects and re-queries/resubmits idempotently;
it never starts a second turn. `--no-wait` and `--background` are not an
auto-start recursion: they still ensure the host first. With `--session`,
`--workspace` is not needed and an external Flow session is refused as
`invalid:`. Runtime-owned follow-up turns use the same door prompt path.

`doctor` checks at least: current settings parse/schema; runtime state and run
record parse/schema; private permissions of token/state files; endpoint files
and whether a live owner speaks protocol 4 (an old v3 owner fails); enabled
harness executables exist; enabled harnesses' paths are executable; orphaned
managed children are reported (never killed); data/log directories are usable.
It never starts the host, GUI or harness and never modifies files. Exit 0 on
clean/warnings, 1 when any check fails; `--json` contains stable check ids,
statuses and human-readable hints.

### Shared client bootstrap

Add to `warpui-kit-platform` (std-only, next to `door.rs`/`sibling.rs`):

- companion path resolution (`warp-agent` registry entry → sibling
  `warp-agent-cli` in the same verified directory),
- a passive `connect` (existing behavior; no start),
- an explicit `ensure_started` helper that spawns the companion detached with
  null stdio and `CREATE_NO_WINDOW` on Windows, polls endpoint + authenticated
  ping with protocol 4 up to a bounded deadline, re-reads endpoint files each
  attempt (token rotates), single-flights per process, and returns named
  errors for missing companion, spawn failure, old v3 door, auth race or
  timeout. It never launches the GUI.

Station, warp-flow and the GUI use this helper instead of each hand-rolling
spawn/poll logic. Callers keep passive watchers passive; only explicit actions
call `ensure_started`.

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
cargo run --locked --bin warp-agent-cli -- doctor --json
```

## Project Structure

```text
src/bin/warp-agent-cli.rs          new console binary; imports warp-agent-core only
crates/warp-agent-core/
  build.rs                         version facts for both binaries
  src/lib.rs                       version_line + runtime/server exports
  src/runtime/                     host service used by serve
  src/door.rs                      protocol server used by the host
tests/cli_probe.rs                 spawns the real CLI in a scratch HOME
tests/door_probe.rs                protocol probes (moved/adapted for headless host)
docs/cli.md                        CLI reference and exit/output contract
docs/adr/                          headless runtime/CLI architecture decision
warp-suite/kits/warpui-kit-platform/src/sibling.rs (or agent module)
                                   companion resolution + ensure_started helper
.github/workflows/ci.yml           shared gate inputs: core_crate/build_bins/windows
```

## Code Style

- Hand-rolled strict argument parsing, no new parser dependency; parse into a
  typed command enum before side effects. Unknown flags are usage errors, not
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
  reconnect/idempotency for a waiting `run`; `--background`/`--no-wait`.
- **Headless guarantee:** no probe launches the GUI; no probe needs an attached
  display; a missing GUI yields `gui-required:` for only the two UI commands.
- **Doctor:** clean run, invalid settings/state, old v3 owner, missing
  executable; read-only assertion; stable check ids/JSON.
- **Windows/Linux:** CI builds all bins on both; Linux tests assert CLI stays a
  console binary; Windows probes cover detached spawn with no console window.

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

None blocking.
