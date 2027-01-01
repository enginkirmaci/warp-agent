# ADRs

Architecture decisions for warp-agent. The numbers are inherited from
warp-suite: the family's contract decisions stay there (the door protocol, the
`~/.warp` layout), so a gap in the series is expected and a new decision takes
the next free number in the family series.

| ADR | Decision | Status |
|---|---|---|
| [0002](0002-harness-support-is-compiled-in.md) | Harness support is compiled in | accepted |
| [0003](0003-opencode-v2-is-its-own-harness.md) | OpenCode v2 is its own harness | accepted |
| [0004](0004-opencode-v2-attaches-to-the-shared-service.md) | OpenCode v2 attaches to the shared service | accepted; superseded by 0005's start rule |
| [0005](0005-opencode-v2-may-start-the-shared-service.md) | OpenCode v2 may start the shared service | accepted; start rule superseded by 0017 |
| [0013](0013-the-alert-chime-lives-in-the-platform-kit.md) | The alert chime lives in the platform kit | accepted |
| [0014](0014-the-cli-owns-the-headless-host.md) | The CLI owns the headless host through a file lock and protocol-4 admission | superseded by 0015 |
| [0015](0015-the-cli-owns-the-runtime.md) | The CLI owns the runtime, the door speaks protocol 4, and the GUI attaches as a client | accepted; amended by 0016 |
| [0016](0016-run-files-are-the-record-and-sessions-can-be-revealed.md) | Run files are the record of runs, and the door can reveal a session | accepted |
| [0017](0017-only-sending-starts-the-opencode-v2-service.md) | Only sending or an explicit Start starts the opencode v2 service | accepted |

Write one when a choice is hard to reverse and someone later will ask why. An
accepted ADR is not edited: supersede it with a new one that says so.
