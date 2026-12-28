//! One request/tool cycle against the model, its failure reports, and the tool
//! results (with attachment promotion) it appends to the conversation.
//!
//! microharness writes the conversation: each reply (with its calls) and each
//! final tool result goes to it as an `entry`, a withdrawn message as a
//! `retract`, and a compaction as `compacted`.
//!
//! A failure keeps the run: no failure path withdraws recorded turns except
//! the one unrecorded thing it owns (an empty or cut-off reply is never
//! appended, and only when it was the *first* reply does the user's message
//! go too). Mid-run the conversation ends in tool results the model has not
//! seen, which is a valid request as it stands, so a bare Enter resends
//! either way.

use std::sync::atomic::{AtomicBool, Ordering};

use microprotocol::core_wire::{Record, Status, Submit};
use microprotocol::entry::{Body, Entry, KIND_COMPACTION};
use microprotocol::limits::Limit;
use microprotocol_util::sessionlog::Level;
use microprotocol_util::sessionlog;
use microprotocol::ui_events::{Activity, Event, Severity, Voice};
use serde_json::{json, Map, Value};

use crate::api::{self, ApiError};
use crate::compaction::{self, Compacted};
use crate::{mcp, out, search, state, transcript};

/// microharness asked the running turn to end once its tool results are in (a
/// run-slash-command that re-points the conversation is waiting)
static YIELD: AtomicBool = AtomicBool::new(false);

pub fn request_yield() {
    YIELD.store(true, Ordering::SeqCst);
}

/// the live conversation and the last request's usage
#[derive(Default)]
pub struct Session {
    pub messages: Vec<Value>,
    pub last_usage: Map<String, Value>,
    /// the usage limit that ended the last run, for its `turn_end` (cleared when a run starts)
    pub limit: Option<Limit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    /// the model's plain-text answer ended the run
    Answered,
    /// a request or reply failed; the run so far is kept
    Failed,
    /// Ctrl-C while awaiting the model
    Interrupted,
    /// microharness asked the turn to end after its tool results (see `request_yield`)
    Yielded,
}

impl TurnEnd {
    /// nothing left for a bare Enter to resend
    pub fn settled(self) -> bool {
        matches!(self, TurnEnd::Answered | TurnEnd::Yielded)
    }

    /// the core protocol's name for it
    pub fn outcome(self) -> &'static str {
        match self {
            TurnEnd::Answered => "answered",
            TurnEnd::Failed => "failed",
            TurnEnd::Interrupted => "interrupted",
            TurnEnd::Yielded => "yielded",
        }
    }
}

/// the user message as the model gets it, from `microprotocol::context::user_content_full`
/// (the one rule, shared with `context::build`, which builds a loaded entry's; it also carries
/// the submit's direct output, mail and instruction files):
/// the text alone with no context; with one, two text parts (the text, then the
/// tagged lines) for the human's words or a starter's task, or one tagged block
/// with `[harness: TEXT]` first for a line of the harness's (`origin` `mail`,
/// `harness` or one this build does not know)
#[cfg(test)]
pub fn user_message(text: &str, context: Option<&str>, origin: Option<&str>) -> Value {
    user_message_for(&Submit { origin: origin.map(Into::into), ..Submit::new(text, context.unwrap_or_default()) })
}

/// the user message of a whole submit: every field (context, origin, direct output, mail,
/// instructions) goes in through the one builder, so the core cannot drift from the harness
pub fn user_message_for(sub: &Submit) -> Value {
    let mut message = json!({"role": "user", "content": sub.content()});
    let groups = microprotocol::context::cache_groups(&sub.instructions);
    if groups > 0 {
        message[crate::transcript::CACHE_GROUPS] = json!(groups);
    }
    message
}

#[cfg(test)]
pub fn submit(user: &str, context: Option<&str>, origin: Option<&str>, session: &mut Session) -> TurnEnd {
    submit_with(&Submit { origin: origin.map(Into::into), ..Submit::new(user, context.unwrap_or_default()) }, session)
}

