# Dropping stale thinking blocks: investigation

Date: 2026-11-14. Question (from arch, backlog item "investigate dropping stale thinking"): can the micro core stop resending earlier turns' thinking blocks and their signatures, and what would it save? This is an investigation only: no code changed, no API calls made, no secrets read.


## Summary

- **Allowed:** the API lets a client omit thinking blocks from earlier turns, but only outside a running tool-use chain, and only as an oldest run (never a gap between two blocks that are kept).
- **Default on Sonnet 5.5 and Opus 5.5:** these are "keep all prior turns" models, so replayed thinking stays in context, is cached and is billed as input like any other history.
- **Size:** in the real Anthropic-provider conversations measured, earlier turns' thinking blocks are about a third of the characters of a replayed request (about 6% thinking text, about 27% to 30% signatures).
- **Proposal:** drop every thinking block (and its signature) from turns before the latest human message. Keep every block from the turn in progress. The saving is large; the cost is one cache re-write per human message and the loss of the model's own earlier reasoning.


## (a) What the API says today

Source: the Thinking page, `https://platform.claude.com/docs/en/build-with-claude/thinking` (sections "Preserving thinking blocks", "Thinking block preservation by model", "Thinking and prompt caching", "Thinking and the context window"), with the companion pages `thinking-tool-workflows` and `preserved-thinking`. The pages carry no revision date; they were fetched on 2026-11-14 and the quotes are from that fetch.

- **Must they be kept during a tool-use chain?** Yes.
  - "when you return tool results, you must pass the thinking blocks from the assistant message back to the API, complete and unmodified."
  - "Required: within a tool-use turn, pass thinking blocks back."
  - Dropping them there "loses the reasoning in them, even without an error".

- **Can earlier turns' blocks be dropped?** Yes.
  - "Recommended: across turns, pass everything back."
  - "Allowed: outside tool use, omit prior turns' thinking, but not a block between two that you keep."
  - "It is only strictly necessary to send back thinking blocks when using tools with thinking. Otherwise you can omit thinking blocks from previous turns, but not a block between two that you keep."

- **Are they stripped server-side?** It depends on the model.
  - "Keep all prior turns: Claude Opus 4.5 and later Opus models, Claude Sonnet 4.6 and later Sonnet models, Claude Haiku 5.5, ..." So Opus 5.5 and Sonnet 5.5 keep everything.
  - "Keep only the turn in progress (last-turn-only models): earlier Opus and Sonnet models, and all Haiku models through Claude Haiku 4.5. When you pass older thinking blocks back, the API strips them automatically."
  - "You don't need to prune old thinking yourself ... the API automatically filters them, keeps the blocks needed to preserve the model's reasoning, and bills input tokens only for the blocks actually shown to Claude."

- **Billed and cached as input?** Yes, on keep-all models.
  - "On models that keep all prior turns, previous thinking blocks remain in context, count toward the window, and are billed as input tokens like the rest of the conversation history."
  - "On keep-all models, budget your context window as if thinking were ordinary conversation history, because it is."
  - Cached thinking blocks "count as input tokens in your usage metrics when read from the cache ... even without explicit `cache_control` markers".

- **Prompt caching.** "A thinking block the API drops under any preserved-thinking condition changes the cached prefix from that block's position onward. Blocks passed back unchanged keep the cache intact." The same holds for a block the client omits.

- **Other levers.** The pages name "thinking block clearing" (context editing) as the way to override the default in either direction, server-side. Not evaluated here.

- **Related fact.** Thinking text can be summarised; billing is for the full thinking tokens generated, not the summary. That bears on output cost, not on replay.


## (b) What milo sends now

All in `crates/microloop/src/api.rs`:

- The Anthropic request builder keeps a thinking block, with its signature, on every earlier assistant turn. Each assistant message is stored with its original `anthropic_content`, and `anthropic_assistant(m, keep_thinking)` pushes a thinking block only when `keep_thinking` is true.
- The one case where it drops any: a thinking block is bound to the system prompt and tools it was made under (`THINKING_PREFIX`, `thinking_prefix(system, tools)`). The builder finds `stale`, the last turn made under a different prefix, and keeps thinking only on turns after it. Everything up to and including that turn is dropped, which is an oldest run, so it is valid.
- Compaction calls `unbind_thinking` on the kept tail. Switching provider removes `THINKING_PREFIX` and the Anthropic content.
- Thinking blocks never carry `cache_control`.

