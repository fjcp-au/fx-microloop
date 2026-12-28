# fx-microloop functional design

What the micro core does, as its users see it. How it does it is in [technical-design.md](technical-design.md); the wire is fx-microprotocol's (`docs/core-protocol.md`, `docs/segment-format.md`), and the harness's side is fx-microharness's `docs/core-design.md`.


## What it is

- **The micro core of MICA:** `fx-microloop` runs one conversation's agent loop against an LLM API provider (OpenAI chat completions or Anthropic messages)
- **Spawned by fx-microharness,** once per conversation, and driven over the core protocol on stdin and stdout; the other core, fx-microclaude, drives Claude Code instead
- **Its users:**
  - **the harness,** which sends it commands and gets back events and records
  - **the human**, who sees its replies, notices and progress through the harness's front ends
  - **the model,** which gets the conversation, the tools and the turn's context as requests


## What it owns, and what it does not

- **The loop is the core's:** each turn's requests to the model, the streamed reply, the tool calls and their results, compaction, and the failure reports
- **The record is the harness's:** the core writes no conversation file; it builds its context from the entries `load` hands it, and sends back an `entry` for each reply, tool call and tool result, a `retract` for a message it withdraws, and `compacted` for a compaction
- **The config is the harness's:** the provider (with its key), the system prompt and the compaction budget all come in `configure`; the core opens no config tier and no credentials
- **The gates are the harness's:** every tool call goes to the toolbox, which hands it to the harness to show, gate and run; the core has no gate of its own
- **The only file it keeps** is the usage log, which it appends to and never reads


## A turn

- **Starting a turn:** `submit` brings the text, the turn's context lines and its origin; the core adds the user message, compacts first if the context is over budget, then runs the turn
- **The model's reply** streams to the front end as it comes (the thinking as one dot per line, then the answer)
- **Tool calls** are recorded before any of them runs, then run in order; a run of consecutive `run-shell` calls goes to the toolbox together, so the harness can run them side by side
- **The loop goes on** until a reply carries no tool call (`answered`)
- **Progress:** a `status` after each model call carries the context percentage, so it moves as a long turn runs; `turn_end` carries the final one


## The turn's context and its origin

- **The context lines** (session, file, `now`, `cwd`) reach the model in a `<turn-context>` block after the human's text, so the model can tell the two apart
- **A turn the human did not type** (a `mail` or `harness` origin, or one this build does not know) reaches the model as one `<turn-context>` block whose first line is `[harness: TEXT]`, never as the human's words
- **A live turn and a reloaded one** give the model the same message, as both come from the shared rule in fx-microprotocol


## When a turn goes wrong

- **Nothing recorded is lost:** a failure keeps the run; the notice says what is kept, and `resendable` tells the harness a bare Enter resends
  - **your message is kept; press Enter to retry,** when the request failed before any reply
  - **the run so far is kept; press Enter to continue it,** when it failed after tool results
- **An empty first reply** (or a refusal) withdraws the human's message with a `retract`, so a retry is fresh; a compaction summary always stays
- **A reply cut off mid-tool-call** is not saved
- **A stall or a hang-up** before any byte is retried once; a per-minute rate limit (`429`) is retried once after the provider's `retry-after`, with a notice
- **A usage limit** (credit out, a spending cap) is not retried: the turn ends `failed` with the limit in `turn_end.limit`, so the harness can say when it resets or that it needs a top-up
- **A host no sandbox rule allows:** the error names the host and the `[toolbox]` rule to add
- **A body too big for the server:** the error names its size and points to `/attachments shrink <n>`
- **A provider that does not take deferred tools:** the core says so, loads every tool and resends, for the rest of the session


## Interrupt, yield, resend and append

- **Interrupt (^C):** ends the model request or the tool calls in flight; the turn ends `interrupted`, with what was recorded kept
- **Yield:** the harness asks the running turn to end once its tool results are in (a slash command that re-points the conversation is waiting); the turn ends `yielded`
- **Resend:** runs the turn again on the conversation as it stands, after a failure, an interrupt or an append
- **Append:** a `$$` shell run the harness recorded joins the context as a user message, for the model to see on the next turn


## Compaction

- **When:** the prompt crosses the budget (`compact_at`), checked when a turn is submitted and between tool rounds of a long turn, never mid-tool-run; or when the human asks (`compact`)
- **What:** the older turns become one model-written summary, and the most recent (`keep_recent`) stay as they were
- **Added text:** `compact_instructions` from `configure`, when set, follows the instruction after a blank line
- **Cache-friendly:** the summary request is the whole conversation, with the instruction appended, so the provider's prompt cache serves it
- **A failed compaction** never ends the turn; with too little to compact, a notice says so


## Tools

- **From the toolbox:** the tools come over MCP from the long-lived toolbox; the core adds none but its own `find-tools`
- **Tool search:** a tool the harness marks deferred is not sent to the model until the model finds it with `find-tools`; with none marked, requests are as they were before tool search
- **Attachments:** a tool result may name files (images, PDFs) in the conversation's `attachments/`; the core sends them to the model with every request, and a file that has gone as `[attachment NAME removed]`


## Providers

- **Both protocols** take the same conversation: OpenAI chat completions and Anthropic messages
- **Anthropic extras:** prompt-cache breakpoints on the system prompt, the first message's cache groups and the last block (with the provider's cache lifetime; `prompt-cache-points` caps the group ones), and thinking, kept on the turn and sent back while the system prompt and tools are unchanged
- **OpenAI extras:** the provider's service tier and reasoning effort, when set
- **Per-provider headers,** and Fireworks' session affinity, when the provider's config asks for them
- **Through the session proxy:** every request honours the proxy variables, so the sandbox's network rules apply to the model too


## The usage log

- **One row per model request** in `usage-log.jsonl` (under the harness's state dir): the agent, what started the turn, the model and provider, the cache lifetime, tokens in and out, cache reads (and writes, for Anthropic), latency, and the error when a request failed
- **Never read back** by the core: its readers are other programs


## Command line

- **`fx-microloop --conversation DIR --socket PATH`:** the conversation's directory (for its `attachments/`) and the toolbox socket; the toolbox token comes in `MICA_TOOLBOX_TOKEN`
- **`--session-log PATH`:** optional and ignored, so an older microharness that still passes it starts the core; events go to the log scheme, as levelled lines without contents
- **`--version`:** the core's release, the shared crates' release and the core protocol it speaks
- **`--check-data`:** prints nothing and exits 0, as the core keeps no data it could fail to read


## What it does not do

- **No REPL, no front end, no gates:** those are the harness's
- **No config or credentials of its own,** and no conversation file
- **No processes:** it spawns nothing
- **No listening socket,** and no network but the session proxy and the toolbox socket
- **No model on a Unix socket in a shipped build:** that is a test facility, compiled out
