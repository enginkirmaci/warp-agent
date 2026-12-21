# Warp Agent

A desktop chat client for coding agents. One `opencode serve` per workspace, a
shared tile grid of chats, streaming markdown replies, inline permission and
question cards, and per-chat message queues. Chats can also run on DeepSeek
Harness, and each chat can run in its own git worktree.

Part of the [warp suite](https://github.com/enginkirmaci/warp-suite). Rust and
GPUI.

The install bundle, the per-app release assets and the app table are in
[warp-suite's README](https://github.com/enginkirmaci/warp-suite#the-suite).

![Warp Agent: a DeepSeek Harness chat answering from the repository](docs/screenshots/chat.png)

## Run

```sh
cargo run            # debug build
cargo run --release  # release build (LTO, stripped)
```

The first build fetches GPUI from the zed git repository and takes a while. It
needs the usual Wayland/Vulkan development packages.

The console companion `warp-agent-cli` runs the headless host and diagnostics
without the UI. See [docs/cli.md](docs/cli.md):

```sh
cargo run --locked --bin warp-agent-cli -- start --json
cargo run --locked --bin warp-agent-cli -- doctor --json
cargo run --locked --bin warp-agent-cli -- stop
```

Warp Agent needs a harness to talk to: `opencode` on your `PATH`, or `dsh` for
DeepSeek Harness chats. The app works fully standalone; its door is the
warp-agent door, with Warp Station as its client.

## What it does

- **Workspaces**: the sidebar lists folders, and each spawns or attaches to its
  own `opencode serve` on a free port — several run at once. A built-in
  **General** workspace leads the list.
- **A shared tile grid**: chats from different workspaces sit side by side, and
  switching workspaces never clears the grid.
- **Streaming replies** through the family's markdown renderer: headings,
  lists, fenced code with highlighting and a copy button, tables, quotes and
  links. Reasoning shows as collapsible *thinking* folds; tool calls as compact
  rows with expandable details and diffs.
- **Queued messages**: Enter while a turn runs queues the message (Steer / Edit
  / Remove), and it is sent when the session goes idle.
- **Permission cards** with Allow / Always / Deny and an auto-allow countdown
  that is quick during working hours and long at lunch and off hours.
- **Subagent runs at any depth**: a chat's `Tasks & agents` flyout shows its
  whole run tree, indented, each row with its status. A running run shows
  *Running* in the title bar's panel too, and Stop aborts that run alone. Every
  approval and question stays in the root chat of the lineage, so there is one
  place to answer; a card whose chat closes is re-parked and comes back when
  the chat reopens.
- **Worktree chats**: the composer's worktree toggle creates
  `<repo>/.worktrees/<branch>` on the first send and runs the chat there, so
  the main checkout stays where its owner left it.
- **Model, variant and agent pickers** fed by every running server, with a
  context-usage readout in the tile corner.

## Where it keeps its files

| Path | What |
| --- | --- |
| `~/.warp/agent/settings.json` | the versioned settings |
| `~/.warp/agent/ui.json` | the window and layout state |
| `~/.warp/agent/cache/models.json` | the model catalog cache |
| `~/.warp/agent/ipc.port`, `ipc.token` | the loopback door endpoint |
| `~/.warp/agent/instance.lock` | the single-host OS lock (pid/version diagnostic) |
| `~/.warp/agent/start.lock` | transient start-flight lock (one CLI starter spawns the host) |
| `~/.warp/logs/` | the suite's shared rolling logs |

Settings, UI state and the model cache are versioned JSON at the current
schema. An unversioned, older-schema or non-object file is unsupported: the app
logs it, reads defaults and leaves the file untouched. These are the only
locations the app reads and writes; there is no migration from an older layout.

The warp-agent door is a token-authenticated NDJSON server on `127.0.0.1` that
Warp Station drives: `ping`, `open-workspace`, `new-chat`, `run-prompt`,
`cancel`, `models`, `status`, and the `harness`/`subscribe`/`unsubscribe`
namespace.
Changing its commands, fields, file names or location is a cross-app contract
change. A `run-prompt` answer carries the client's request id in `id` and the
door-minted run id in `run`; a client may cancel and filter with either.

## License

GPL-3.0. See [LICENSE](LICENSE).
