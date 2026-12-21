# The CLI owns the headless host through a file lock and protocol-4 admission

_Status: accepted._

Warp Agent needs a host that can run without a window, and the suite convention
is a second console binary from the app package that links only the headless
core. `warp-agent-cli` is that binary. It never imports or launches the desktop
app; `default-run = "warp-agent"` and `gui_bin = "warp-agent"` keep launchers on
the windowed executable while both binaries ship side by side.

The host is identified by two independent facts. One process may hold an
operating-system file lock on `~/.warp/agent/instance.lock`; the kernel releases
it on any exit, so a stale file never needs manual cleanup. Separately, a live
protocol-4 door at the published endpoint is the externally observable owner.
`serve` checks the live endpoint first: current protocol-4 means idempotent
success, an old v3/unknown owner is refused and never replaced. Only when no
live endpoint exists does it take the lock and re-probe before creating a
runtime. A concurrent `serve` that loses the lock waits for the owner to publish
protocol 4 instead of starting a second runtime. The endpoint is re-probed again
after adoption/recovery immediately before the door starts, and the door itself
runs an admission callback immediately before writing `ipc.token`/`ipc.port`;
a foreign owner that appeared during recovery is refused and its endpoint left
untouched. The callback receives the newly bound loopback port: endpoint files
naming that exact port are stale (this host now owns the port) and are replaced,
rather than probed through the bound-but-not-yet-accepting listener and
misclassified as an unresponsive foreign owner; foreign/v3 owners on any other
port are still refused. If door start fails, the host shuts the runtime down so
any recovery-started children are stopped.

`start` is a thin detached launcher around `serve`, not a second runtime owner.
It probes passively first, takes the short-lived `start.lock` flight only when
no listener answers, and only the flight leader spawns `serve` with null stdio
(and `CREATE_NO_WINDOW` on Windows). Concurrent `start` calls wait for the
flight or probe the published endpoint, so at most one `serve` is spawned and
all callers converge on the same host. If the leader exits or crashes, the
kernel releases `start.lock` and a waiting starter can take over. The
`instance.lock` and live endpoint admission remain the final one-host
arbitration. `stop` only sends `shutdown` to a live protocol-4 host; it never
auto-starts and never kills or steals an old/unknown owner.

The CLI's blocking client is in the core (`client::DoorClient`) so future read
and action commands, and other headless clients, share endpoint reading, auth,
protocol-4 verification, push skipping and bounded waits without linking the
UI. `doctor` is standalone and read-only; it reuses the runtime's read-only
document loader for schema checks and reports private permissions, endpoint
ownership, enabled harness executables and orphan candidates without signaling
any process or creating any file.

Only `serve` initializes the shared rolling log. Help, version, usage errors,
`doctor` and passive probes touch no path before answering. Runtime recovery and
managed-child adoption remain where T10/T11 put them; the host installs its
SIGINT/SIGTERM (Unix) or console signal watchers before recovery, so a signal
during startup cleans up the runtime and never leaves a published endpoint. The
host calls adoption/recovery after taking ownership and before publishing the
door, and test hosts can suppress the machine-wide orphan sweep with
`WARP_AGENT_DISABLE_REAP=1` while still adopting.
