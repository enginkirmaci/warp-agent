# Capability Map: Warp Agent Headless Runtime and CLI

Status: approved (2026-12-20)

| Module id | Responsibility | Depends on |
|---|---|---|
| `runtime-core` | UI-free agent runtime extracted from the desktop app: harness adapters and managed children (`opencode serve` per workspace, shared `dsh web`, attached services), model catalogs/cache, workspace/session/chat index, prompt turn execution and cancellation, permission/question plumbing, auto-allow scheduler, worktree support, versioned durable runtime state, and the single writer of runtime settings. | — |
| `turn-recovery` | Durable run journal and recovery for runtime-owned prompt turns: stable run identity, idempotent submission, adopting verified surviving harness children, reattaching or reconciling sessions, bounded same-session continuation, preserving parked asks, durable results, and the guard that externally owned harness sessions are never auto-continued. | `runtime-core` |
| `agent-ipc` | Local IPC contract and server relocated from the GUI to the CLI: `~/.warp/agent/ipc.*` ownership, protocol 4, framing/auth, headless command semantics, durable run submit/query/subscribe, GUI attachment/control channel, GUI-required errors, cross-app contract documentation and shared wire constants. | `runtime-core`, `turn-recovery` |
| `agent-cli` | `warp-agent-cli` binary and on-demand background host: single-owner admission, auto-start, `serve`/`start`/`stop`/`status`, full headless CLI commands (`models`, `run`, `runs`, `cancel`, workspace/chat, `doctor`), `--json`, stable exit codes, logs, packaging beside the GUI, and the client bootstrap contract. | `runtime-core`, `turn-recovery`, `agent-ipc` |
| `agent-app` | Warp Agent GUI as a first-class runtime client: attaches to the CLI and auto-starts it when needed, no embedded harnesses or door server, local UI state (`ui.json`, append-only `prompt_history.jsonl`, tiles, sidebar, drafts) remains in the GUI, recovered runtime-owned sessions are visible (hidden background runs stay hidden), settings are read/written through the runtime, GUI-only commands are served to attached callers, and the Flow sheet remains a client of warp-flow's own door. | `agent-ipc`, `agent-cli` |
| `station-client` | Warp Station switches to the CLI-hosted door and auto-starts `warp-agent-cli` for background AI work; launches/requires the GUI only for `open-workspace` and `new-chat`; preserves its own settings, UX and queued-run behavior. | `agent-ipc`, `agent-cli` |
| `flow-client` | warp-flow switches its agent door client to the CLI-hosted door, can auto-start the CLI headlessly for a step, preserves its own step ownership and all approval/question gates, and never relies on the CLI auto-continuing its harness sessions. | `agent-ipc`, `agent-cli` |

Build order: `runtime-core` → `turn-recovery` → `agent-ipc` → `agent-cli` → (`agent-app`, `station-client`, `flow-client`)

## Boundaries recorded at approval

- **Recovery ownership:** Only runtime-owned prompt turns (door `run-prompt`, CLI `run`, and chat prompts sent through the runtime) auto-resume. Harness sessions created by an external client (warp-flow's `harness create`/`send_prompt` path) are preserved and reconnectable but are never auto-continued by the runtime.
- **GUI-only commands:** `open-workspace` and `new-chat` require an attached Warp Agent GUI and return a named error without one. `run-prompt`, `harness`, `models`, `status`, `cancel`, `subscribe` and `ping` work without a GUI. Background commands never open the GUI implicitly.
- **Permissions and gates:** Existing auto-allow settings apply identically in the CLI runtime. Questions are never auto-answered. Warp Flow's step gates, Warp Station's flows, and every other app's own settings and stop points remain unchanged.
- **Lifecycle:** The CLI host starts on demand, stays in the background until explicitly stopped, and has no OS login service in V1.
- **Door:** The endpoint location stays `~/.warp/agent/ipc.*`; the CLI owns it, protocol 4 is used, all clients are updated together, and mixed old-GUI/new-CLI operation is unsupported.
- **State:** Workspace/session/run state is durable and owned by the runtime. `ui.json` remains GUI-owned. Settings and model cache have a single writer owned by the runtime.
- **Out of scope for V1:** OS autostart service, GUI-less `open-workspace`/`new-chat`, auto-continuing externally owned harness sessions, changing Flow/Station gates or settings, and old-format data import.
