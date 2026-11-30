# warp-agent — agent instructions

Read [`../warp-suite/AGENTS.md`](../warp-suite/AGENTS.md) first. This file adds
only the app-specific facts. The user-facing description is in
[`README.md`](README.md).

## Shape

A library (`warp_agent`) plus a thin binary: `src/lib.rs` owns the module list
and `run()`, `src/main.rs` only carries the Windows console attribute and calls
`warp_agent::run()`. The boundary exists so a probe can open the real
`WarpWindow`.

## Startup order

1. `paths::AppPaths::migrate_legacy_layout()` — absorb `~/.warp-agent` before
   logging chooses its file.
2. `logging::initialize()`; keep the guard. Then
   `services::install_panic_hook()`.
3. `ipc::try_forward(&folders)` — a live instance takes the launch folders and
   this process exits; a second launch never opens a second window.
4. `Store::new`, `bootstrap::init` (the retheme closure re-derives
   `store.fonts` and `store.accent`), then the composer key bindings, the
   launch folders, the net-event pump and the countdown loop.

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
- All network work is on a dedicated OS thread with its own tokio runtime.
  Never do file IO, HTTP or process work on the GPUI main thread.

## Worktrees

A chat can run in a worktree of its repository; `warpui-kit-worktree` owns
every rule (create, list, remove, prune, attach, branch naming) and this app
never runs git itself. A worktree in `ui.json` is an ordinary workspace entry,
so the settings contract did not change.

## Tests

`cargo test -p warp-agent` runs the probes; the capture hooks are
`WARP_AGENT_PAGE`, `WARP_AGENT_SHORTCUTS=1` and `WARP_AGENT_FLOW=1`.

The shared build cache and the `.cargo/config.toml` kit override are in
[`local-setup.md`](../warp-suite/docs/agents/local-setup.md).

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

- Add the real crates.io `gpui`; use the `gpui-pre` remap.
- Move network work onto the UI thread or make the store block on a request.
- Change the door contract without Warp Station in the same commit.
- Add a second markdown renderer or diff renderer; the kit owns both.
- Add a per-app build script or installer; the suite's `scripts/` owns those.