So today milo drops stale blocks only when the prefix changed; otherwise it replays every thinking block ever received.


## (c) Size

Method: read-only, on the arch repo's conversation segment files (`.microspace/convos/*/segments/*.jsonl`). Each `assistant` record is one request; the replayed history at that request is every earlier record. Characters counted: thinking text and signature from `native.anthropic_content`; everything else (user text, assistant text and tool-use blocks, tool calls, tool results) as JSON length. "Old" is thinking from before the latest human message, which is what the proposal drops. The measure resets at a compaction. Tokens are estimated by characters divided by 4 (a signature is base64 and probably tokenises worse, so this is a floor).

| Segment (arch repo)     | Requests | Replayed chars | Thinking text | Signature | Old text | Old signature |
| ----------------------- | -------: | -------------: | ------------: | --------: | -------: | ------------: |
| coord, 2026-11-13 22:01 |      222 |     72,671,567 |          6.4% |     27.6% |     6.2% |         26.5% |
| coord, 2026-11-13 23:56 |      154 |     35,712,946 |          7.0% |     32.2% |     6.4% |         29.9% |
| fix, 2026-11-14 08:51   |       54 |      4,371,370 |          6.7% |     33.2% |     5.4% |         26.5% |
| All three               |      430 |    112,755,883 |          6.6% |     29.3% |     6.2% |         27.6% |

- The percentages are shares of all characters summed over every request in the segment (the cost of replaying, not of one request).
- Earlier turns' thinking is about 34% of replayed characters: about 38M of 113M characters, about 89k characters (roughly 22k tokens at 4 characters per token) per request on average.
- This matches the overnight analysis, which put signatures at about 31%.
- A fourth segment (coord, 2026-11-09) was on a non-Anthropic provider and has no thinking blocks; it is left out.
- Caveat: these are the display logs, not the exact request bodies, so the totals are approximate. The shares are what matter.


## (d) Proposal

**Safe to drop:** every thinking block, with its signature, in every assistant message before the latest human message (a user message that is not a tool result). This is an oldest run, so it satisfies "not a block between two that you keep". It does not touch the turn in progress.

**Must keep:** all thinking blocks in the assistant messages after the latest human message, through the whole tool-use chain, unmodified. This includes the interleaved ones after each tool result.

**Interaction with the existing rule:** the existing `stale` logic is the same shape (drop an oldest run). The new rule is `keep_thinking = i > last_human_index`, combined with it by taking the later of the two boundaries.

**Prompt caching:**

- Dropping changes the cached prefix from the first dropped block onward, so the first request after the change is a cache miss from that point.
- With the rule above, the boundary moves once per human message. When a new human message arrives, the previous turn's thinking blocks go, so the prefix changes at the start of that turn's content: that turn (and what follows it) is re-written once to the cache (at the cache-write rate), and every earlier turn is stable from then on.
- Within a running tool-use chain nothing changes, so the cache keeps hitting as it does today.
- Net: a one-off re-write of one turn's worth of history per human message, against roughly a third fewer cached-read characters on every later request. The read rate is a tenth of the base rate, and it also frees context window. Exact break-even needs measured token counts with real cache rates, which this investigation did not do (it makes no API calls).
- A cheaper variant keeps the last N human turns' thinking, so the boundary moves more rarely; the saving shrinks accordingly.

**Risks:**

- **Tool-use continuation:** none if the turn in progress is untouched. The risk is a wrong boundary. A user message that carries only tool results must not count as a human message, and a resumed or replayed conversation must find the boundary the same way. Needs a test with a chain that spans a tool result and a resume.
- **Quality:** the docs recommend passing everything back across turns, and say preserving has "no negative effect on model performance". The model loses its own earlier reasoning (not the answers, which stay in the text). This is the one real cost; an A/B on a few real tasks would show whether it matters.
- **Signature validity:** nothing to worry about when dropping; a signature is only checked on blocks that are sent.
- **Compaction and provider switches:** already drop or unbind blocks; no new interaction.

**Next step if wanted:** a small change in `api.rs` to compute the boundary, a unit test around it, and a measurement of real cache write and read token counts before and after (the first needs the human's go-ahead, since milo 1.98.0 is waiting to be published).
