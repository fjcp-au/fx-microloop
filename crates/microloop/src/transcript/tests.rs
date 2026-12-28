//! Loading the context from `load`'s entries: the shared context rule, then
//! the repairs for what a crash left, with the system prompt always the one
//! microharness configured and the agent's message count kept in `WEIGHT`.

use microprotocol::entry::Entry;
use serde_json::{json, Value};

use super::*;
use crate::testing::Core;

/// entries from JSON objects, numbered from 1 in order
fn entries(values: Value) -> Vec<Entry> {
    values.as_array().unwrap().iter().enumerate().map(|(i, v)| {
        let mut map = v.as_object().unwrap().clone();
        map.insert("seq".into(), json!(i + 1));
        map.insert("at".into(), json!("2026-10-31T10:00:00+11:00"));
        Entry(map)
    }).collect()
}

fn user(text: &str) -> Value {
    json!({"kind": "user", "text": text})
}

fn reply(text: &str, calls: u64) -> Value {
    json!({"kind": "assistant", "text": text, "calls": calls})
}

fn call(id: &str) -> Value {
    json!({"kind": "tool_call", "call_id": id, "tool": "t", "arguments": {"a": 1}})
}

fn result(id: &str) -> Value {
    json!({"kind": "tool_result", "call_id": id, "tool": "t", "ok": true, "content": "r"})
}

/// the loaded messages after the system prompt
fn loaded(values: Value) -> Vec<Value> {
    let messages = load(&entries(values));
    assert_eq!(messages[0], json!({"role": "system", "content": "S"}));
    messages[1..].to_vec()
}

#[test]
fn nothing_loaded_is_the_system_prompt_alone() {
    let _core = Core::new();
    assert_eq!(load(&[]), vec![json!({"role": "system", "content": "S"})]);
}

#[test]
fn entries_become_messages_marked_with_their_kind() {
    let _core = Core::new();
    let messages = loaded(json!([
        {"kind": "session", "mica": "1.57.0", "core": "micro", "provider": "p"},
        {"kind": "compaction", "summary": "before", "core": "micro", "kept": 0},
        user("hi"),
        {"kind": "shell", "command": "ls", "output": "a\n", "code": 0, "shared": true},
        {"kind": "shell", "command": "pwd", "output": "/\n", "code": 0},
        reply("", 1), call("c1"), result("c1"),
        reply("done", 0),
        user("withdrawn"),
        {"kind": "retract", "of": 10, "reason": "the model produced no content"},
    ]));
    assert_eq!(messages, vec![
        json!({"role": "user", "content": microprotocol::context::compaction_text("before"), KIND: "compaction"}),
        json!({"role": "user", "content": "hi"}),
        json!({"role": "user", "content": "$ ls\na", KIND: "shell"}),
        json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "t", "arguments": "{\"a\":1}"}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "r"}),
        json!({"role": "assistant", "content": "done"}),
    ]);
    assert_eq!(messages.iter().map(kind).collect::<Vec<_>>(), ["compaction", "user", "shell", "assistant", "tool", "assistant"]);
}

#[test]
fn a_dangling_tool_call_at_the_end_is_dropped_and_counted_before_it() {
    let _core = Core::new();
    let messages = loaded(json!([user("hi"), reply("", 2), call("c1"), call("c2"), result("c1")]));
    assert_eq!(messages, vec![json!({"role": "user", "content": "hi", WEIGHT: 3})]);
    assert_eq!(weight(&messages[0]), 3);
}

#[test]
fn an_unanswered_tool_call_mid_conversation_is_dropped_and_counted_after_it() {
    let _core = Core::new();
    let messages = loaded(json!([user("hi"), reply("", 1), call("c1"), user("again"), reply("ok", 0)]));
    assert_eq!(messages, vec![
        json!({"role": "user", "content": "hi"}),
        json!({"role": "user", "content": "again", WEIGHT: 2}),
        json!({"role": "assistant", "content": "ok"}),
    ]);
}

#[test]
fn nothing_left_to_count_against_drops_the_weight() {
    let _core = Core::new();
    assert!(loaded(json!([reply("", 1), call("c1")])).is_empty());
}

#[test]
fn an_answered_tool_call_stays() {
    let _core = Core::new();
    let messages = loaded(json!([user("hi"), reply("", 2), call("c1"), call("c2"), result("c2"), result("c1")]));
    assert_eq!(messages.len(), 4);
    assert!(messages.iter().all(|m| weight(m) == 1));
}

#[test]
fn empty_replies_merge_into_the_next_user_message_or_are_marked() {
    let _core = Core::new();
    let messages = loaded(json!([
        user("hi"), reply("", 0), reply("", 0),
        {"kind": "shell", "command": "ls", "output": "", "code": 0, "shared": true},
        reply("ok", 0), reply("", 0),
    ]));
    assert_eq!(messages, vec![
        json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": "(assistant produced no content)"}),
        json!({"role": "user", "content": "(assistant produced no content here)\n\n$ ls", KIND: "shell", WEIGHT: 2}),
        json!({"role": "assistant", "content": "ok"}),
        json!({"role": "assistant", "content": "(assistant produced no content)"}),
    ]);
}

