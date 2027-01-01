# Warp Agent

A desktop chat client for coding agents, backed by a headless runtime it shares
with the rest of the suite. The `warp-agent-cli` host supervises the harness
processes (one `opencode serve` per workspace) and attaches to an OpenCode v2
shared service; it owns the model catalogs, settings, durable sessions and
prompt runs, and the protocol-4 loopback door. The GPUI window attaches to that
host as a client; Warp Station and warp-flow use the same door.

The window has a shared tile grid of chats, streaming markdown replies, inline
permission and question cards, queued messages and per-chat worktrees. Chats
can run on OpenCode v1 or the attached OpenCode v2 service, and each chat can
run in its own git worktree.

Part of the [warp suite](https://github.com/enginkirmaci/warp-suite). Rust and
GPUI.

The install bundle, the per-app release assets and the app table are in
[warp-suite's README](https://github.com/enginkirmaci/warp-suite#the-suite).

![Warp Agent: a chat answering from the repository](docs/screenshots/chat.png)

## Run

```sh
cargo run            # debug build
cargo run --release  # release build (LTO, stripped)
```

The first build fetches GPUI (`gpui`, `gpui_platform`, `gpui-kit`) from
crates.io and the `warpui-kit-*` crates from the warp-suite git repository, and
takes a while. It needs the usual Wayland/Vulkan development packages.

The console companion `warp-agent-cli` is built from the same package, links
only the headless core and suite platform crates, and never launches the GUI.
It runs the headless host and diagnostics. See [docs/cli.md](docs/cli.md):

```sh
cargo run --locked --bin warp-agent-cli -- start --json
cargo run --locked --bin warp-agent-cli -- doctor --json
cargo run --locked --bin warp-agent-cli -- status
cargo run --locked --bin warp-agent-cli -- stop
```

Opening the window resolves `warp-agent-cli` beside the registered
`warp-agent` executable (the directory in `~/.warp/apps.json`; there is no
`PATH` or neighbour fallback), ensures the headless host, and attaches as its
one GUI client. A missing companion, spawn failure, old/unknown door owner,
auth refusal or timeout is a named startup error with no in-process fallback.
The host is a background lifetime: closing the window detaches the GUI and
leaves the runtime, its harness children and runtime-owned work running; use
`warp-agent-cli stop` to stop the host. A second GUI launch is refused
attachment, focuses the existing window and forwards its launch folders as
`open-workspace`.

Warp Agent needs a harness to talk to: `opencode` on your `PATH` (v1 is a
managed per-workspace server; `opencode-v2` attaches to a shared service). The
runtime works with no Warp Agent window open; Warp Station's wands/summaries
and warp-flow's step sessions reach the same host. Warp Agent's Flow sheet
remains an independent client of warp-flow's own door.

## What it does

- **Workspaces**: the sidebar lists folders; the runtime starts or attaches a
  harness for each workspace — several run at once. A built-in **General**
  workspace (shown as **Tasks** in the sidebar) leads the list.
- **A shared tile grid**: chats from different workspaces sit side by side, and
  switching workspaces never clears the grid.
- **Streaming replies** through the family's markdown renderer: headings,
  lists, fenced code with highlighting and a copy button, tables, quotes and
  links. Reasoning shows as collapsible *thinking* folds; tool calls as compact
  rows with expandable details and diffs.
- **Queued messages**: Enter while a turn runs queues the message (Steer / Edit
  / Remove), and it is sent when the session goes idle.
- **Permission cards** with Allow / Always / Deny and a runtime-owned
  auto-allow countdown that is quick during working hours and long at lunch and
  off hours. Questions always wait for a person.
- **Subagent runs at any depth**: a chat's `Tasks & agents` flyout shows its
  whole run tree, indented, each row with its status. A running run shows
  *Running* in the title bar's panel too, and Stop aborts that run alone. Every
  approval and question stays in the root chat of the lineage, so there is one
  place to answer; a card whose chat closes is re-parked and comes back when
  the chat reopens.
- **Worktree chats**: the composer's worktree toggle creates
  `<repo>/.worktrees/<slug>` (a flattened slug of the branch name) on the
  first send and runs the chat there, so the main checkout stays where its
  owner left it. The runtime accepts the worktree folder as the prompt
  workspace; the GUI's worktree kit owns the git rules. A tile's head names
  its repository and branch — `repo · branch` in a
  main checkout, `repo › worktree · branch` for a linked worktree.
- **Model, variant and agent pickers** fed by the runtime's catalogs, with a
  context-usage readout in the tile corner.
- **Durable runtime-owned work**: prompt runs are recorded under
  `~/.warp/agent/runs/` and runtime-owned turns recover after a
  `warp-agent-cli` restart. Hidden background runs stay out of chat lists;
  questions remain parked; harness sessions owned by another client such as
  warp-flow are preserved but never auto-continued.

## Where it keeps its files

| Path | Owner | What |
| --- | --- | --- |
| `~/.warp/agent/settings.json` | runtime host (single writer; GUI edits go through the door) | the versioned settings, including auto-allow and harness choices |
| `~/.warp/agent/ui.json` | GUI | window, layout/workspace presentation, pins and drafts |
| `~/.warp/agent/prompt_history.jsonl` | GUI | append-only composer ↑ prompt history (one JSON string per line, bounded) |
| `~/.warp/agent/cache/models.json` | runtime host | the versioned model catalog cache |
| `~/.warp/agent/runtime.json` | runtime host | versioned workspace/session index, ownership and managed children |
| `~/.warp/agent/runs/<run-id>.json` | runtime host | durable run record and the source of truth for runs/idempotency (compact JSON; only orphaned terminal runs are pruned after 30 days or 500 records; a live/pinned session's runs are never pruned) |
| `~/.warp/agent/ipc.port`, `ipc.token` | runtime host | the loopback protocol-4 door endpoint |
| `~/.warp/agent/instance.lock` | runtime host | the single-host OS lock (pid/version diagnostic) |
| `~/.warp/agent/start.lock` | CLI `start` | transient start-flight lock (one CLI starter spawns the host) |
| `~/.warp/agent/general/` | runtime host | the General workspace directory |
| `~/.warp/logs/` | suite | shared rolling logs (30 days; `serve` errors and panics included); never tokens, prompts or transcripts |

Settings, UI state, the model cache, runtime state and run files are versioned
JSON at the current schema. An unversioned, older-schema, newer-schema or non-object file is
unsupported: the reader logs it, reads defaults and leaves the file untouched;
there is no migration from an older layout and no old-schema importer. The
runtime owns and writes `settings.json`, `cache/models.json`, `runtime.json`,
`runs/` and the endpoint; the GUI writes only `ui.json` and
`prompt_history.jsonl` and reads runtime state through the door. `runtime.json`
no longer stores the derived run index or idempotency map: they are rebuilt from
the run files on load, and legacy keys are dropped on the next host start or
state write. Accepted active runs keep their prompt text for transcript
observation but drop attachments; terminal runs drop the prompt body entirely
and orphaned terminal runs are pruned after 30 days or 500 records (a run whose
session still exists in `runtime.json`, including every pinned session, is never
pruned). Prompt history lives in its own
append-only line-oriented log (not a versioned document), bounded to 100
entries, 8 KiB per entry and 128 KiB total.

The warp-agent door is a token-authenticated NDJSON server on `127.0.0.1`,
owned by the CLI host, at protocol 4. Warp Station and warp-flow are clients;
`open-workspace`, `new-chat` and `open-session` require an attached Warp Agent window and
otherwise answer `gui-required:`. Changing its commands, fields, file names or
location is a cross-app contract change: update the contract in
[warp-suite's README](https://github.com/enginkirmaci/warp-suite#cross-app-contracts)
and the clients in the same landing window. The full local contract is in
[docs/cli.md](docs/cli.md), [spec/SPEC-agent-ipc.md](spec/SPEC-agent-ipc.md)
and [docs/adr/0015-the-cli-owns-the-runtime.md](docs/adr/0015-the-cli-owns-the-runtime.md).

## License

GPL-3.0. See [LICENSE](LICENSE).
