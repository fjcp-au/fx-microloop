//! Compaction: the threshold, the summary request, the tool-call-pair-
//! preserving cut, the manual compact, the mid-run seam and the token
//! estimate. The summary comes from the scripted fake model; the thresholds
//! from what microharness configured.

use serde_json::{json, Map, Value};

use super::*;
use crate::mcp::test_seam;
use crate::testing::{logged, Core};
use crate::turn::{self, Session, TurnEnd};

/// a core configured with this threshold and tail
fn world(compact_at: i64, keep_recent: usize) -> Core {
    let core = Core::new();
    core.configure(|c| {
        c.compact_at = compact_at;
        c.keep_recent = keep_recent;
    });
    core
}

fn usage(tokens: i64) -> Map<String, Value> {
    json!({"prompt_tokens": tokens}).as_object().cloned().unwrap()
}

fn session(messages: Value) -> Session {
    Session { messages: messages.as_array().cloned().unwrap_or_default(), last_usage: Map::new(), limit: None }
}

fn turn_msg(i: usize) -> Value {
    json!({"role": if i % 2 == 1 { "assistant" } else { "user" }, "content": format!("turn {i}")})
}

/// [system, turn 0 .. turn n-1]
fn conversation(n: usize) -> Vec<Value> {
    let mut messages = vec![json!({"role": "system", "content": "S"})];
    messages.extend((0..n).map(turn_msg));
    messages
}

fn tool_call(id: &str) -> Value {
    json!({"id": id, "function": {"name": "read-file", "arguments": "{\"path\": \"x.txt\"}"}})
}

#[test]
fn test_compact_noop_below_threshold() {
    let fx = world(1_000_000, 10);
    let messages = conversation(20);
    assert_eq!(compact(&messages, Some(&usage(500)), false, true), None); // nothing compacted
    assert!(fx.env.model.requests().is_empty());
}

#[test]
fn test_compact_failure_continues_uncompacted() {
    // both failure kinds: a request error, and ^C while awaiting the summary
    for interrupt in [false, true] {
        let fx = world(100, 4);
        fx.env.model.script(json!([{"status": 500}]));
        if interrupt {
            microprotocol_util::request_abort();
        }
        let messages = conversation(20);
        let ((result, out), events) = logged(|| crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true)));
        assert_eq!(result, None);
        let failed = events.iter().find(|e| e.kind == "compaction-failed").expect("a compaction-failed line");
        assert_eq!(failed.level, "error");
        assert!(out.contains("compaction failed"), "{out}");
        assert!(out.contains(if interrupt { "interrupted (CTRL-C)" } else { "RequestException" }), "{out}");
    }
}

#[test]
fn test_compact_replaces_head_with_summary() {
    let fx = world(100, 4);
    fx.env.model.script(json!([{"text": "THE SUMMARY"}]));
    let messages = conversation(20);
    let compacted = crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true)).0.unwrap();
    assert_eq!((compacted.summary.as_str(), compacted.kept, compacted.pre_tokens), ("THE SUMMARY", 4, 150));
    let result = compacted.messages;
    assert_eq!(result.len(), 1 + 1 + 4); // system, summary, recent tail
    assert_eq!(result[1]["mica_kind"], "compaction");
    assert_eq!(result[0], messages[0]); // system prompt kept verbatim
    assert!(result[1]["content"].as_str().unwrap().contains("THE SUMMARY") && result[1]["role"] == "user");
    assert_eq!(result[2..], messages[messages.len() - 4..]); // tail verbatim
    // the summary request: the whole conversation verbatim (a cached fork of the
    // live request), then the instruction appended as one user message
    let request = &fx.env.model.requests()[0]["body"]["messages"];
    let request = request.as_array().unwrap();
    assert_eq!(request.len(), 1 + 20 + 1); // system + every turn + instruction
    assert_eq!(&request[..21], &messages[..]);
    let prompt = request[21]["content"].as_str().unwrap();
    assert!(prompt.starts_with("This conversation is being continued") && prompt.contains("verbatim after your summary"),
            "{prompt}");
}

