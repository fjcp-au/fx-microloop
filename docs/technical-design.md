# fx-microloop technical design

The wire specs are in the fx-microprotocol repo: the core protocol and the proxy wire in `docs/core-protocol.md`, the conversation record in `docs/segment-format.md`. The core's place in the harness (spawning, gates, the cores' behaviour) is designed in the fx-microharness repo (`docs/core-design.md`), with its front-end events in `docs/protocol.md`. What the core does for its users is in [functional-design.md](functional-design.md); this doc covers how, and what is specific to this core.


## Architecture

- **The workspace:** `crates/microloop` (the `fx-microloop` binary) and `crates/ureq-unix` (the Unix-socket transport, for the tests); the shared crates (`microprotocol`, `microprotocol-util`, and the dev-dependencies `microprotocol-sandbox` and `microprotocol-testkit`) are git dependencies on a tag of fx-microprotocol
- **Threads:** the main thread runs the command loop and the turns; one thread reads stdin; each model request streams on a worker thread of its own; nothing else runs, and no process is spawned
- **The modules of `crates/microloop/src/`:**

  | Module          | What it does                                                                                                                     |
  | --------------- | -------------------------------------------------------------------------------------------------------------------------------- |
  | `main.rs`       | the command line, the stdin reader, and the command loop (`serve`): `load`, `configure`, `submit`, `resend`, `append`, `compact` |
  | `turn.rs`       | the turn loop (`run`), the records it sends, its failure notices, and the tool results (`tool_results`, `run-shell` batching)    |
  | `transcript.rs` | the context built from `load`'s entries, repaired; the private keys (`WEIGHT`, `KIND`) and `strip`                               |
  | `compaction.rs` | the budget check, the summary request, the kept tail, the token estimate and the context percentage                              |
  | `api.rs`        | the request bodies for both protocols, signing, the streaming worker, retries, the stream parsers, attachments, the usage log    |
  | `limit.rs`      | an HTTP error sorted into a usage limit, a rate or neither, and the `retry-after` wait                                           |
  | `search.rs`     | tool search: the deferred tools, `find-tools`, its BM25 search, and the per-request tool list                                    |
  | `mcp.rs`        | the MCP client over the toolbox socket: `connect`, `tools`, `call`, `call_many`, cancellation                                    |
  | `proxy.rs`      | asks the session proxy again after a refused `CONNECT`, to quote its reason                                                      |
  | `unix.rs`       | the `http+unix://` model URL, behind the `unix-endpoint` feature                                                                 |
  | `out.rs`        | the one output: core-protocol lines on stdout (`send`), UI events wrapped as `ui` (`emit`)                                       |
  | `state.rs`      | the `configure` payload (`CoreConfig`, behind a lock), the conversation dir and its `attachments/`                               |
  | `testing.rs`    | the test harness for an in-process core (tests only)                                                                             |


## The command loop

