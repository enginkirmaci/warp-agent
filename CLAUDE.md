# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

@AGENTS.md

`AGENTS.md` above owns the invariants and contracts; `../warp-suite/AGENTS.md`
owns the suite-wide rules. This file adds only the commands and a code map. Put
new rules in `AGENTS.md`, not here.

## Commands

There is no `[workspace]` table, on purpose: a bare cargo command covers only
the `warp-agent` package, so the core crate needs `-p warp-agent-core`.

```sh
cargo build --locked --bins                                   # GUI and CLI
cargo run --locked --bin warp-agent-cli -- doctor --json      # read-only diagnostics

# one probe file, one test in it, one unit test
cargo test --locked --test titlebar_probe
cargo test --locked -p warp-agent-core --test door_gui gui_attach_is_exclusive
cargo test --locked -p warp-agent-core --lib <name_filter>
```

The full CI gate (Linux and Windows, `app-ci.yml` in warp-suite):

```sh
python3 scripts/version.py check
cargo fmt --all --check
cargo fmt --all --manifest-path crates/warp-agent-core/Cargo.toml --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets -p warp-agent-core -- -D warnings
cargo test --locked
cargo test --locked -p warp-agent-core
cargo build --locked --bins
```

- Cargo's "path override for crate `warpui-kit-*` has altered the original list
  of dependencies" warnings are expected with the local `.cargo/config.toml`.
- `cargo clean` deletes the `target` symlink to the shared suite cache, not the
  cache; `warp-installer setup` restores it.
- `cargo run` opens the real GUI against the real `~/.warp`, and uses the
  `warp-agent-cli` beside the *registered* `warp-agent` in `~/.warp/apps.json`,
  not necessarily the one just built. To run a core change live, build both
  binaries, register them with
  `warp-installer register --bundle target/debug`, and stop the old host with
  `warp-agent-cli stop` (a live host is reused). This changes the developer's
  installed setup and may interrupt their running agents, so ask first.

## Versions and commits

`.githooks/pre-commit` bumps PATCH on every commit and stages `version.toml`,
every `Cargo.toml` and every `Cargo.lock` in full, including unrelated edits to
them. Never edit versions by hand. `WARP_VERSION_SKIP=1` skips the bump for an
amend or rebase. `crates/warp-agent-core` has its own `Cargo.lock`: after a core
dependency change, refresh it with
`cargo update --workspace --manifest-path crates/warp-agent-core/Cargo.toml`.

## How a prompt flows

1. `src/ui/tile.rs` (composer) → `src/store/chat_flow.rs` →
   `src/store/runtime.rs` → `src/client.rs`, which sends `run-prompt` over the
   loopback door from its own OS thread.
2. `crates/warp-agent-core/src/door.rs` authenticates and parses, then routes
   to `RuntimeService` in `runtime/service.rs`. Payload shapes are in
   `protocol.rs`; raw `harness` calls are parsed in `harness/call.rs`.
3. The service stages the transition, and `runtime/journal.rs` writes it to disk
   **before** in-memory state or events change. Only then is the prompt sent
   through the `Harness` trait (`harness/interface.rs`) to `opencode.rs`
   (transport in `oc.rs`) or `opencode_v2.rs`.
4. The adapter's `HarnessEvent`s feed the turn tracker (`runtime/turns.rs`), the
   session index (`runtime/sessions.rs`) and asks (`runtime/permissions.rs`),
   then go out as door pushes.
5. The client delivers them in wire order to the store, which applies them in
   `store/runtime.rs` and `store/streaming.rs`; the views render from the store.

Policy is kept pure and apart from I/O, so test it there:
`recovery/reconcile.rs` decides, `harness/observation.rs` classifies transcript
evidence, `runtime/turns.rs` and `runtime/sessions.rs` fold events, and
`runtime/service.rs` performs the effects. None of them may branch on an adapter
id; a new harness is a descriptor in `harness/registry.rs` plus its adapter.

Several files run to thousands of lines (`runtime/service.rs`, `ui/tile.rs`,
`ui/window.rs`, `oc.rs`, both adapters, `store/mod.rs`, `store/runtime.rs`):
search for the symbol and read a range. Most modules open with a `//!` header
stating their contract.

## Where tests live

- `tests/*_probe.rs`: headless GPUI window, client and CLI probes, with fake
  hosts in `tests/client_support` and `tests/flow_support`.
- `crates/warp-agent-core/tests/`: runtime, door wire, recovery and adoption;
  the core's fake harnesses are in `src/harness/test_support.rs`.
- In probes, import GPUI names explicitly. A `gpui` glob import shadows std's
  `test` attribute and fails with "recursion limit reached while expanding
  `#[test]`".

## Design documents

`SPEC.md` indexes the module specs in `spec/`; decisions are in `docs/adr/`. An
accepted ADR is superseded by a new one, never edited, and ADR numbers are
shared with warp-suite, so gaps are expected.