#[test]
fn the_configured_instructions_follow_the_summary_instruction() {
    let fx = world(100, 4);
    fx.env.model.script(json!([{"text": "S1"}, {"text": "S2"}]));
    fx.configure(|c| c.compact_instructions = Some("Keep the file index.".into()));
    let messages = conversation(20);
    crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true));
    fx.configure(|c| c.compact_instructions = Some("  ".into()));
    crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true));
    let requests = fx.env.model.requests();
    let last = |i: usize| requests[i]["body"]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
    assert_eq!(last(0), format!("{INSTRUCTION}\n\nKeep the file index."));
    assert_eq!(last(1), INSTRUCTION); // blank text: today's request
}

#[test]
fn test_compact_unbinds_the_tails_thinking() {
    let fx = world(100, 4);
    fx.env.model.script(json!([{"text": "THE SUMMARY"}]));
    let mut messages = conversation(20);
    let last = messages.len() - 1;
    messages[last]["anthropic_content"] = json!([{"type": "thinking", "thinking": "t", "signature": "s"}]);
    messages[last]["thinking_prefix"] = json!("0123456789abcdef");
    let result = crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true)).0.unwrap().messages;
    let kept = result.last().unwrap();
    assert!(kept.get("anthropic_content").is_some()); // the blocks stay in the transcript ...
    assert!(kept.get("thinking_prefix").is_none()); // ... but bound to nothing, so never sent again
}

#[test]
fn test_compact_keeps_tool_call_pairs_intact() {
    let fx = world(100, 2);
    fx.env.model.script(json!([{"text": "SUM"}]));
    let tool_msg = json!({"role": "tool", "tool_call_id": "t1", "content": "ok"});
    let assistant_call = json!({"role": "assistant", "tool_calls": [tool_call("t1")]});
    let mut messages = conversation(10);
    messages.extend([assistant_call.clone(), tool_msg.clone(), json!({"role": "user", "content": "thanks"})]);
    let result = crate::out::intercept(|| compact(&messages, Some(&usage(200)), false, true)).0.unwrap().messages;
    assert_ne!(result[2]["role"], "tool"); // the tail never opens with an orphaned tool message
    assert_eq!(result[2], assistant_call);
    assert_eq!(result[3], tool_msg);
    assert!(result[1]["role"] == "user" && result[1]["content"].as_str().unwrap().contains("SUM"));
}

#[test]
fn test_compact_moves_the_cut_before_a_tail_opening_tool_result() {
    let fx = world(100, 2);
    fx.env.model.script(json!([{"text": "SUM"}]));
    let mut messages = conversation(10);
    messages.extend([
        json!({"role": "assistant", "tool_calls": [tool_call("t1"), tool_call("t2")]}),
        json!({"role": "tool", "tool_call_id": "t1", "content": "a"}),
        json!({"role": "tool", "tool_call_id": "t2", "content": "b"}),
        json!({"role": "user", "content": "thanks"}),
    ]);
    let compacted = crate::out::intercept(|| compact(&messages, Some(&usage(200)), false, true)).0.unwrap();
    assert_eq!(compacted.kept, 4); // the cut moved back to keep the call with its results
    let result = compacted.messages;
    assert_ne!(result[2]["role"], "tool");
    assert!(!(result[2].get("tool_calls").is_some() && result[2]["role"] == "assistant" && result[3]["role"] != "tool"));
    let positions: Vec<usize> = result.iter().enumerate().filter(|(_, m)| m["role"] == "tool").map(|(i, _)| i).collect();
    assert!(positions.len() == 2 && positions[1] == positions[0] + 1, "{positions:?}");
}

#[test]
fn test_compact_handles_empty_summary_and_counts() {
    let fx = world(100, 2);
    fx.env.model.script(json!([{}]));
    let messages = conversation(10);
    let ((result, out), events) = logged(|| crate::out::intercept(|| compact(&messages, Some(&usage(200)), false, true)));
    let Compacted { messages: result, summary, kept, pre_tokens, post_tokens, .. } = result.unwrap();
    assert!(result[1]["content"].as_str().unwrap().contains("(compaction produced no summary)"));
    assert!(out.contains(&format!("compacted: 200 -> ~{post_tokens} tokens")), "{out}");
    assert_eq!((summary.as_str(), kept, pre_tokens), ("(compaction produced no summary)", 2, 200));
    assert_eq!(post_tokens, token_estimate(&result));
    let line = events.iter().find(|e| e.kind == "compaction").expect("a compaction line");
    assert_eq!(line.level, "info");
    assert_eq!(line.fields["summary_bytes"], "(compaction produced no summary)".len());
}

