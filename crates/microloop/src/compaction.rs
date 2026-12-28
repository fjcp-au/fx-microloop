//! Context-budget enforcement: once the prompt crosses the threshold, the
//! older turns are replaced by one model-written summary. Compaction happens
//! between turns, never mid-tool-run --- a summary must not orphan a tool call.

use microprotocol_util::pyfmt::{char_len, dumps};
use serde_json::{json, Map, Value};

use microprotocol::entry::KIND_COMPACTION;
use microprotocol_util::sessionlog::Level;
use microprotocol_util::sessionlog;
use microprotocol::ui_events::{Event, Severity, Voice};

use crate::api::{self, ApiError};
use crate::{mcp, out, state, transcript};

const INSTRUCTION: &str = "This conversation is being continued with a limited context window. Summarize the conversation \
    above for handoff to the next instance of the assistant. Keep, tersely: the user's goals, decisions made, file paths \
    created or modified, commands run and their outcomes, errors and their resolutions, and anything still pending. Facts, \
    not prose. The most recent messages stay in the context verbatim after your summary, so cover them only briefly. \
    Output only the summary text.";

/// the summary instruction, with the configured text (`compact_instructions`) after a blank line;
/// unset or blank: the instruction alone
fn summary_prompt(extra: Option<&str>) -> String {
    match extra.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => format!("{INSTRUCTION}\n\n{text}"),
        None => INSTRUCTION.to_string(),
    }
}

fn compact_at() -> i64 {
    state::config().compact_at
}

fn keep_recent() -> usize {
    state::config().keep_recent
}

fn real_prompt_tokens(usage: Option<&Map<String, Value>>) -> Option<i64> {
    usage.and_then(|u| u.get("prompt_tokens")).and_then(Value::as_i64).filter(|n| *n != 0)
}

/// how far the conversation is toward the threshold, for {CONTEXT-USED}
pub fn percent_used(messages: &[Value], usage: &Map<String, Value>) -> i64 {
    let tokens = real_prompt_tokens(Some(usage)).unwrap_or_else(|| token_estimate(messages));
    (tokens * 100).div_euclid(compact_at().max(1))
}

/// a compaction that succeeded: the new context, and what microharness is told
#[derive(Debug, Clone, PartialEq)]
pub struct Compacted {
    /// the system prompt, the summary message, then the kept tail
    pub messages: Vec<Value>,
    pub summary: String,
    /// the agent's context messages behind the kept tail (see transcript::WEIGHT)
    pub kept: usize,
    pub pre_tokens: i64,
    pub post_tokens: i64,
    /// the summarising request's usage, as the wire's compaction record carries it
    pub usage: Option<microprotocol::core_wire::CompactionUsage>,
}

