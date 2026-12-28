//! The context: built from the segment's entries that microharness sends in
//! `load`, under the shared context rule, then repaired for what a crash or a
//! truncated stream left. The agent writes the segment; the core keeps no
//! conversation file.
//!
//! A message can carry private keys, never sent to a provider (`strip`):
//! - `WEIGHT`: how many of the agent's context messages it stands for when
//!   that is not one (a repair merged or dropped some), so `compacted.kept`
//!   counts what the agent counts
//! - `KIND`: the entry kind behind a message that is not a plain user one
//!   (`shell`, `compaction`)
//! - `CACHE_GROUPS`: the cache groups of a user message's instruction pieces,
//!   which the Anthropic request marks as cache points

use std::collections::HashMap;

use microprotocol::context;
use microprotocol::entry::{Entry, KIND_ASSISTANT, KIND_COMPACTION, KIND_SHELL, KIND_USER};
use serde_json::{json, Map, Value};

use crate::{api, state};

/// how many of the agent's context messages this one stands for, when not one
pub const WEIGHT: &str = "mica_context_messages";
/// the entry kind behind a message that is not a plain user, assistant or tool one
pub const KIND: &str = "mica_kind";

/// a first user message's count of cache groups (`context::cache_groups` of its record's
/// pieces), set when the message is built; the Anthropic request marks that many of its first blocks
pub const CACHE_GROUPS: &str = "mica_cache_groups";

/// the context from a segment's entries: the system prompt first, then the
/// messages, repaired
pub fn load(entries: &[Entry]) -> Vec<Value> {
    let mut entries = entries.to_vec();
    // a kept copy's thinking was bound to the context the summary replaced
    for e in entries.iter_mut().filter(|e| e.kept() && e.kind() == KIND_ASSISTANT) {
        if let Some(Value::Object(native)) = e.0.get_mut("native") {
            native.remove(api::THINKING_PREFIX);
        }
    }
    let kinds: HashMap<u64, &str> = entries.iter()
        .filter(|e| matches!(e.kind(), KIND_SHELL | KIND_COMPACTION))
        .filter_map(|e| Some((e.seq()?, e.kind())))
        .collect();
    let built = context::build(&entries);
    let groups: HashMap<u64, usize> = entries.iter()
        .filter(|e| e.kind() == KIND_USER)
        .filter_map(|e| Some((e.seq()?, context::cache_groups(&e.instructions()))))
        .filter(|(_, n)| *n > 0)
        .collect();
    let messages: Vec<Value> = built.messages.into_iter().zip(&built.sources).map(|(mut m, sources)| {
        if let Some(kind) = sources.iter().find_map(|s| kinds.get(s)) {
            m[KIND] = json!(kind);
        }
        if let Some(n) = sources.iter().find_map(|s| groups.get(s)) {
            m[CACHE_GROUPS] = json!(n);
        }
        m
    }).collect();
    // (a call's arguments are an object in its entry, so they always parse:
    // a cut-off call was recorded as {})
    let messages = merge_empty_replies(drop_unanswered_calls(messages));
    let mut context = vec![json!({"role": "system", "content": state::config().system_prompt})];
    context.extend(messages);
    context
}

/// drop each tool-call turn whose calls are not all answered by the results
/// right after it (a crash mid-run), with the partial results. What is dropped
/// still counts: its weight moves to the next message (or the last, at the end)
fn drop_unanswered_calls(messages: Vec<Value>) -> Vec<Value> {
    let mut kept: Vec<Value> = Vec::new();
    let mut carried = 0;
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        let results = messages[i + 1..].iter().take_while(|n| role(n) == "tool").count();
        if role(m) == "assistant" && truthy_key(m, "tool_calls") && !answered(m, &messages[i + 1..=i + results]) {
            carried += messages[i..=i + results].iter().map(weight).sum::<u64>();
            i += results + 1;
            continue;
        }
        let total = weight(m) + carried;
        let mut m = m.clone();
        set_weight(&mut m, total);
        carried = 0;
        kept.push(m);
        i += 1;
    }
    if let Some(last) = kept.last_mut() {
        let total = weight(last) + carried;
        set_weight(last, total);
    }
    kept
}