/// the summary and the messages it came from are in the conversation, never in a log line:
/// a turn context's place line would be in one of them
#[test]
fn the_compaction_line_holds_no_summary_text() {
    let fx = world(100, 4);
    fx.env.model.script(json!([{"text": "THE SUMMARY"}]));
    let mut messages = conversation(20);
    messages[2]["content"] = json!("turn 1 [place: Fitzroy, secret-key]");
    let (result, events) = logged(|| crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, true)).0);
    assert!(result.is_some());
    assert!(events.iter().any(|e| e.kind == "compaction"));
    for e in &events {
        for word in ["THE SUMMARY", "place:", "Fitzroy", "secret-key"] {
            assert!(!e.line.contains(word), "{word} in a log line: {}", e.line);
        }
    }
    drop(fx);
}

#[test]
fn test_force_compact_small_conversation_is_noop() {
    let fx = world(80_000, 10);
    let messages = conversation(5);
    let (result, out) = crate::out::intercept(|| compact_now(&messages));
    assert_eq!(result, None);
    assert!(out.contains("nothing to compact"), "{out}");
    assert!(fx.env.model.requests().is_empty());
}

#[test]
fn test_force_compact_always_compacts() {
    let fx = world(80_000, 4);
    fx.env.model.script(json!([{"text": "MANUAL"}]));
    let messages = conversation(20);
    let result = crate::out::intercept(|| compact_now(&messages)).0.unwrap().messages;
    assert_eq!(result.len(), 1 + 1 + 4);
    assert!(result[1]["content"].as_str().unwrap().contains("MANUAL"));
}

#[test]
fn test_force_compact_banner_estimates_not_threshold() {
    let fx = world(80_000, 4);
    fx.env.model.script(json!([{"text": "MANUAL"}]));
    let messages = conversation(20);
    let out = crate::out::intercept(|| compact_now(&messages)).1;
    assert!(out.contains(&format!("~{} -> ~", token_estimate(&messages))), "{out}"); // estimated, not the threshold echoed
    assert!(!out.contains("80000"), "{out}");
}

#[test]
fn test_compact_estimate_false_needs_real_usage() {
    let fx = world(1, 1); // any estimate crosses this
    let messages = conversation(10);
    assert_eq!(compact(&messages, Some(&Map::new()), false, false), None);
    assert_eq!(compact(&messages, None, false, false), None);
    assert_eq!(compact(&messages, Some(&usage(0)), false, false), None); // a zero reading is no reading
    assert!(fx.env.model.requests().is_empty());
}

#[test]
fn test_compact_estimate_false_still_triggers_on_real_usage() {
    let fx = world(100, 4);
    fx.env.model.script(json!([{"text": "MIDRUN"}]));
    let messages = conversation(20);
    let result = crate::out::intercept(|| compact(&messages, Some(&usage(150)), false, false)).0.unwrap().messages;
    assert_eq!(result.len(), 1 + 1 + 4);
    assert!(result[1]["content"].as_str().unwrap().contains("MIDRUN"));
}

/// a run whose first reply calls a tool (the fake toolbox answers it), so the
/// seam sits between two requests
fn tool_turn(fx: &Core, summary: Value) -> (TurnEnd, String, Vec<Value>) {
    let _toolbox = test_seam::install(vec![], |name, _| Ok((format!("error: unknown tool '{name}'"), Vec::new())));
    fx.env.model.script(json!([{"tools": [{"id": "t1", "name": "teleport", "args": {}}]}, summary, {"text": "hello!"}]));
    let mut s = session(json!([{"role": "system", "content": "S"}, {"role": "user", "content": "go on"}]));
    let (end, out) = crate::out::intercept(|| turn::run(&mut s));
    let bodies = fx.env.model.requests().iter().map(|r| r["body"]["messages"].clone()).collect();
    (end, out, bodies)
}

fn roles(messages: &Value) -> Vec<String> {
    messages.as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap_or("").to_string()).collect()
}

