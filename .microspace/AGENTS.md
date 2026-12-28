# Microspace-level instructions for AI agents

This microspace develops `fx-microloop`: the micro core of the 'fx-microharness' harness (MICA). It is the agent loop against an LLM API provider, spawned by fx-microharness once per conversation.

fx-microharness is ALSO the agent harness used to do work in this microspace.

Keep the two uses clear: this repo builds one *part* of the harness (the core binary), and the work here is *done with* the harness (the installed `fx-microharness` from its last release, which spawns the installed `fx-microloop`).

- The shared crates (`microprotocol`, `microprotocol-util`, and the dev-dependencies `microprotocol-sandbox` and `microprotocol-testkit`) are git dependencies pinned to a tag (see the workspace `Cargo.toml`) of the checkout at `../fx-microprotocol/` (this repo and fx-microprotocol both sit directly in `fx-agents/`); this repo cannot build without that checkout, and its tag, there. The protocol and its crates belong to fx-microprotocol (macromail address `mitp`), and their version is fx-microprotocol's: a wire change starts with `mitp`, never with an edit to those crates from here
- The core builds into `tmp/target/` (set in `.cargo/config.toml`); a development build is tested end to end by installing it (the global `install-binaries`, configured by `.microspace/install-binaries.toml`) and running the installed `fx-microharness`; a release is installed from its GitHub release with `install-release`, never with `install-binaries` (the `ship` skill); the shared global `release-gate` unsafe script (configured by `.microspace/release-gate.toml`) runs in `quick` mode (the default: plain nextest on the packages changed since the last `v*` tag, plus an optional `filter`) for daytime releases, and in `full` mode (the whole workspace under coverage) only when arch sends the regression run
- The tests are split in two nextest profiles by name (`docs/testing.md`): `inside` (the plain `release-gate`, inside the sandbox, no prompt: run it before a release) and `outside` (tests named `outside_...`, which need a loopback TCP listener, a proxy's; the fake model is on a Unix socket and runs inside the sandbox; `release-gate` with `unsandboxed: true`, behind the human's y/N: run it only for the end-of-day full run, or when the code under an outside test changed); name a new test that needs a listener `outside_...`, and keep every other test inside the sandbox
- The wire specs are in the fx-microprotocol repo (`docs/core-protocol.md`, `docs/segment-format.md`); the harness's side of the core design (spawning, gates, the cores' behaviour) is in the fx-microharness repo (`docs/core-design.md`, with front-end events in `docs/protocol.md`); read them there, outside this microspace, only with the human's say-so
- This repo has no product backlog of its own: the suite's one backlog lives in fx-agents-arch (`docs/product-backlog/`, this repo's items titled `[milo]`). To add an item or change one, send `arch` a macromail with a title and a description, and arch files it; never edit arch's backlog files yourself


## Releasing

- **Version:** `[workspace.package] version` in `$/Cargo.toml` (every crate inherits it); run `cargo build --workspace` after a bump so `Cargo.lock` follows
- **Binary to pack:** `fx-microloop` only, built with `cargo build --release --offline --locked --bin fx-microloop` into `tmp/target/release/`; the tarball is `fx-microloop-X.Y.Z-aarch64-apple-darwin.tar.gz` and lists only `./` and `./fx-microloop`
- **Gates:** `cargo clippy --workspace --all-targets`, then `release-gate` (config in `.microspace/release-gate.toml`); no GitHub CI
- **Feature-off check:** the gate always passes `--features microloop/unix-endpoint`, so it skips tests that exist only in a shipped build; run them by hand, sandboxed, with no `--features`: `cargo nextest run -p microloop --profile inside -E 'test(/unix::tests/) | test(/unix_refused_tests/)'`
- **Outside suite:** tests named `outside_...` run only with `release-gate` and `unsandboxed: true`; see `docs/testing.md`
- **Before a release:** `git status --ignored --short` lists nothing under `$/transfer/`
- **Install:** `install-release` after `publish-release`; never `install-binaries` for a release
- **Get latest:** the shared crates are git dependencies on `../fx-microprotocol/`; if a pull fails on a `microprotocol` tag, tell the human, never touch that checkout
- **Release builds:** `cargo install --git` cannot resolve the `../fx-microprotocol/` path dependencies, so a release is never built from its tag elsewhere