- **Start:** `main` parses the arguments, sets the conversation dir (`--session-log` is accepted and ignored, so an older microharness still starts the core), connects to the toolbox (a failure is a `fatal` line and exit 1), starts the stdin reader, then runs `serve`
- **The reader:** `interrupt` sets the abort flag and `yield` the yield flag at once, as a turn may be running; every other line queues for `serve`; a line that is not JSON is skipped; EOF ends the queue and so the core
- **`load`** (before the first `configure`) holds the entries; **the first `configure`** stores the config, builds the context from them (`transcript::load`) and sends `ready` (the last message's index, the `status`, and `CORE_PROTOCOL` through `core_wire::Ready::new`)
- **A later `configure`** is a provider change: the system message is replaced with the new system prompt, and a `status` goes out
- **`submit` and `resend`** run a turn and send its `turn_end` (`outcome`, `status`, and `limit` when a usage limit stopped it)
- **`append`** adds the harness's `$$` run as a user message of kind `shell`, marks the conversation pending and sends a `status`
- **`compact`** clears a stale ^C, compacts whatever the budget says (`compact_now`), and sends a `status`
- **`status`:** the context `percent`, and `resendable` (the last turn did not settle, or a message was appended, and the last message is a user or tool message)


## The turn loop

`turn::submit` adds the user message (`user_message`, below), compacts if the estimate or the last usage is over budget, then calls `turn::run`, which loops:

- **the request:** `mcp::tools()`, then `api::send_to_model` with the messages and tools
- **an error ends the turn,** with a notice that says what is kept (`kept_note`):
  - `Interrupted` ends it `interrupted`
  - `Failed` ends it `failed`, as `[api error: ...]`
  - `Limited` ends it `failed` and stores the limit for the `turn_end`
  - a stream that broke after its headers, or a reply cut off mid-tool-call (stop reason `error`, `max_tokens` or `length`), ends it `failed` and is not recorded
  - an empty reply or a refusal ends it `failed`; when it was the first reply of the run, the user message is withdrawn (`withdraw_last_user`, a `retract`; a compaction summary is never withdrawn, and a merged message's weight passes to the message before it)
- **a reply:** recorded (`record_reply`: an `assistant` entry, with `anthropic_content` and `thinking_prefix` in its `native`, then a `tool_call` entry per call, all before any call runs), added to the messages, its usage kept, and a `status` sent
- **no tool calls:** the turn ends `answered`
- **tool calls:** `tool_results` runs them (below) and adds the results; then a `yield` ends the turn `yielded`, or else the budget is checked again (only on a real usage reading, never an estimate) and the loop goes round
- **a failure keeps the run:** only the unrecorded reply (and, for a first reply, the user message) is dropped, so a resend continues from user or tool messages, which make a valid request


## The context from `load`

`transcript::load` builds the messages with `microprotocol::context::build` (the shared rule, so the core keeps no copy), then repairs what a crash or a truncated stream left:

- **an unanswered tool call** (an assistant message whose calls have no results) is dropped; its weight moves to the next message
- **an empty assistant reply** is merged into the next user message as the note `(assistant produced no content here)`; see [the turn's context lines](#the-turns-context-lines) for where it goes
- **the private keys,** never sent (`strip`):
  - `mica_context_messages` (`WEIGHT`): how many of the harness's context messages a message stands for, when not one, so `compacted.kept` counts what the harness counts
  - `mica_kind` (`KIND`): the entry kind behind a user message that is not a plain one (`shell`, `compaction`)


## Compaction

- **The budget:** `compact_at` (tokens) and `keep_recent` (messages) come from `configure`; the prompt size is the last request's `prompt_tokens`, or, when there is none, an estimate (serialised characters / 4)
- **When:** on `submit` (the estimate may trigger), between tool rounds (only a real reading may), and on `compact` (always, unless there are no more than `keep_recent` messages after the system prompt, which gives a notice)
- **The split:** the system prompt, the head, and the last `keep_recent` messages as the tail; messages move from the head to the tail until the tail starts with no tool result and the head ends with no tool call, so no call is orphaned
- **The request:** the whole conversation, verbatim, with `INSTRUCTION` appended as a user message (then a blank line and `compact_instructions`, when set: `summary_prompt`), and the same tools: a fork of the live request, so the prompt cache serves it (Anthropic finds an entry only at an earlier request's breakpoint)
- **The result:** the system prompt, the summary as a user message of kind `compaction` (`context::compaction_text`), then the tail with its thinking unbound (`unbind_thinking`); the usage reading is cleared, a `[compacted: N -> ~M tokens]` notice shows, and `compacted` goes to the harness with the summary, the kept weight and both token counts
- **A failure** (an error, a limit or ^C) shows `[compaction failed: ... --- continuing uncompacted]` and the turn goes on


## Model requests

- **The body** (`request_body`): every tool call's arguments are repaired in place to a JSON-object string (`normalize_tool_call`); the tools are planned by `search::plan`
  - **OpenAI chat completions:** the messages with the private keys and Anthropic's thinking keys stripped, `stream: true` with usage, `service_tier` and `reasoning_effort` when set; a tool result's attachments go in a user message after the run of results (images as `image_url`; a PDF is dropped on this path)
  - **Anthropic messages** (`anthropic_body`): the system prompt lifted to `system`; tool calls as `tool_use` blocks; a run of tool results merged into one user message (every `tool_result` first, then the attachment blocks); a `cache_control` breakpoint on the last block and one on the system block (covering tools and system; none when the system is empty), and `context::mark_cache_points` on the first user message's first blocks, as many as its `mica_cache_groups` and `CoreConfig.cache_points` allow (default 2, 0 none), with the provider's `anthropic_cache_ttl` as `ttl`; `thinking` from `anthropic_thinking`
- **The headers:** a `User-Agent` of the binary and its release, the provider's `headers`, `x-session-affinity` (a per-launch id) when `fireworks_session_affinity` is set, and `anthropic-version` unless the provider sets it
- **Thinking:** a turn that thought keeps its blocks in stream order as `anthropic_content`, and `thinking_prefix`, an FNV-1a hash of the request's system prompt and tools; a later request sends that thinking back only while the prefix still matches, and compaction unbinds the kept tail
- **Attachments:** up to `ATTACHMENT_MAX_RESULTS` names per tool result are lifted at every request from `attachments/` (resolved with `realpath`, kept inside it, within `ATTACHMENT_MAX_BYTES`, PNG, JPEG, GIF, WebP or PDF); a missing file is the text block `[attachment NAME removed]`, the same every request, so the cache holds
- **The image cap** (`ImageCap`, `attachment_plan`), on both wires:
  - Only the newest `max` images go in a request, 20 by default.
  - The images sent are counted over the whole conversation, after missing, too-big and unknown-type files are left out.
  - On anthropic-messages a PDF counts with the images. On openai-chat-completions PDFs are dropped, so images alone count.
  - With `n` over the cap, the oldest `block × ⌈(n − max) / block⌉` go as the text `[attachment NAME left out: older than the newest images]`. `block` is 10 by default.
  - So with the defaults, 21 images send 11, 30 send 20 and 31 send 11.
  - The cut depends on the count alone, so each request is rebuilt the same way, and the prompt cache breaks once per `block` new images.
  - An `/attachments drop` changes the count, and shifts the cut once.
  - The stand-in names the file, so the model can read it again with `read-binary`.
  - The files of left-out images are not read.
  - `state::image_cap()` gives the cap from the constants `IMAGE_CAP_MAX` (20) and `IMAGE_CAP_BLOCK` (10). They are not configurable: `CoreConfig` has no field for them.
- **The stream:** the worker thread sends what it reads over a channel (headers, chunks, ticks); `consume_openai` and `consume_anthropic` parse the stream into one OpenAI-shaped response, echoing the answer and the thinking to the front end as they come; ^C ends the read as interrupted
- **Retries:** `ATTEMPTS` is 2, one retry in all: a stall before any byte, a clean close or timeout, or a per-minute `429` (see [usage limits and rate limits](#usage-limits-and-rate-limits)); a hang-up during the write is not retried (see [a server that hangs up](#a-server-that-hangs-up-on-the-request))
- **After a reply:** the usage row is logged and a usage event shown


## Tools from the toolbox

- **The client** (`mcp.rs`): MCP over the toolbox's Unix socket, authenticated with `MICA_TOOLBOX_TOKEN`; the toolbox forwards each call to the harness, which shows it, gates it and runs it, so a call can block for as long as the human takes
- **`tools()`:** the toolbox's current list, with `mica/defer` and `mica/when` kept from `_meta`
- **A call** carries `_meta: {"mica/callId": id}`; the attachment names come back in `_meta["mica/attachments"]` and are stored on the tool message
  - the core files each `tool_result` entry with no `show` and no `direct`: microharness adds both when it appends the entry (`show` for the card, `direct` for a direct call that succeeded)
  - a `submit` line's `direct_output` (copies of the last turn's direct output) goes, with the line's `mail` and `instructions`, to `context::user_content_full`, which puts them in the user message's turn-context block
- **^C** sends `notifications/cancelled` for each open call, which ends as interrupted; a toolbox that hangs up fails the open calls as "the toolbox is gone"
- **`tool_results`** sends a `tool_use` event for each call, runs `find-tools` in the core, batches `run-shell` runs (below), and records each final result as a `tool_result` entry


## Logs

- **The usage log:** `usage-log.jsonl` in the harness's state dir, one row per request (`ts`, `session`, `agent` (from the config, null when none), `trigger` (the submit's `origin`, `human` when it has none), `cache_ttl` (Anthropic: the configured lifetime, `5m` by default; null for other protocols), `model`, `provider`, `service_tier`, the prompt, cached, completion, reasoning and total tokens, `cache_write_tokens` on Anthropic rows, Fireworks' time-to-first-token and processing headers, `latency_ms`, and `error`, set for a failed request), after the header `{"format":"mica-usage-log","version":2}`; created through a temp file hard-linked into place, appended, never read back
- **The diagnostic log:** `microprotocol-log` (`init` in `main.rs`), a line per event in `$(user-state)/logs/fx-microloop/`
  - **Environment:** `FX_LOG_LEVEL` (trace, debug, info, warning, error, critical; default info) and `FX_LOG_AGENT` (the agent's address, or its name; shown on each line); microharness (miha) sets them; there are no command-line flags for them
  - **Unknown level:** the core refuses to start, naming the value
  - **No log folder:** a missing or unwritable folder means no file; each failed write is ignored and the line still goes to stderr
  - **`init` fails:** only for a bad program name or a second subscriber; the core then logs to stderr alone
  - **Also on stderr:** every line, so miha's stderr tail has context
  - **At info:** start (version, conversation), the toolbox connection, requests failed and retried, stop
  - **At info, too:** a rejected request that the tool-search fallback then retries
  - **At warning and error:** a usage limit stopped a request (warning); a request failed (error)
  - **At critical:** the toolbox cannot be reached, so the core exits; a panic is logged by the library
  - **At debug:** each response received, with its latency
  - **Never logged:** secrets, tokens, the human's place; message and file contents only at debug or trace (none are logged today)
- **Event lines:** there is no session log file; `microprotocol_util::sessionlog` writes each event as a line of the log scheme, with the agent's address and its own level (design: arch's `2026-12-06-conversation-records-design.md`)
  - **Contents never:** a line carries sizes and figures, never message, tool, reply or thinking text; a request is one debug line (model, message count, bytes, and short hashes of `system` and `tools`); streamed deltas are not logged
  - **Outside text:** a provider's error text is cut to 2 KiB (`clip`); no token or place line is in any field
  - **Info:** `limit`, `compaction` (token counts and the summary's byte count)
  - **Warning:** `api-retry`
  - **Error:** `api-error`, `compaction-failed`
  - **Debug:** the rest (`request`, `response`, `tool-result` with its byte count, `tool-search-fallback`, `refusal`, `truncated-turn`, `stream-error`, `interrupt`)


## Seatbelt needs

What a seatbelt around fx-microloop must allow, for fx-microharness to build the profile from when it spawns the core inside one. The model is fx-microclaude's profile for Claude Code: network only to the session proxy and the toolbox socket, home unreadable but for what the core needs, writes denied but for its own files, everything else at seatbelt's default.


### Network

- **The session proxy:** `(allow network-outbound (remote ip "localhost:PORT"))`, and nothing else over TCP. Every model request goes through it (see [inference through the proxy](#inference-through-the-proxy))
- **The toolbox socket:** `(allow network-outbound (remote unix-socket (path-literal SOCKET)))` --- the `--socket` path; the core speaks MCP over it (`mcp.rs`) for every tool call
- **Nothing inbound:** the core listens on nothing
- **No DNS of its own:** with the proxy set, the core connects to the proxy's IP literal and sends the provider's host name in the `CONNECT`; the proxy resolves it


### Files

| Path                                                                                       | Access         | What for                                                                                                                                                                                                                                                                                                                |
| ------------------------------------------------------------------------------------------ | -------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| the `fx-microloop` executable (`~/.cargo/bin/fx-microloop`)                                | read, exec     | the core itself, when installed under home                                                                                                                                                                                                                                                                              |
| the state dir (`$XDG_STATE_HOME/fx-microharness/`, else `~/.local/state/fx-microharness/`) | read and write | `usage-log.jsonl`: appended per request; created, with its header, via a `usage-log.jsonl.PID.tmp` file hard-linked into place                                                                                                                                                                                          |
| `$(user-state)/logs/fx-microloop/`                                                         | read and write | the diagnostic log: the core creates, rotates and deletes its files there (`current.log` and the rotate lock); microharness creates the folder, since the cage cannot create `logs/`                                                                                                                                    |
| `<--conversation>/attachments/`                                                            | read           | attachment files lifted into requests (images, PDFs); resolved with `realpath` and kept inside that dir. A missing file (e.g. moved to `attachments/dropped/` by `/attachments drop`) is sent as a `[attachment NAME removed]` text block. The core writes nothing in the conversation dir: the harness owns the record |
| the toolbox socket's directory                                                             | read           | to reach the socket (as fx-microclaude allows it)                                                                                                                                                                                                                                                                       |
| home itself (`literal`)                                                                    | read           | path resolution, as fx-microclaude allows it                                                                                                                                                                                                                                                                            |
| `/dev`                                                                                     | write          | parity with fx-microclaude (`/dev/null`); the core opens nothing there itself                                                                                                                                                                                                                                           |

- **No other reads under home:** the core reads no config (it all comes in `configure`) and no credentials (the provider's key comes in `configure` too), and has no caches
- **No temp files:** nothing in the temp dir, and no working-dir writes; the core never changes or uses its cwd
- **Outside home, at seatbelt's default (allowed):** system libraries, the time zone (`/etc/localtime`, the zoneinfo database, for log timestamps), and what native-tls (Security.framework) uses to verify certificates: the system keychains under `/System/Library/Keychains/` and `/Library/Keychains/`, and the `trustd` and `cfprefsd` services over mach


### Processes

- **None:** the core spawns no process; it runs threads only (the stdin reader, one streaming worker per request)
- So the profile may deny `process-exec*` except the core's own executable (`sandbox-exec` execs it under the profile) and deny `process-fork`; fx-microclaude leaves both at the default, because Claude Code spawns its relay


### Environment

What the spawner sets or clears, and what the core reads:

- **Set** `HTTPS_PROXY` and `HTTP_PROXY` to `http://127.0.0.1:PORT`. An IP literal, so the core never has to resolve the proxy's name
- **Clear** `NO_PROXY`/`no_proxy` and `ALL_PROXY`/`all_proxy`, as fx-microclaude clears them for Claude: a `NO_PROXY` match sends the request direct, and the seatbelt then refuses it with a bare `Operation not permitted`
- **Keep** `HOME` and `XDG_STATE_HOME`: the core finds the state dir from them, so they must point where the profile allows writes
- **Keep** `MICA_TOOLBOX_TOKEN`: the toolbox token
- **Keep** `FX_LOG_LEVEL` and `FX_LOG_AGENT`: the log's level and the agent's address, set by microharness
- The core reads no other variable


### Inference through the proxy

- **Every provider honours the proxy variables:** both wire protocols (openai-chat-completions, anthropic-messages) go through one client, `api.rs::agent`. It takes the proxy for the request's URL from `microprotocol::net::proxy_for`: `https_proxy` for https URLs, `http_proxy` for http, then `all_proxy`, lowercase before uppercase, and `no_proxy` honoured
- **HTTPS providers** tunnel with `CONNECT host:443`. Once the tunnel is up, the proxy clears its read timeout and the upstream socket has none, so a stream may be silent for as long as the core allows: the core's own limits apply unchanged (10 s to connect to the proxy, 120 s of silence between bytes)
- **Plain-HTTP providers** (a local model server, say) go through the proxy's forwarding path. The reply is relayed as it arrives, one request per connection, with up to 300 s of upstream silence. The proxy reaches a loopback or private target only when a `[toolbox]` rule names it
- **The `[toolbox]` rules** must allow each configured provider's host and port, as they allow `api.anthropic.com` for the Claude core: the `api_url` host of every provider in use (for example `api.anthropic.com`, `api.fireworks.ai`, `api.openai.com`, port 443)


### A model on a Unix socket (a test facility)

- **Not a shipped feature:** it exists so the tests can serve the fake model on a socket and run inside the sandbox. Whether a release may take a socket endpoint is the human's decision; until then it is compiled out of every shipped build
- **The URL:** a provider's `api-url` of `http+unix://<socket>/<request path>` names a Unix socket: the socket's absolute path is percent-encoded in the authority (every byte but `A-Za-z0-9-._~` as `%XX`), e.g. `http+unix://%2Frun%2Fmodel.sock/v1/chat/completions`. A malformed one (a relative path, bad escapes, no socket) fails the request with a message naming the form
- **The request:** plain HTTP/1.1 for the path after the socket, `Host: localhost`, over the socket. No TLS and no proxy, whatever the proxy variables say; every `http` and `https` URL goes over TCP exactly as before
- **Off in every shipped build:** a socket can be any local service, so a build that does not mean to reach one must not be able to. The endpoint exists only with the cargo feature `unix-endpoint` (`crates/microloop`), which the tests switch on (the gate passes `--features microloop/unix-endpoint`); with it off the transport is not compiled, and an `http+unix://` URL fails the request with a message saying so (`unix.rs::route`, and the tests in `unix.rs` and `api/unix_refused_tests.rs`). The URL is the provider's `api-url`, which the user sets in config; nothing a model says reaches it
- **No redirects:** the redirect limit is zero, so a 3xx is no reply: it fails the request with `302 Found: redirected to <Location>, not followed` (ureq 2 followed redirects; failing loudly is the choice)
- **The tests:** the fake model is served on a socket, so they run inside the sandbox (`docs/testing.md`)
- **The transport is a crate of its own,** `crates/ureq-unix`: the URL form (`encode`, `split`), a ureq `Connector` and `Transport`, a resolver with nothing to resolve, and `agent(config, socket)`. Another repo may depend on it (a git dependency on this repo's tag) behind a feature of its own, with the same pinned ureq
- **The seatbelt:** a core run inside a seatbelt profile reaches only the session proxy and the toolbox socket, so a model socket outside the sandbox is reachable only where the profile allows that socket (a `[toolbox]` `unix-sockets` rule, in the harness's profile)
- **The pin:** ureq's `Connector` and `Transport` traits are in `ureq::unversioned`, which does not follow semver, so `Cargo.toml` pins ureq to an exact version; move the pin only after checking `crates/ureq-unix` against the new release


### The HTTP client

- **ureq 3,** pinned exactly (above); one agent per request, built in `api.rs::agent`: connect timeout 10 s, 120 s between bytes, no redirects, a status of 400 or more read as a response, the proxy the core chose (never the environment's)
- **An error status** reads `<code> <reason>: <body>`; the reason is the status's canonical phrase, no longer the server's own text (ureq 2 kept that), and the body, up to 500 characters, is quoted as before


### Usage limits and rate limits

- **What it is for:** an HTTP error is sorted by `limit.rs::classify` (the status code and the body's `error.type` and `error.code` first, the message text only where a provider gives nothing else) into a usage limit, a per-minute rate, or neither. The table is in fx-agents-arch's `docs/2026-11-26-limits-and-cold-resume-design.md`, and the wire in fx-microprotocol's `docs/limits.md`
- **The kinds:**

  | Reply                                                                               | Kind                    | The core                                                                    |
  | ----------------------------------------------------------------------------------- | ----------------------- | --------------------------------------------------------------------------- |
  | Anthropic `400`, `invalid_request_error`, "credit balance is too low"               | `credit` (with `topup`) | ends the turn with `turn_end.limit`; no reset                               |
  | Anthropic `400`, `invalid_request_error`, "reached your specified ... usage limits" | `cap`                   | the same, with `resets_at` when "regain access on DATE at HH:MM UTC" parses |
  | OpenRouter `402`; OpenAI `429` with `type` or `code` `insufficient_quota`           | `credit` (with `topup`) | the same; no reset                                                          |
  | Fireworks `412` saying "suspended" or "spending limit"                              | `credit` (with `topup`) | the same; no reset                                                          |
  | any other `429` (Anthropic `rate_limit_error`, OpenAI `rate_limit_exceeded`)        | none: a rate            | asked again, below                                                          |
  | `529`, `5xx`, every other status                                                    | none                    | fails as it always has                                                      |

- **A rate is retried:** the worker waits for the reply's `retry-after` (seconds; 5 s when it gives none or an HTTP date) and sends the request again, once (`ATTEMPTS`, shared with the stall retry: one retry in all), with the notice `[the provider rate-limited the request --- retrying in N s]`. A `retry-after` over 60 s is no per-minute limit and is not waited for; a second `429` fails as before. While it waits the worker ticks, so a Ctrl-C (the reader gone) stops it before the next request
- **A limit is not retried:** the request fails as `ApiError::Limited`, with the same `<code> <reason>: <body>` text as any failure. The turn ends `failed` (the message is kept, as ever) and the `turn_end` carries `limit`: `kind`, `provider` (the provider's name), `resets_at` only when known, `topup` for credit, and `message` (the provider's own words from the error body, shown and never parsed beyond the cap's reset). The log has a `limit` event (info) beside the `api-error`
- **Compaction:** a limit that stops a compaction request is reported as any failed compaction; only a turn's own request ends it with a `limit`


### A provider host no rule allows

- **HTTPS:** the proxy refuses the `CONNECT` with a `403` whose plain-text body names the rule to add. ureq collapses every refused `CONNECT` into a bare "CONNECT proxy failed" (`Error::ConnectProxyFailed`) and drops the body. So on that error the core sends the `CONNECT` once more itself (`proxy.rs`) and reads the reply. The request fails, not retried, as an api error naming the host and quoting the proxy:

  ```
  [api error: the proxy refused api.example.com:443 (403): denied by the sandbox network rules: no allow matches 'api.example.com' port 443 --- add { action = "allow", op = "network", host = "api.example.com", port = 443 } (or the subdomain wildcard "*.example.com" if appropriate) to a config.toml ([toolbox] rules) --- your message is kept; press Enter to retry]
  ```

  - The proxy's other refusals (a DNS-rebinding refusal, an unreachable upstream) give their reason phrase instead
  - If the proxy cannot be asked, the message falls back to ureq's error, still naming the host

- **Plain HTTP:** the `403` comes back as the response itself, so its body is already in the api error (`403 Forbidden: denied by the sandbox network rules: ...`)
- **No proxy at all:** the request is refused by the seatbelt with `Operation not permitted`, naming the URL. fx-microharness should refuse to spawn the core without a session proxy, as it does for the Claude core


### A server that hangs up on the request

- **The cause:** ureq writes the whole body before it reads any reply, and can't wait for `Expect: 100-continue`. A server (or a gateway such as Portkey) that refuses a large body early, with a `413`, and closes the connection makes the write fail with a broken pipe or a reset. The `413` itself is never read
- **What the core does:** a broken pipe or reset connection fails the request at once, without the usual retry (the same body would be refused again). A server that takes the whole body and closes without replying is still retried: ureq reports that as an aborted connection or an unexpected EOF, so neither is counted as a hang-up. The api error names the likely cause and the body's size, and points to `/attachments shrink <n>`:

  ```
  [api error: the server closed the connection before replying to the request (4.2 MB), probably because it is over the server's size limit; not retried. If the conversation carries a large image, `/attachments shrink <n>` makes it smaller (Broken pipe (os error 32)) --- your message is kept; press Enter to retry]
  ```

- A connection the server closes cleanly, after reading the whole request, is still retried once, as is a timeout


### Compared with fx-microclaude's profile

- **Same:** `(allow default)`, `(deny network*)` with the proxy port and the toolbox socket allowed, home unreadable but for named paths, writes denied but for named paths, `/dev` writable, the socket's directory readable
- **Dropped:** `~/.claude*`, `~/Library/Keychains`, the relay executable, the working dir and the temp dir --- the core uses none of them
- **Added:** the state dir (read and write) and the conversation's `attachments/` (read only)


### Live trials still needed

These need the host, with the drafted profile:

- [ ] A turn on each configured provider (anthropic-messages and openai-chat-completions). This confirms native-tls verifies certificates with home unreadable: Security.framework may want `~/Library/Keychains` or `~/Library/Preferences`. It also confirms `realpath` on `attachments/` works with the home ancestors denied (`file-read-metadata`)
- [ ] A long reply with a long thinking pause, through the proxy
- [ ] A provider host with no rule: the api error above
- [ ] First creation of the usage log, under the profile


## The turn's context lines

The harness sends a turn's environment lines (session, file, `now`, `cwd`) as `submit`'s `context`, apart from the human's text; it records the same string on the `user` entry.

- **in the context:** `turn::user_message_for(&Submit)` calls `Submit::content` (`microprotocol::context::user_content_full`), the function `context::build` uses for a loaded `user` entry's message, so a live submit and a reload give the same message and the core keeps no copy of the rule:
  - no context (an empty one is none): `content` is the plain string, whatever the origin, so conversations from before are unchanged
  - a context and no origin, or `agent` (a starter's task): two text parts, the text then `context::turn_context_text` (the lines wrapped in `<turn-context>` ... `</turn-context>`, starting with a newline)
  - a context and `mail`, `harness` or an origin this build does not know: one text part, the `<turn-context>` block with `[harness: TEXT]` as its first line; the model never reads the line as the human's words
  - `submit` reads `origin` from the command, beside `text` and `context`; the harness leaves it out for a line the human typed
  - a record made before mitp 5.17.0 loads with the new rendering (the record is not rewritten): one prompt-cache miss per conversation
- **gates:** the core has no gate replies or `hello` feature list (the harness owns the prompt and pause gates), so mitp's `GateReply::Unpause` needs nothing here
- **adapters:** the OpenAI-compatible body passes a message through as it is; the Anthropic body does too, and its cache breakpoints go on the system block, on the first message's group blocks (see above) and on the last block of the last message, the context block when that message has one
- **resend and reload:** the core records no user entry (the harness does), so a `resend` runs on the message already in the context, and `load` takes the parts from `context::build`
- **compaction:** the summary call is a fork of the whole context, parts included, and the kept messages stay verbatim, so a context is neither lost nor doubled; the token estimate counts a parts array by its serialised length
- **the empty-reply note:** an empty assistant turn merges a note into the next user message; with parts the note goes in front of the first text part, or, when that part is the `<turn-context>` block (a `mail` or `harness` turn), in a text part of its own before it, so the block still starts its part


## Tool search

The harness may mark a tool `mica/defer` in its `_meta` (with a `mica/when` line saying when to want it); the design is fx-microharness's `docs/tool-search-design.md`. The core's part is `src/search.rs`.

- **the flags:** `mcp::tools()` keeps the two `_meta` keys at the top level of a tool (nothing else of `_meta`), and only when present, so a tool with neither is exactly what it was; `search::plan` strips them again before any request goes out
- **no tool deferred:** `plan` returns the list as it is, so the request is byte-identical to one from before tool search (a test pins it); a core given no flags loads everything and offers no `find-tools`
- **`find-tools`:** the core's own client-side tool, never deferred, always last among the always-loaded tools; its description is the catalogue (`name: when`, grouped by MCP server, the rest as built-in; the `when` falls back to the description's first sentence, clipped); `turn::tool_results` runs it in the core, against the toolbox's current list, with no `tool_use` event, no gate and no toolbox call, and records the result as any other
- **the search:** BM25 over each deferred tool's name (weighted thrice), `when` (twice) and description, an exact name first, `limit` (default 5); a miss is plain text naming the groups and their counts, never an empty result
- **the stored result:** its first line is `found: a, b`, the names loaded; other providers also get the `when` lines and the definitions below it; a miss has no `found:` line
- **the loaded set is the history:** every name in the `found:` line of a `find-tools` result still in the messages (and still in the toolbox's list); nothing is stored, a reload gives the same set, and compaction, which drops the results, empties it
- **Anthropic:** every tool stays in `tools`, a deferred one with `defer_loading: true`, then `find-tools`; no beta header. A `find-tools` result goes out as `tool_reference` blocks and nothing else (text beside them is a 400), built from the stored names at request time, and only for names in this very request's `tools` (a reference to any other is a 400); a result whose names have all gone is plain text. The tools array never changes on a load, so `thinking_prefix` and the prompt cache are not disturbed
- **other providers:** the always-loaded tools, `find-tools`, then the found tools in the order found, so a load only appends to the array
- **the fallback:** a 400 or 422 naming `defer_loading` or `tool_reference` (a stale-reference error is not one) makes `send_to_model` log it, show a notice and resend once with every tool loaded and no `find-tools`; the core keeps that for the rest of the session


## Tool calls sent together

The harness runs the calls of one block in the order the core sends them, one at a time unless it can tell they may overlap; it can only tell if it has them all, so the core sends a run of shell commands together.

- **what goes together:** a run of consecutive `run-shell` calls in one assistant turn (and only those: not `run-shell` with `unsandboxed: true`, `shell-wait`, `find-tools` or any other tool; a call whose arguments do not parse ends the run and is answered in its place); every other call goes alone, in order; a run of one is an ordinary call
- **`mcp::call_many`:** `turn::tool_results` announces each `tool_use` first, as for a single call, then `mcp::call_many` writes every `tools/call` request, in call order, before it reads, and reads until each id is answered (replies may come in any order); the outcomes are given back in call order, and each is recorded as a result once the whole run is in
- **^C:** `notifications/cancelled` goes out for each id still open, those calls end as interrupted ("aborted by user (CTRL-C)"), and the replies already in stay as they are
- **a toolbox that hangs up:** the open calls fail as "the toolbox is gone", as for one call; an answered call keeps its answer


## Data and fresh install

The suite's fresh-install design (fx-agents-arch, `docs/fresh-install-design.md`) has each program that keeps data run `--check-data` and refuse to start on data it can't read. fx-microloop keeps none of that kind:

- **reads no data file:** the conversation, its history, the provider and its key, the system prompt and the compaction budget all arrive over the core protocol; it opens no config tier, credentials file or conversation segment (a test, `the_core_opens_no_config_file`, makes each a tripwire)
- **writes the usage log, never reads it:** it appends rows to `usage-log.jsonl`, creating the log with its header line when it is missing or empty; it parses no older row or header, so an old-format log never stops it
- **so `--check-data` answers at once with nothing and exit 0** (the installer runs it on every program and fails the install unless it answers), there is no startup refusal, and no migration or old-format code: the usage log's format check belongs to the program that reads it back