#[test]
fn test_turn_compacts_mid_run_above_the_threshold() {
    // the fake model reports 100 prompt tokens: at the threshold the seam compacts
    let fx = world(100, 1);
    let (end, out, requests) = tool_turn(&fx, json!({"text": "MIDRUN SUMMARY"}));
    assert_eq!(end, TurnEnd::Answered);
    assert!(out.contains("compacted: 100 -> ~"), "{out}");
    assert_eq!(requests.len(), 3);
    // call 2: the summary request is the conversation so far (a cached fork), instruction last
    let summary_req = requests[1].as_array().unwrap();
    assert_eq!(roles(&requests[1]), vec!["system", "user", "assistant", "tool", "user"]);
    assert_eq!(summary_req[..2], requests[0].as_array().unwrap()[..]); // the first call's request, as its prefix
    assert!(summary_req.last().and_then(|m| m["content"].as_str()).unwrap_or("").starts_with("This conversation is being continued"));
    let second = &requests[2];
    assert_eq!(roles(second), vec!["system", "user", "assistant", "tool"]);
    assert!(second[1]["content"].as_str().unwrap().contains("MIDRUN SUMMARY")); // the summary leads
    assert!(second[3]["content"].as_str().unwrap().contains("teleport")); // the tail: the call and its result
}

#[test]
fn test_turn_skips_the_seam_below_the_threshold() {
    let fx = world(1000, 1);
    let (end, out, requests) = tool_turn(&fx, json!({"text": "hello!"}));
    assert_eq!(end, TurnEnd::Answered);
    assert!(!out.contains("compacted"), "{out}");
    assert_eq!(requests.len(), 2);
    assert_eq!(roles(&requests[1]), vec!["system", "user", "assistant", "tool"]); // untouched
}

#[test]
fn test_turn_failed_mid_run_compaction_continues_uncompacted() {
    let fx = world(100, 1);
    let (end, out, requests) = tool_turn(&fx, json!({"status": 529}));
    assert_eq!(end, TurnEnd::Answered);
    assert!(out.contains("compaction failed"), "{out}");
    assert_eq!(requests.len(), 3); // the run's two requests, plus the failed summary call between them
    assert_eq!(roles(&requests[2]), vec!["system", "user", "assistant", "tool"]); // uncompacted
}

#[test]
fn test_submit_compacts_after_the_human_submits() {
    // the submit-time check (estimate allowed) runs before the request goes out
    let fx = world(100, 1);
    fx.env.model.script(json!([{"text": "EARLY SUMMARY"}, {"text": "answer"}]));
    let mut s = session(json!([{"role": "system", "content": "S"}, {"role": "user", "content": "one"},
                               {"role": "assistant", "content": "two"}]));
    s.last_usage = usage(500);
    let end = crate::out::intercept(|| turn::submit("three", None, None, &mut s)).0;
    assert_eq!(end, TurnEnd::Answered);
    let requests = fx.env.model.requests();
    assert_eq!(roles(&requests[1]["body"]["messages"]), vec!["system", "user", "user"]);
    assert!(requests[1]["body"]["messages"][1]["content"].as_str().unwrap().contains("EARLY SUMMARY"));
    assert!(s.last_usage.get("prompt_tokens").is_some()); // the answer's usage, not the stale 500
}

// --- the summary request reads the live request's cache (anthropic) -------------------

/// the core pointed at the fake model's anthropic endpoint
fn on_anthropic(fx: &Core) {
    let url = fx.env.model.url("anthropic");
    fx.set(|p| {
        p.protocol = "anthropic-messages".into();
        p.auth = "x-api-key".into();
        p.api_url = url;
    });
}

/// a request's messages as the cache sees their content: no breakpoint marks,
/// and a string content as the one text block it stands for
fn as_cached(messages: &[Value]) -> Vec<Value> {
    messages.iter().map(|m| {
        let blocks = match &m["content"] {
            Value::String(s) => json!([{"type": "text", "text": s}]),
            Value::Array(blocks) => Value::Array(blocks.iter().map(|b| {
                let mut b = b.clone();
                b.as_object_mut().map(|o| o.remove("cache_control"));
                b
            }).collect()),
            other => other.clone(),
        };
        json!({"role": m["role"], "content": blocks})
    }).collect()
}