/// a whole `submit` line
pub fn submit_with(sub: &Submit, session: &mut Session) -> TurnEnd {
    out::emit(Event::Title { activity: Activity::Working, step: None });
    state::set_trigger(sub.origin.as_deref());
    session.messages.push(user_message_for(sub));
    out::emit(Event::BlankLine); // a blank line after the user's text, before the model starts
    // compaction runs here, after the human has submitted --- never holding the prompt back
    if let Some(compacted) = compaction::compact(&session.messages, Some(&session.last_usage), false, true) {
        adopt(compacted, session);
    }
    run(session)
}

/// switch to a compacted context, then tell microharness (entries after this
/// belong to the next segment)
pub fn adopt(compacted: Compacted, session: &mut Session) {
    let Compacted { messages, summary, kept, pre_tokens, post_tokens, usage } = compacted;
    session.messages = messages;
    session.last_usage.clear(); // pre-compact usage overstates the shrunken conversation
    record(Record::Compacted { summary, kept, pre_tokens: Some(pre_tokens), post_tokens: Some(post_tokens), usage });
}

fn record(record: Record) {
    out::send(serde_json::to_value(&record).unwrap_or(Value::Null));
}

fn entry(body: &Body) {
    record(Record::Entry { entry: Entry::now(body) });
}

/// a reply and its calls, as entries, before any of the calls runs
fn record_reply(msg: &Value) {
    let text = match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(other) if crate::truthy(other) => microprotocol_util::pyfmt::py_str(other),
        _ => String::new(),
    };
    let calls: Vec<Value> = msg.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
    let native: Map<String, Value> = [api::ANTHROPIC_CONTENT, api::THINKING_PREFIX].into_iter()
        .filter_map(|k| msg.get(k).map(|v| (k.to_string(), v.clone()))).collect();
    entry(&Body::Assistant { text, calls: calls.len() as u64, native: (!native.is_empty()).then_some(native) });
    for tc in &calls {
        let raw = tc["function"]["arguments"].as_str().unwrap_or("");
        // arguments that do not parse go as {}, as the call is repaired to
        let arguments = serde_json::from_str::<Map<String, Value>>(raw).unwrap_or_default();
        entry(&Body::ToolCall { call_id: tc["id"].as_str().unwrap_or("").into(),
                                tool: tc["function"]["name"].as_str().unwrap_or("").into(), arguments });
    }
}

/// take back the human's message (or a `$$` run) the failed first reply
/// answered, so a retry is fresh; a compaction summary always stays
fn withdraw_last_user(messages: &mut Vec<Value>, reason: &str) {
    let Some(last) = messages.last().filter(|m| transcript::role(m) == "user" && transcript::kind(m) != KIND_COMPACTION) else {
        return;
    };
    let (kind, weight) = (transcript::kind(last).to_string(), transcript::weight(last));
    messages.pop();
    // a merged message stood for more than the one entry withdrawn: the rest
    // stays in the agent's context, before whatever comes next
    if let Some(previous) = messages.last_mut().filter(|m| weight > 1 && transcript::role(m) != "system") {
        let total = transcript::weight(previous) + weight - 1;
        transcript::set_weight(previous, total);
    }
    record(Record::Retract { kind, reason: reason.into() });
}

/// the conversation can go to the model as it stands
pub fn resendable(messages: &[Value]) -> bool {
    messages.last().is_some_and(|m| matches!(transcript::role(m), "user" | "tool"))
}

/// a stream that stopped for one of these mid-tool-call left the arguments cut off
const TRUNCATED_STOP_REASONS: [&str; 3] = ["error", "max_tokens", "length"];

fn truthy_key(m: &Value, key: &str) -> bool {
    m.get(key).is_some_and(crate::truthy)
}

