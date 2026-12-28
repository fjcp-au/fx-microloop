# Memory


- 2026-12-08: raw `cargo nextest` in the sandbox needs `TMPDIR="$MS/tmp"` (the fake-model socket under the default `$TMPDIR` is refused); `release-gate` handles it
- 2026-12-08: `release-gate` `filter` must be a nextest filterset (`test(/outside_/)`); `unsandboxed: true` runs the outside profile
- 2026-12-08: `publish-release` takes `assets` as a directory; pack the tarball with `tar --no-recursion ./ ./fx-microloop`
- 2026-12-08: the mail tools run sandboxed (never `unsandboxed`); on EPERM use `fx-macromail` via `run-shell` and tell arch/lead-arch
- 2026-12-08: the `Expecting value: line 1 column 2 (char 1)` flake of `test_send_to_model_anthropic_wraps_plain_text_last_message_for_breakpoint` (172900) failed once under full load, 9 of 9 passed quiet; cause unknown, text not in this repo
- 2026-12-08: a shared-crate fix (ureq-unix, 173333, on main a56308a) needs a milo release before mito's pin moves; release only on arch's word
- 2026-12-10: 2026-12-10: don't leave the main checkout on an item branch: miha's release-gate builds from ../fx-microloop, so a branch with a stale pin blocks it; switch back to main as soon as the work is pushed. A microprotocol pin bump may also need test-literal fixes (e.g. Instructions gained fields).