/// anthropic writes a cache entry only at a request's breakpoint (its last
/// block) and a later request finds it only within 20 blocks back of its own:
/// the summary request must carry the live request whole, its breakpoint near
fn assert_reads_the_live_cache(live: &Value, summary: &Value) {
    let (live, summary) = (live["messages"].as_array().unwrap(), summary["messages"].as_array().unwrap());
    assert!(live.last().unwrap()["content"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert_eq!(as_cached(&summary[..live.len()]), as_cached(live), "the live request is the summary request's prefix");
    let after: usize = summary[live.len()..].iter().map(|m| m["content"].as_array().map_or(1, Vec::len)).sum();
    assert!(after < 20, "{after} blocks past the live breakpoint: beyond the lookback");
    let instruction = summary.last().unwrap()["content"][0].clone();
    assert!(instruction["text"].as_str().unwrap().starts_with("This conversation is being continued"));
    assert_eq!(instruction["cache_control"], json!({"type": "ephemeral"}));
}

#[test]
fn an_idle_compaction_reads_the_live_requests_cache() {
    let fx = world(1_000_000, 2);
    on_anthropic(&fx);
    fx.env.model.script(json!([{"text": "three"}, {"text": "IDLE SUMMARY"}]));
    let mut s = session(json!([{"role": "system", "content": "S"}, {"role": "user", "content": "one"},
                               {"role": "assistant", "content": "two"}, {"role": "user", "content": "more"},
                               {"role": "assistant", "content": "ok"}]));
    assert_eq!(crate::out::intercept(|| turn::submit("go", None, None, &mut s)).0, TurnEnd::Answered);
    let compacted = crate::out::intercept(|| compact_now(&s.messages)).0.unwrap();
    assert!(compacted.summary.contains("IDLE SUMMARY"));
    let requests = fx.env.model.requests();
    // a cut at the head (one, two, more, ok) would end where no request wrote an entry
    assert_reads_the_live_cache(&requests[0]["body"], &requests[1]["body"]);
}

#[test]
fn a_mid_run_compaction_reads_the_live_requests_cache() {
    let fx = world(100, 1); // the fake anthropic reply reports 150 prompt tokens
    on_anthropic(&fx);
    let _toolbox = test_seam::install(vec![], |name, _| Ok((format!("error: unknown tool '{name}'"), Vec::new())));
    fx.env.model.script(json!([{"tools": [{"id": "t1", "name": "teleport", "args": {}}]}, {"text": "SUM"}, {"text": "done"}]));
    let mut s = session(json!([{"role": "system", "content": "S"}, {"role": "user", "content": "a"},
                               {"role": "assistant", "content": "b"}, {"role": "user", "content": "go on"}]));
    let (end, out) = crate::out::intercept(|| turn::run(&mut s));
    assert_eq!(end, TurnEnd::Answered);
    assert!(out.contains("compacted: 150 -> ~"), "{out}");
    let requests = fx.env.model.requests();
    assert_reads_the_live_cache(&requests[0]["body"], &requests[1]["body"]);
}

#[test]
fn test_token_estimate_counts_content_and_tool_calls() {
    let messages = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "abcd".repeat(10)}),
        json!({"role": "assistant", "tool_calls": [{"id": "t"}]}),
        json!({"role": "assistant"}), // no content, no calls -> 0
    ];
    let calls_json = "[{\"id\": \"t\"}]".len();
    assert_eq!(token_estimate(&messages), ((3 + 40 + calls_json) / 4) as i64);
    // non-string content counts its JSON
    assert_eq!(token_estimate(&[json!({"role": "user", "content": [{"type": "text"}]})]),
               ("[{\"type\": \"text\"}]".len() / 4) as i64);
}

#[test]
fn test_token_estimate_empty_conversation_is_zero() {
    assert_eq!(token_estimate(&[]), 0);
}

#[test]
fn test_percent_used_prefers_real_usage() {
    let _fx = world(1000, 10);
    assert_eq!(percent_used(&conversation(2), &usage(250)), 25);
    let messages = vec![json!({"role": "user", "content": "x".repeat(400)})];
    assert_eq!(percent_used(&messages, &Map::new()), 10); // 100 estimated tokens of 1000
}