/// every call of `m` has a result among `results`
fn answered(m: &Value, results: &[Value]) -> bool {
    let ids: Vec<&Value> = results.iter().filter_map(|r| r.get("tool_call_id")).collect();
    m["tool_calls"].as_array().into_iter().flatten().all(|tc| ids.contains(&&tc["id"]))
}

/// an empty assistant turn converts to an empty text block the anthropic API
/// rejects with 400 --- merge it into the next turn, or mark it
fn merge_empty_replies(messages: Vec<Value>) -> Vec<Value> {
    let mut cleaned = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        if role(m) == "assistant" && !(truthy_key(m, "content") || truthy_key(m, "tool_calls")) {
            match messages.get(i + 1).filter(|n| role(n) == "user") {
                Some(next) => {
                    let mut merged = next.clone();
                    merged["content"] = with_empty_reply_note(next.get("content"));
                    set_weight(&mut merged, weight(m) + weight(next));
                    cleaned.push(merged);
                    i += 2;
                }
                None => {
                    let mut marked = m.clone();
                    marked["content"] = json!("(assistant produced no content)");
                    cleaned.push(marked);
                    i += 1;
                }
            }
        } else {
            cleaned.push(m.clone());
            i += 1;
        }
    }
    cleaned
}

/// a user message's content with the empty-reply note before it: a string
/// takes the note in front, parts take it in front of their first text part;
/// but a first part that is the harness's own `<turn-context>` block keeps its
/// start (the system prompt's mark of a harness turn), so the note goes in a
/// text part of its own before it
fn with_empty_reply_note(content: Option<&Value>) -> Value {
    const NOTE: &str = "(assistant produced no content here)\n\n";
    match content {
        Some(Value::Array(parts)) => {
            let mut parts = parts.clone();
            let first_text = parts.iter_mut().find(|p| p.get("type").and_then(Value::as_str) == Some("text"));
            match first_text {
                Some(part) if part["text"].as_str().is_some_and(|t| t.starts_with("<turn-context>")) =>
                    parts.insert(0, json!({"type": "text", "text": NOTE.trim_end_matches('\n').to_string() + "\n"})),
                Some(part) => part["text"] = json!(format!("{NOTE}{}", part["text"].as_str().unwrap_or(""))),
                None => parts.insert(0, json!({"type": "text", "text": NOTE.trim_end()})),
            }
            Value::Array(parts)
        }
        other => json!(format!("{NOTE}{}", other.map(microprotocol_util::pyfmt::py_str).unwrap_or_default())),
    }
}

pub fn role(m: &Value) -> &str {
    m.get("role").and_then(Value::as_str).unwrap_or("")
}

/// the entry kind behind a message: `KIND` if set, else the plain one for its role
pub fn kind(m: &Value) -> &str {
    m.get(KIND).and_then(Value::as_str).unwrap_or_else(|| role(m))
}

/// how many of the agent's context messages `m` stands for
pub fn weight(m: &Value) -> u64 {
    m.get(WEIGHT).and_then(Value::as_u64).unwrap_or(1)
}

pub fn set_weight(m: &mut Value, weight: u64) {
    if let Some(obj) = m.as_object_mut() {
        match weight {
            1 => obj.remove(WEIGHT),
            n => obj.insert(WEIGHT.into(), json!(n)),
        };
    }
}

/// the message with the core's private keys taken off, for a provider
pub fn strip(m: &mut Map<String, Value>) {
    m.remove(WEIGHT);
    m.remove(KIND);
    m.remove(CACHE_GROUPS);
}

fn truthy_key(m: &Value, key: &str) -> bool {
    m.get(key).is_some_and(crate::truthy)
}

#[cfg(test)]
mod tests;
