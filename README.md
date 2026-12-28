# fx-microloop

<img src="docs/images/logo.svg" alt="microagent logo" width="128">

The **micro core** of fx-microharness (MICA): `fx-microloop`, the agent loop against an LLM API provider (OpenAI chat completions or Anthropic messages).

fx-microharness owns the human side (the REPL, gates, conversations, config) and spawns one core per conversation. This core runs that conversation's loop; microharness owns the record (its segment files), so the core writes no conversation file. The core builds its context from the entries `load` hands it, and sends back an entry for each reply, tool call and tool result. The other core is fx-microclaude's `fx-microclaude`, which drives Claude Code instead.

```
fx-microloop --conversation DIR --socket PATH [--session-log PATH]
```

- **Diagnostic log:** lines go to `$(user-state)/logs/fx-microloop/` and to stderr; the environment variable `FX_LOG_LEVEL` is trace, debug, info (the default), warning, error or critical; `FX_LOG_AGENT` is the address shown on each line; see [the technical design](docs/technical-design.md#logs)

- **Design docs:** [the functional design](docs/functional-design.md) (what the core does) and [the technical design](docs/technical-design.md) (how: the modules, the loops, the requests, and what a seatbelt around the core must allow)
- **stdin/stdout:** the core protocol (`microprotocol::core_wire`), one JSON object per line.
  - From microharness: `load`, `configure`, `submit`, `resend`, `append`, `compact`, `interrupt`, `yield`.
  - Back to microharness: `ready`, `ui` events, `tool_use`, `status`, `turn_end`, `fatal`, and the records: `entry`, `retract` (a message withdrawn from the context) and `compacted`.
  - `submit` may carry a `context`: the harness's environment lines (session, file, `now`, `cwd`), apart from the human's text, and an `origin` (`mail`, `harness` or `agent`; absent for a line the human typed). The model's message is built by `Submit::content` (`microprotocol::context::user_content_full`) from the whole `submit` (its `context`, `origin`, `direct_output`, `mail` and `instructions`), the rule `context::build` uses for a loaded entry: with a context, two text parts (the text, then the lines wrapped in `<turn-context>` ... `</turn-context>`, starting with a newline so the two never run together); for a `mail`, `harness` or unknown origin, one `<turn-context>` block with `[harness: TEXT]` as its first line and no block of the human's text; a submit without a context stays a plain string. The harness records the user entry (with its `context`), so a `resend` and a reload see the same message; the Anthropic and OpenAI-compatible adapters both pass the parts through.
  - `status` goes out after `configure` (a provider change), `append` and `compact`, in `ready` and `turn_end`, and mid-turn: one per model call, once its usage is known, with the context `percent` from that call's prompt tokens, so the percentage moves as a long turn runs and `turn_end` still carries the final one.
  - `ready` names the core protocol it speaks (`"protocol": CORE_PROTOCOL`, built with `core_wire::Ready::new`), so the harness can refuse a core that speaks another.
  - `ready` also claims `"features": ["instructions", "deferred-tools", "instructions-diff"]`:
    - `instructions`: every turn's content is built by `Submit::content`, so a submit's `instructions` and `mail` reach the model.
    - `deferred-tools`: `find-tools`' description is fixed, since the harness sends the deferred-tools list as a block.
    - `instructions-diff`: an edited instruction file arrives as a diff block, which reaches the model as written, on a turn (`Submit::content`) and on a load (`context::build`); the whole copy it applies to is earlier in the context.
  - `turn_end` carries `limit` when a usage limit (credit out, a spending cap) stopped the turn; its `outcome` stays `failed`.
- **usage log:** one row per model request, naming the agent, what started the turn and the cache lifetime, after the header line `{"format":"mica-usage-log","version":2}`, which the core writes when it starts a new log.
  - `cached_prompt_tokens` is what was read from the prompt cache. Anthropic rows also carry `cache_write_tokens`, what was written to it (billed above the base input price); other providers report no writes, and their rows have no such column.
- **compaction:** the summary request is the whole conversation, verbatim, with the summarise instruction appended (and the configured `compact_instructions` text, when set). So it starts with the last live request unchanged, and the provider's prompt cache serves it. Anthropic only finds a cache entry that an earlier request wrote at its end (its breakpoint), so a request cut short at the summarised part would miss the cache and pay to write it again.
- **tools:** MCP over the long-lived toolbox's Unix socket (`fx-microtoolbox --serve`). The toolbox token arrives in `MICA_TOOLBOX_TOKEN`. Each `tools/call` carries `_meta: {"mica/callId": id}`, and attachment names come back in `_meta["mica/attachments"]`. The core never sets a `tool_result` entry's `show` or `direct`: microharness adds both when it appends the entry. A `submit`'s `direct_output` copies go in the user message's turn-context block. The files are re-read at every request; one that is gone is sent as the text `[attachment NAME removed]`.
- **config:** none of its own. The provider (with its key), the system prompt and the compaction budget all come in `configure`. The core stays out of the config chain: it opens none of the tier files (`~$$/config.toml`, `~$$/config.local.toml`, `$$/config.toml`, `$$/config.local.toml`) or the credentials, and a test (`the_core_opens_no_config_file`) makes each one a tripwire through a session.
- **data:** none it reads. The conversation, its history and attachments arrive over the protocol, and the only file it keeps is the usage log, which it appends to and never reads back. So `fx-microloop --check-data` (fresh-install design, in fx-agents-arch's `docs/fresh-install-design.md`) has nothing to check: it prints nothing and exits 0, and the installer relies on that answer. There are no migrations and no old-format parsing; the usage log's own check belongs to its owner.
- **Anthropic prompt cache:** up to four breakpoints, `cache_control`: the system block, the first message's cache groups (at most `prompt-cache-points`, default 2, 0 marks none; none for a record with no marked piece) and the request's last block. The provider's `anthropic_cache_ttl` (`"5m"` or `"1h"`, passed through as given) goes in it as `ttl`; unset, there is no `ttl` and the API's default lifetime (5 minutes) holds.
- **Anthropic thinking:** the provider's `anthropic_thinking` goes out verbatim as the request's `thinking` (absent when unset). Summarized thinking shows as one dot per line; omitted thinking shows none.
  - A turn that thought keeps its blocks under `anthropic_content` on the assistant message, recorded in its entry's `native`: in stream order, with the `thinking` and `redacted_thinking` blocks verbatim and `tool_use` by id only.
  - The message also gets `thinking_prefix`, a fingerprint of the request's system prompt and tools. The API only accepts a thinking block back while that prefix is unchanged. So once it changes, the next request drops that turn's thinking and all thinking before it (only the oldest ever goes).
  - Compaction unbinds the kept tail, which has the same effect. OpenAI requests never carry either key.
- **tool search:** a tool the harness marks `mica/defer` (in its MCP `_meta`, with an optional `mica/when` line) is not loaded until the model finds it with `find-tools`, a tool of the core's own (never deferred, run in the core with no banner and no toolbox call; design in fx-microharness's `docs/tool-search-design.md`). With no tool marked, the request is byte-identical to one from before. See [docs/technical-design.md](docs/technical-design.md#tool-search).
- **shell commands in one block:** a run of consecutive `run-shell` calls is sent to the toolbox together (`mcp::call_many`), so the harness can run them side by side; every other call goes alone, in order. See [docs/technical-design.md](docs/technical-design.md#tool-calls-sent-together).
- **limits and retries:** a stall before any byte, or a per-minute `429` (after its `retry-after`), is retried once; a usage limit is not retried and ends the turn with `turn_end.limit`. See [docs/technical-design.md](docs/technical-design.md#usage-limits-and-rate-limits).
- **network:** model requests honour `HTTPS_PROXY`/`HTTP_PROXY` (and `NO_PROXY`). When the proxy refuses a tunnel, the core asks it why, so the api error names the host and the `[toolbox]` rule to add.
- **a model on a Unix socket (a test facility):** an `api-url` of `http+unix://<percent-encoded absolute socket path>/<request path>` sends the request as plain HTTP over that socket, with no TLS and no proxy, so the tests can serve their fake model on a socket and run in the sandbox. It is the build feature `unix-endpoint`, on in the tests and compiled out of every shipped build; see `docs/technical-design.md`.

See fx-microprotocol's `docs/core-protocol.md` and `docs/segment-format.md` for the wire specs, and fx-microharness's `docs/core-design.md` for the harness's side.


## Layout

The shared crates (`microprotocol`, `microprotocol-util`, and the dev-dependencies `microprotocol-sandbox` and `microprotocol-testkit`) live in fx-microprotocol and are git dependencies pinned to a tag of the checkout at `../fx-microprotocol/`, so this repo must sit in the fx-agents layout below. The protocol is fx-microprotocol's: a wire change starts there (macromail address `mitp`).

```
fx-agents/
  fx-microprotocol/  the shared crates: the protocol and the test kit
  fx-microharness/   the harness
  fx-microloop/      this repo
  fx-microclaude/    the claude core
  fx-microtoolbox/   the toolbox
```

The core builds into `tmp/target/` (set in `.cargo/config.toml`): `tmp/` always exists and is gitignored, so a sandboxed first build works and `cargo clean` leaves `tmp/` in place. microharness finds its cores as siblings of its own executable, so install every repo's binaries into the same directory (`~/.cargo/bin`). A development build is tested end to end by installing it (the `install-binaries` script) and running the installed `fx-microharness`; a release is installed from GitHub instead (see Releasing).


## Build and test

```bash
cargo build --offline
cargo test --offline
```

The tests that need a TCP listener (a proxy) run outside the sandbox (their names start `outside_`); the rest run inside it, with the fake model on a Unix socket, which needs the `unix-endpoint` feature (`docs/testing.md`; the two nextest profiles are `inside` and `outside`, so `cargo nextest run --profile inside --features microloop/unix-endpoint` runs inside the sandbox). The log tests read the event lines back through the log scheme's own subscriber, so they need no extra tools.

`.cargo/config.toml` also sets `xcrun_db` to `tmp/xcrun_db`, so `xcrun` keeps its cache inside the sandbox: sandboxed builds print no `couldn't create cache file` warnings and don't re-run `xcodebuild` uncached.


## Tests on GitHub

- **Started by hand:** Actions tab, "Run workflow" (`.github/workflows/ci.yml`); no push or pull request starts it
- **One macOS job** runs both nextest profiles, `inside` then `outside`, since a runner has no sandbox
- **The fx-microprotocol pin** is a local `file://` URL; the job maps it to the public fx-microprotocol repo with a git `insteadOf` rule


## Releasing

A release is: test (the release gate), commit, tag, push, publish, install. The steps are in the `ship` skill (`.microspace/skills/ship/SKILL.md`). The release gate has two modes: `quick` (the default, for daytime releases) runs plain nextest on the packages changed since the last `v*` tag, narrowed by an optional `filter`; `full` (only for the end-of-day regression run) runs the whole workspace under coverage with the line floor.

- **Publish:** once the tag is pushed, build `fx-microloop` in release mode and attach it to the tag's GitHub release with the `publish-release` tool. That way a laptop without the source can install it with `fx-agents-install`
- **Install:** right after publishing, install the published release with the `install-release` tool, so what is installed here is exactly what was published. `install-binaries` is for development builds only, never for a release
- **The asset:** `fx-microloop-<version>-aarch64-apple-darwin.tar.gz`, with the binary at the tarball's top level. It is built in `tmp/release/<version>/`, and `publish-release` adds a `SHA256SUMS`


## Backlog

The suite keeps one product backlog, in fx-agents-arch's `docs/product-backlog/`, where this repo's items are titled `[milo]`. New items, and changes to existing ones, go to `arch` by macromail (a title and a description); arch files them.