/// the prompt's context percentage after a model call, so a long turn moves it
/// as it goes rather than only at `turn_end`: one per call, never per chunk
fn send_status(session: &Session) {
    let status = Status {
        percent: compaction::percent_used(&session.messages, &session.last_usage),
        resendable: resendable(&session.messages),
        ..Default::default()
    };
    out::send(json!({"type": "status", "status": status}));
}

/// one request/tool cycle, looping until the reply carries no further tool
/// calls. between exchanges the context budget is re-checked: a long run
/// compacts mid-flight instead of dying against the provider's context limit.
pub fn run(session: &mut Session) -> TurnEnd {
    YIELD.store(false, Ordering::SeqCst);
    session.limit = None;
    loop {
        let tools = mcp::tools();
        microprotocol_util::take_abort(); // a stale ^C must not cancel this request
        let resp = match api::send_to_model(&mut session.messages, Some(&tools), true) {
            Ok(r) => r,
            Err(ApiError::Interrupted) => {
                interrupted();
                return TurnEnd::Interrupted;
            }
            Err(ApiError::Failed(e)) => {
                api_error(&e, &session.messages);
                return TurnEnd::Failed;
            }
            Err(ApiError::Limited { message, limit }) => {
                api_error(&message, &session.messages);
                session.limit = Some(*limit);
                return TurnEnd::Failed;
            }
        };
        let msg = resp["choices"][0]["message"].clone();
        let stop_reason = resp.get("stop_reason").and_then(Value::as_str).unwrap_or("");
        if stop_reason == "error" && !truthy_key(&msg, "tool_calls") {
            stream_failed(&resp, &session.messages);
            return TurnEnd::Failed;
        }
        if !truthy_key(&msg, "content") && !truthy_key(&msg, "tool_calls") {
            refusal(&resp, &mut session.messages);
            return TurnEnd::Failed;
        }
        if truthy_key(&msg, "tool_calls") && TRUNCATED_STOP_REASONS.contains(&stop_reason) {
            truncated_mid_tool_call(&resp, &mut session.messages);
            return TurnEnd::Failed;
        }
        record_reply(&msg);
        session.messages.push(msg.clone());
        if let Some(Value::Object(usage)) = resp.get("usage") {
            session.last_usage.extend(usage.clone());
        }
        send_status(session);
        let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array).filter(|t| !t.is_empty()).cloned() else {
            let content = msg.get("content").map(microprotocol_util::pyfmt::py_str).unwrap_or_default();
            out::emit(Event::ActivityEvent { text: format!("AI: {content}"), narration: false, net: None }); // the event stream keeps the raw text
            return TurnEnd::Answered;
        };
        let results = tool_results(session, &tool_calls);
        session.messages.extend(results);
        if YIELD.swap(false, Ordering::SeqCst) {
            return TurnEnd::Yielded;
        }
        // mid-run budget check: only a REAL usage reading triggers; a failed
        // compaction never ends the turn
        if let Some(compacted) = compaction::compact(&session.messages, Some(&session.last_usage), false, false) {
            adopt(compacted, session);
        }
    }
}

/// what survives a failed request, and what a bare Enter will do with it
fn kept_note(messages: &[Value]) -> &'static str {
    match messages.last().map(transcript::role) {
        Some("user") => " --- your message is kept; press Enter to retry",
        Some("tool") => " --- the run so far is kept; press Enter to continue it",
        _ => "",
    }
}

/// the stream ended in an error with no tool call in flight: nothing ran, and a
/// partial answer already shown is NOT recorded
fn stream_failed(resp: &Value, messages: &[Value]) {
    let kind = resp.get("stop_details").and_then(|d| d.get("type")).filter(|t| crate::truthy(t))
        .map(microprotocol_util::pyfmt::py_str).unwrap_or_else(|| "api error".into());
    let event = if kind == "stream-truncated" { "stream-truncated" } else { "stream-error" };
    sessionlog::log(event, json!({"type": kind}));
    let where_ = if kind == "stream-truncated" { "cut off mid-stream".to_string() } else { format!("interrupted by an API error ({kind})") };
    notice(format!("[the model's reply was {where_}{}]", kept_note(messages)), Severity::Error);
}

