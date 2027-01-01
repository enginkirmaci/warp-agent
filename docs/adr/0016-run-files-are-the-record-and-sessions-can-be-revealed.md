# Run files are the record of runs, and the door can reveal a session

_Status: accepted; amends ADR-0015, which stays in force for everything else.
Both changes were first written into ADR-0015 in place (2026-12-29 and
2027-01-01) and are recorded here instead._

**Runs.** `runs/<run-id>.json` is the single source of truth for durable runs.
`runtime.json` carries no run index and no idempotency map: both are rebuilt
from the run files on load, and terminal runs are pruned by age and count. Two
copies of one fact could disagree after a crash between their writes; one
cannot.

**Prompt history.** Besides `ui.json`, the GUI writes one more file, the
append-only and bounded `prompt_history.jsonl`. A new prompt then costs one
appended line instead of a rewrite of the whole window state.

**Revealing a session.** `open-session` joins `open-workspace` and `new-chat` as
a GUI-only door command, with the same `gui-required:`/`gui-disconnected:`
answers. It opens an existing session as a live tile and never changes its
ownership, so warp-flow can show a step's session without handing it to Warp
Agent. A session the host does not know, or keeps hidden, is `not-found:`.

Considered options: editing ADR-0015 (loses what was decided when), and letting
a revealed session be adopted (Warp Agent's recovery and queue would then act on
a turn warp-flow owns).

Consequences: loading reads every run file; a revealed tile of another app's
session is watched and answered from Warp Agent, but prompted only by its owner.