/// enforce the context budget: everything except the system prompt and the
/// recent tail becomes one summary message (tool-call pairs kept intact).
/// `force` skips the threshold (/compact-convo); with `estimate` false (the
/// mid-run seam) only a real usage reading may trigger. None = nothing done.
pub fn compact(messages: &[Value], usage: Option<&Map<String, Value>>, force: bool, estimate: bool) -> Option<Compacted> {
    let real = real_prompt_tokens(usage);
    let prompt_tokens = real.unwrap_or_else(|| token_estimate(messages));
    let keep = keep_recent();
    if !force && (prompt_tokens < compact_at() || messages.len() <= keep + 1) {
        return None;
    }
    if !estimate && real.is_none() {
        return None;
    }
    let split = messages.len().saturating_sub(keep).max(1);
    let mut head: Vec<Value> = messages.get(1..split).map(<[Value]>::to_vec).unwrap_or_default();
    let mut tail: Vec<Value> = messages[split.min(messages.len())..].to_vec();
    // never START the tail with an orphaned tool result, never END the head with an unpaired call
    while let Some(last) = head.last() {
        let tail_starts_tool = tail.first().is_some_and(|m| transcript::role(m) == "tool");
        if !(tail_starts_tool || last.get("tool_calls").is_some_and(crate::truthy)) {
            break;
        }
        let moved = head.pop().expect("non-empty head");
        tail.insert(0, moved);
    }
    out::emit(Event::Progress { text: "Compacting... ".into() });
    // the summary call is a fork of the live request: the WHOLE conversation, verbatim,
    // then the instruction appended (anthropic's guidance for compaction: copy the
    // parent's system/tools/model, append the fork's content at the end). The prompt
    // cache matches prefixes, and anthropic only finds an entry a prior request wrote
    // at its breakpoint (the end of that request), looking back at most 20 blocks: a
    // request cut at the head's end would miss the live entry and write the head anew
    // at the cache-write price. Sending everything costs the tail's few cached tokens
    // on providers that match any prefix (fireworks, z.ai)
    let mut request = messages.to_vec();
    request.push(json!({"role": "user", "content": summary_prompt(state::config().compact_instructions.as_deref())}));
    let tools = mcp::tools();
    let started = std::time::Instant::now();
    let resp = match api::send_to_model(&mut request, Some(&tools), false) {
        Ok(r) => r,
        Err(e) => {
            let reason = match e {
                ApiError::Interrupted => "interrupted (CTRL-C)".to_string(),
                ApiError::Failed(m) | ApiError::Limited { message: m, .. } => format!("RequestException: {m}"),
            };
            out::emit(Event::ProgressDone {
                text: format!("failed.\n[compaction failed: {reason} --- continuing uncompacted]"),
                blank_after: true,
            });
            out::emit(Event::ActivityEvent { text: format!("compaction failed: {reason}"), narration: false, net: None });
            sessionlog::log_at(Level::Error, "compaction-failed", json!({"reason": crate::clip(&reason)}));
            return None;
        }
    };
    let usage = resp.get("usage").and_then(|u| api::usage_summary(u, started.elapsed().as_secs_f64() * 1000.0));
    out::emit(Event::ProgressDone { text: "done.".into(), blank_after: false });
    let summary = resp["choices"][0]["message"].get("content").filter(|c| crate::truthy(c)).map(microprotocol_util::pyfmt::py_str)
        .unwrap_or_else(|| "(compaction produced no summary)".into());
    let summary_msg = json!({"role": "user", "content": microprotocol::context::compaction_text(&summary),
                             (transcript::KIND): KIND_COMPACTION});
    // the summary replaces what the tail's thinking was bound to
    api::unbind_thinking(&mut tail);
    let kept = tail.iter().map(transcript::weight).sum::<u64>() as usize;
    let mut compacted = vec![messages[0].clone(), summary_msg];
    compacted.extend(tail);
    let to_tokens = token_estimate(&compacted); // estimated: only the next call's usage is real
    let approx = if real.is_some() { "" } else { "~" };
    out::emit(Event::Notice {
        text: format!("[compacted: {approx}{prompt_tokens} -> ~{to_tokens} tokens]"),
        voice: Voice::Harness,
        blank_after: true, separate: true, severity: Severity::Info, net: None,
    });
    out::emit(Event::ActivityEvent { text: format!("compacted: {approx}{prompt_tokens} -> ~{to_tokens} tokens"),
                                       narration: false, net: None });
    sessionlog::log_at(Level::Info, "compaction", json!({"prompt_tokens": prompt_tokens, "to_tokens": to_tokens, "summary_bytes": summary.len(),
                                         "approximated": real.is_none()}));
    Some(Compacted { messages: compacted, summary, kept, pre_tokens: prompt_tokens, post_tokens: to_tokens, usage })
}

/// /compact-convo: the manual trigger --- always runs regardless of the threshold
pub fn compact_now(messages: &[Value]) -> Option<Compacted> {
    if messages.len() <= keep_recent() + 1 {
        out::emit(Event::Notice {
            text: format!("[nothing to compact: {} messages, keeping {} recent]", messages.len(), keep_recent()),
            voice: Voice::Harness,
            blank_after: false, separate: true, severity: Severity::Info, net: None,
        });
        return None;
    }
    compact(messages, None, true, true)
}

/// chars/4 over content and serialized tool calls --- when no usage is real
pub fn token_estimate(messages: &[Value]) -> i64 {
    let chars: usize = messages.iter().map(|m| {
        let content = match m.get("content") {
            Some(Value::String(s)) => char_len(s),
            Some(v) if crate::truthy(v) => char_len(&dumps(v)),
            _ => 0,
        };
        let calls = m.get("tool_calls").filter(|t| crate::truthy(t)).map(|t| char_len(&dumps(t))).unwrap_or(0);
        content + calls
    }).sum();
    (chars / 4) as i64
}

#[cfg(test)]
mod tests;
