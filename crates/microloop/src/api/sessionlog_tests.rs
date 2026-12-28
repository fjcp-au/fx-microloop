//! What a request leaves in the log scheme: event lines with sizes and figures,
//! never contents. The lines are read back from the scheme's own subscriber
//! (`logged`).

use serde_json::json;

use super::tests::{hello, lines, send, sse, Act, Fx};
use crate::testing::{logged, Logged};

fn kinds(events: &[Logged]) -> Vec<&str> {
    events.iter().map(|e| e.kind.as_str()).collect()
}

#[test]
fn a_request_leaves_a_request_line_and_a_response_line_at_debug() {
    let fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "pondering"}), None, None),
        sse(json!({"content": "answer"}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 3})), None),
        "data: [DONE]".into(),
    ])]);
    let (result, events) = logged(|| send(hello(), None, true).0);
    result.unwrap();
    assert_eq!(kinds(&events), ["request", "response"]); // no `delta`: thinking and answers are not logged
    assert!(events.iter().all(|e| e.level == "debug"), "{:?}", events.iter().map(|e| &e.line).collect::<Vec<_>>());
    assert_eq!(events[1].fields["usage"], json!({"prompt_tokens": 3}));
    assert!(events[1].fields["latency_ms"].is_number());
    drop(fx);
}

#[test]
fn no_line_holds_a_message_a_reply_or_thinking() {
    let fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "secret-thought"}), None, None),
        sse(json!({"content": "secret-answer"}), None, None),
        "data: [DONE]".into(),
    ])]);
    let messages = json!([{"role": "system", "content": "secret-system"},
                          {"role": "user", "content": "secret-user [place: somewhere]"}]);
    let (result, events) = logged(|| send(messages, None, true).0);
    result.unwrap();
    assert!(!events.is_empty());
    for e in &events {
        for word in ["secret-", "place:", "somewhere", "fw_test"] { // fw_test is the provider's API key
            assert!(!e.line.contains(word), "{word} in a log line: {}", e.line);
        }
    }
    drop(fx);
}

#[test]
fn the_anthropic_request_leaves_no_body_either() {
    let fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "secret-thought\n"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let (result, events) = logged(|| send(json!([{"role": "system", "content": "secret-system"}, {"role": "user", "content": "secret-user"}]), None, true).0);
    result.unwrap();
    assert_eq!(kinds(&events), ["request", "response"]);
    assert!(events.iter().all(|e| !e.line.contains("secret-") && !e.line.contains("wire_body")), "{:?}", events.iter().map(|e| &e.line).collect::<Vec<_>>());
    drop(fx);
}

#[test]
fn a_usage_limit_is_an_info_line_and_a_retry_a_warning() {
    let ok = || Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()]);
    let limited = Fx::new(vec![Act::Status(402, "Payment Required", r#"{"error":{"message":"Insufficient credits.","code":402}}"#)]);
    let (result, events) = logged(|| send(hello(), None, true).0);
    assert!(result.is_err());
    assert_eq!(events.iter().find(|e| e.kind == "limit").expect("a limit line").level, "info");
    drop(limited);
    let rate = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let retried = Fx::new(vec![Act::Throttle(429, "Too Many Requests", "0", rate), ok()]);
    let (result, events) = logged(|| send(hello(), None, true).0);
    result.unwrap();
    assert_eq!(events.iter().find(|e| e.kind == "api-retry").expect("an api-retry line").level, "warning");
    drop(retried);
}

#[test]
fn the_request_line_changes_its_hashes_when_the_tools_change() {
    let ok = || Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()]);
    let fx = Fx::new(vec![ok(), ok()]);
    let tools = vec![json!({"type": "function", "function": {"name": "read-file"}})];
    let (_, one) = logged(|| send(hello(), Some(&tools), true).0.unwrap());
    let (_, two) = logged(|| send(hello(), None, true).0.unwrap());
    let (hash, none) = (one[0].fields["tools"].as_str().expect("a tools hash"), two[0].fields.get("tools"));
    assert_eq!(hash.len(), 12);
    assert_eq!(none, None); // no tools, no hash
    assert!(!one[0].line.contains("read-file")); // the hash, not the tool
    drop(fx);
}