fn interrupted() {
    sessionlog::log("interrupt", json!({"where": "awaiting the model"}));
    notice("[interrupted]".into(), Severity::Info);
}

fn api_error(e: &str, messages: &[Value]) {
    sessionlog::log_at(Level::Error, "api-error", json!({"error": crate::clip(e)}));
    notice(format!("[api error: {e}{}]", kept_note(messages)), Severity::Error);
}

/// an empty reply is never recorded; as the first reply to the user's message
/// it withdraws that message, so a retry is fresh
fn refusal(resp: &Value, messages: &mut Vec<Value>) {
    let details = resp.get("stop_details").cloned().unwrap_or(json!({}));
    let why = details.get("type").filter(|t| crate::truthy(t))
        .or_else(|| resp.get("stop_reason").filter(|r| crate::truthy(r)))
        .map(microprotocol_util::pyfmt::py_str).unwrap_or_else(|| "no content".into());
    let more: Vec<String> = details.as_object().map(|d| d.iter()
        .filter(|(k, v)| *k != "type" && crate::truthy(v))
        .map(|(k, v)| format!("{k}: {}", microprotocol_util::pyfmt::py_str(v))).collect()).unwrap_or_default();
    // the type and category only: the provider's explanation is free text
    sessionlog::log("refusal", json!({"reason": crate::clip(&why), "type": details.get("type"), "category": details.get("category")}));
    withdraw_last_user(messages, "the model produced no content");
    let more = if more.is_empty() { String::new() } else { format!(" ({})", more.join("; ")) };
    // nothing failed: the model chose to say nothing, and the session carries on
    notice(format!("[the model produced no content: {why}{more}{}]", kept_note(messages)), Severity::Warning);
}

/// a truncated stream mid-tool-call leaves incomplete JSON: dropped unfired
fn truncated_mid_tool_call(resp: &Value, messages: &mut Vec<Value>) {
    let why = resp.get("stop_reason").cloned().unwrap_or(Value::Null);
    let details = resp.get("stop_details").cloned().unwrap_or(json!({}));
    sessionlog::log("truncated-turn", json!({"reason": why, "type": details.get("type").cloned().unwrap_or(Value::Null)}));
    let kind = details.get("type").filter(|t| crate::truthy(t)).or(Some(&why).filter(|w| crate::truthy(w)))
        .map(microprotocol_util::pyfmt::py_str).unwrap_or_else(|| "api error".into());
    withdraw_last_user(messages, "the model's reply was cut off mid-tool-call");
    let note = kept_note(messages);
    notice(format!("[the model's reply was cut off mid-tool-call ({kind}) --- not saved{}]", if note.is_empty() { ", retry" } else { note }), Severity::Error);
}

/// one plain status line, separated from what came before it --- the failure
/// reports share the shape, so the emission does too
fn notice(text: String, severity: Severity) {
    out::emit(Event::Notice { text, voice: Voice::Plain, blank_after: false, separate: true, severity, net: None });
}

/// the one tool whose consecutive calls in a block go to the toolbox together,
/// so the harness can run them side by side
const RUN_SHELL: &str = "run-shell";

/// the arguments of one tool call as an object, or why they are not
fn parse_arguments(tc: &Value) -> Result<Map<String, Value>, String> {
    let raw = tc["function"]["arguments"].as_str().unwrap_or("");
    let raw = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(other) => Err(format!("expected a JSON object, got {}", microprotocol_util::pyfmt::type_name(&other))),
        Err(e) => Err(microprotocol_util::pyjson::json_error(raw, e)),
    }
}

fn tool_name(tc: &Value) -> String {
    tc["function"]["name"].as_str().unwrap_or("").to_string()
}

