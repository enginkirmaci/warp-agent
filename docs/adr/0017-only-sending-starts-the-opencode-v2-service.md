# Only sending or an explicit Start starts the opencode v2 service

_Status: accepted; supersedes ADR-0005's start rule. The no-stop rule of ADR-0004
remains._

ADR-0005 let an enabled `opencode-v2` start the shared service whenever it was
found stopped. Every request did so, including a model list read in the
background, so a service the person had stopped came back by itself.

Warp Agent now starts a stopped service only for:

- sending: a prompt or a command, creating the session a prompt goes to, and
  resuming an accepted prompt after a host restart;
- an explicit start: the Start button, or `harness start` on the door.

Everything else (catalogs, session lists, transcripts, MCP, renames, deletes)
attaches to a running service and otherwise answers that the service is stopped
and how to start it.

Considered options: starting on every request (ADR-0005), and never starting
without the Start button (a first message after a reboot would fail).

Consequences: after a reboot the OpenCode v2 catalogs come from the cache until
the first message or Start, and a chat's transcript cannot be read until then;
a stopped service stays stopped while Warp Agent is only open.