#[test]
fn a_user_entry_with_a_context_loads_as_two_text_parts_and_one_without_as_a_string() {
    let _core = Core::new();
    let messages = loaded(json!([
        {"kind": "user", "text": "hi", "context": "[now: 1]"}, reply("ok", 0), user("plain"),
    ]));
    assert_eq!(messages[0], json!({"role": "user", "content": [
        {"type": "text", "text": "hi"}, {"type": "text", "text": "\n<turn-context>\n[now: 1]\n</turn-context>"}]}));
    assert_eq!(messages[2], json!({"role": "user", "content": "plain"}));
}

#[test]
fn an_entry_with_a_harness_origin_loads_as_one_tagged_block_and_an_agents_task_as_two_parts() {
    let _core = Core::new();
    let messages = loaded(json!([
        {"kind": "user", "text": "check your macromail", "context": "[now: 1]", "origin": "mail"}, reply("ok", 0),
        {"kind": "user", "text": "Carry on.", "context": "[now: 2]", "origin": "harness"}, reply("ok", 0),
        {"kind": "user", "text": "do it", "context": "[now: 3]", "origin": "agent"}, reply("ok", 0),
        {"kind": "user", "text": "old line", "origin": "mail"},
    ]));
    assert_eq!(messages[0], json!({"role": "user", "content": [
        {"type": "text", "text": "<turn-context>\n[harness: check your macromail]\n[now: 1]\n</turn-context>"}]}));
    assert_eq!(messages[2], json!({"role": "user", "content": [
        {"type": "text", "text": "<turn-context>\n[harness: Carry on.]\n[now: 2]\n</turn-context>"}]}));
    assert_eq!(messages[4], json!({"role": "user", "content": [
        {"type": "text", "text": "do it"}, {"type": "text", "text": "\n<turn-context>\n[now: 3]\n</turn-context>"}]}));
    assert_eq!(messages[6], json!({"role": "user", "content": "old line"})); // no context: the plain string, as before
}

#[test]
fn an_empty_reply_merges_its_note_into_the_first_text_part_of_a_user_message() {
    let _core = Core::new();
    let messages = loaded(json!([user("a"), reply("", 0), {"kind": "user", "text": "hi", "context": "[now: 1]"}]));
    assert_eq!(messages[1], json!({"role": "user", "content": [
        {"type": "text", "text": "(assistant produced no content here)\n\nhi"},
        {"type": "text", "text": "\n<turn-context>\n[now: 1]\n</turn-context>"}], WEIGHT: 2}));
}

#[test]
fn an_empty_reply_note_goes_in_its_own_part_before_a_harness_turns_tagged_block() {
    let _core = Core::new();
    let messages = loaded(json!([user("a"), reply("", 0),
        {"kind": "user", "text": "check your macromail", "context": "[now: 1]", "origin": "mail"}]));
    assert_eq!(messages[1], json!({"role": "user", "content": [
        {"type": "text", "text": "(assistant produced no content here)\n"},
        {"type": "text", "text": "<turn-context>\n[harness: check your macromail]\n[now: 1]\n</turn-context>"}], WEIGHT: 2}));
}

#[test]
fn a_kept_copys_thinking_is_unbound() {
    let _core = Core::new();
    let native = json!({"anthropic_content": [{"type": "thinking", "thinking": "t", "signature": "s"}], "thinking_prefix": "p"});
    let mut es = entries(json!([user("hi"), {"kind": "assistant", "text": "a", "native": native},
                                user("more"), {"kind": "assistant", "text": "b", "native": native}]));
    es[0] = es[0].as_kept();
    es[1] = es[1].as_kept();
    let messages = load(&es);
    assert_eq!(messages[2]["anthropic_content"], native["anthropic_content"]);
    assert!(messages[2].get(api::THINKING_PREFIX).is_none(), "{:#?}", messages[2]);
    assert_eq!(messages[4][api::THINKING_PREFIX], "p");
}

#[test]
fn weights_and_kinds_are_set_and_stripped() {
    let mut m = json!({"role": "user", "content": "x"});
    set_weight(&mut m, 3);
    assert_eq!(weight(&m), 3);
    set_weight(&mut m, 1);
    assert!(m.get(WEIGHT).is_none());
    m[KIND] = json!("shell");
    set_weight(&mut m, 2);
    let mut obj = m.as_object().unwrap().clone();
    strip(&mut obj);
    assert_eq!(Value::Object(obj), json!({"role": "user", "content": "x"}));
    assert_eq!(kind(&json!({"role": "tool"})), "tool");
}

#[test]
fn a_user_entry_with_marked_pieces_loads_with_its_cache_groups_and_an_old_one_without() {
    let _core = Core::new();
    let piece = |id: &str, mark: bool| json!({"id": id, "level": "user", "path": "p", "text": "t", "cache_point": mark});
    let marked = json!({"kind": "user", "text": "hi", "instructions": [piece("a", true), piece("b", false), piece("c", true)]});
    let old = json!({"kind": "user", "text": "hi", "instructions": [piece("a", false)]});
    let messages = loaded(json!([marked, reply("ok", 0), old]));
    assert_eq!(messages[0][CACHE_GROUPS], json!(2));
    assert_eq!(messages[2].get(CACHE_GROUPS), None);
    let mut stripped = messages[0].as_object().unwrap().clone();
    strip(&mut stripped);
    assert!(!stripped.contains_key(CACHE_GROUPS));
}