fn interrupted_outcome() -> mcp::Outcome {
    mcp::Outcome { text: "aborted by user (CTRL-C)".into(), attachments: Vec::new(), ok: false }
}

/// run each tool call through the toolbox. microharness logs the calls and
/// their results (it runs them); a call whose arguments do not parse never
/// leaves the core. A run of consecutive `run-shell` calls goes out together
/// (`mcp::call_many`); every other call goes alone, in order.
fn tool_results(session: &mut Session, tool_calls: &[Value]) -> Vec<Value> {
    let mut results = Vec::new();
    let mut index = 0;
    while index < tool_calls.len() {
        let tc = &tool_calls[index];
        let name = tool_name(tc);
        let id = tc.get("id").cloned().unwrap_or(json!(""));
        let args = match parse_arguments(tc) {
            Ok(a) => a,
            Err(e) => {
                // the model's bug, reported as data; repair the call in place first
                let content = format!("error: malformed tool-call arguments: {e}");
                sessionlog::log("tool-result", json!({"tool": name, "call_id": id, "bytes": content.len()}));
                repair_call(&mut session.messages, index);
                record_result(&id, &name, false, &content, &[]);
                results.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
                index += 1;
                continue;
            }
        };
        // the calls this step answers: one, or the run of `run-shell` calls from here
        let mut batch = vec![(id, name, args)];
        if batch[0].1 == RUN_SHELL {
            while let Some(next) = tool_calls.get(index + batch.len()).filter(|n| tool_name(n) == RUN_SHELL) {
                let Ok(args) = parse_arguments(next) else { break };
                batch.push((next.get("id").cloned().unwrap_or(json!("")), RUN_SHELL.to_string(), args));
            }
        }
        let outcomes: Vec<mcp::Outcome> = if batch[0].1 == search::FIND_TOOLS {
            // the core's own tool: no banner, no gate, no toolbox
            vec![search::run(&batch[0].2, &mcp::tools(), state::provider().protocol == "anthropic-messages")]
        } else {
            let calls: Vec<(String, Map<String, Value>, String)> = batch.iter()
                .map(|(id, name, args)| (name.clone(), args.clone(), id.as_str().unwrap_or("").to_string())).collect();
            for (name, _, call_id) in &calls {
                out::send(json!({"type": "tool_use", "id": call_id, "name": name}));
            }
            let answers = if calls.len() == 1 {
                vec![mcp::call(&calls[0].0, &calls[0].1, &calls[0].2)]
            } else {
                mcp::call_many(&calls)
            };
            answers.into_iter().map(|a| a.unwrap_or_else(|mcp::Interrupted| interrupted_outcome())).collect()
        };
        for ((id, name, _), outcome) in batch.iter().zip(outcomes) {
            record_result(id, name, outcome.ok, &outcome.text, &outcome.attachments);
            let mut message = json!({"role": "tool", "tool_call_id": id, "content": outcome.text});
            if !outcome.attachments.is_empty() {
                message["attachments"] = json!(outcome.attachments);
            }
            results.push(message);
        }
        index += batch.len();
    }
    results
}

/// a tool result, final: the text the model will see. The core sets neither `show` nor
/// `direct`: microharness adds both when it appends the entry
fn record_result(id: &Value, tool: &str, ok: bool, content: &str, attachments: &[String]) {
    entry(&Body::ToolResult { call_id: id.as_str().unwrap_or("").into(), tool: tool.into(), ok, content: content.into(),
                              attachments: attachments.to_vec(), show: None, direct: false });
}

/// normalize the index-th tool call of the last assistant turn (already recorded)
fn repair_call(messages: &mut [Value], index: usize) {
    if let Some(m) = messages.iter_mut().rev().find(|m| transcript::role(m) == "assistant") {
        if let Some(tc) = m.get_mut("tool_calls").and_then(|t| t.get_mut(index)) {
            api::normalize_tool_call(tc);
        }
    }
}

#[cfg(test)]
mod tests;
