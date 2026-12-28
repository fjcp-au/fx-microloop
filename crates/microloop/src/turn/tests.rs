//! turn: one request/tool cycle in-process, against the scripted fake model
//! and the fake toolbox (`mcp::test_seam`). The binary-level paths are
//! microharness's harness tests; these pin the ones only a real model's quirks
//! reach.

use serde_json::{json, Value};

use super::*;
use crate::mcp::test_seam;
use crate::testing::Core;

fn call(id: &str, name: &str, arguments: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}})
}

fn contents(results: &[Value]) -> Vec<String> {
    results.iter().map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
}

/// what microharness was told to record: the `entry`, `retract` and `compacted`
/// lines, an entry's `at` left out
fn records(lines: &[Value]) -> Vec<Value> {
    lines.iter().filter(|l| matches!(l["type"].as_str(), Some("entry" | "retract" | "compacted"))).map(|l| {
        let mut l = l.clone();
        if let Some(entry) = l.get_mut("entry").and_then(Value::as_object_mut) {
            assert!(entry.remove("at").is_some_and(|at| at.is_string()), "{entry:?}");
        }
        l
    }).collect()
}

fn tool_result(id: &str, tool: &str, ok: bool, content: &str) -> Value {
    json!({"type": "entry", "entry": {"kind": "tool_result", "call_id": id, "tool": tool, "ok": ok, "content": content}})
}

/// a toolbox answering every call with `text`
fn toolbox(text: &'static str) -> test_seam::Installed {
    test_seam::install(vec![], move |_, _| Ok((text.to_string(), Vec::new())))
}

#[test]
fn turn_ends() {
    assert_eq!([TurnEnd::Answered, TurnEnd::Failed, TurnEnd::Interrupted, TurnEnd::Yielded].map(TurnEnd::outcome),
               ["answered", "failed", "interrupted", "yielded"]);
    assert!(TurnEnd::Answered.settled() && TurnEnd::Yielded.settled());
    assert!(!TurnEnd::Failed.settled() && !TurnEnd::Interrupted.settled());
    assert!(resendable(&[json!({"role": "user", "content": "x"})]));
    assert!(resendable(&[json!({"role": "tool", "content": "x"})]));
    assert!(!resendable(&[json!({"role": "assistant", "content": "x"})]) && !resendable(&[]));
}

#[test]
fn malformed_tool_call_arguments_are_reported_and_repaired() {
    let _core = Core::new();
    let _toolbox = toolbox("ran");
    let calls = vec![call("c1", "read-file", "{bad"), call("c2", "read-file", "[1]"), call("c3", "run-shell", "")];
    let mut session = Session { messages: vec![json!({"role": "user", "content": "go"}), json!({"role": "assistant", "content": "", "tool_calls": calls})], ..Default::default() };
    let (results, lines) = out::captured(|| tool_results(&mut session, &calls));
    let expected = [
        "error: malformed tool-call arguments: Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
        "error: malformed tool-call arguments: expected a JSON object, got list",
        "ran",
    ];
    assert_eq!(contents(&results), expected);
    // each result is recorded once final; a malformed call failed
    assert_eq!(records(&lines), [tool_result("c1", "read-file", false, expected[0]), tool_result("c2", "read-file", false, expected[1]),
                                 tool_result("c3", "run-shell", true, "ran")]);
    assert_eq!(results[0]["tool_call_id"], "c1");
    let repaired = &session.messages[1]["tool_calls"];
    assert_eq!(repaired[0]["function"]["arguments"], "{}");
    assert_eq!(repaired[1]["function"]["arguments"], "{}");
    // only the parseable call reached the toolbox; empty arguments are {}
    let calls = test_seam::calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].0.as_str(), json!(calls[0].1), calls[0].2.as_str()), ("run-shell", json!({}), "c3"));
}

#[test]
fn each_call_is_announced_before_it_runs() {
    let _core = Core::new();
    let _toolbox = toolbox("ran");
    let calls = vec![call("c1", "read-file", "{}"), call("c2", "run-shell", "{}")];
    let (_, lines) = out::captured(|| tool_results(&mut Session::default(), &calls));
    let announced: Vec<&Value> = lines.iter().filter(|l| l["type"] == "tool_use").collect();
    assert_eq!(announced, [&json!({"type": "tool_use", "id": "c1", "name": "read-file"}),
                           &json!({"type": "tool_use", "id": "c2", "name": "run-shell"})]);
}

#[test]
fn a_run_of_run_shell_calls_goes_to_the_toolbox_together_and_nothing_else_does() {
    let _core = Core::new();
    let _toolbox = test_seam::install(vec![], |name, _| Ok((format!("ran {name}"), Vec::new())));
    let calls = vec![
        call("c1", "run-shell", "{}"), call("c2", "run-shell", "{}"), call("c3", "run-shell", "{}"),
        call("c4", "read-file", "{}"),
        call("c5", "run-shell", "{}"), // alone: the call after it is not a run-shell
        call("c6", "run-shell-unsandboxed", "{}"), call("c7", "run-shell", "{}"),
        call("c8", "run-shell", "{bad"), // malformed: ends a run, and is answered in its place
        call("c9", "run-shell", "{}"), call("c10", "run-shell", "{}"),
    ];
    let (results, lines) = out::captured(|| tool_results(&mut Session { messages: vec![json!({"role": "assistant", "tool_calls": calls})], ..Default::default() }, &calls));
    assert_eq!(results.iter().map(|r| r["tool_call_id"].as_str().unwrap()).collect::<Vec<_>>(),
               ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10"]);
    assert!(contents(&results)[7].starts_with("error: malformed tool-call arguments"));
    assert_eq!(test_seam::batches(), [3, 2]);
    // every call is announced, in order, and every result recorded once, in order
    let announced: Vec<&str> = lines.iter().filter(|l| l["type"] == "tool_use").map(|l| l["id"].as_str().unwrap()).collect();
    assert_eq!(announced, ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c9", "c10"]);
    let recorded: Vec<Value> = records(&lines).iter().map(|r| r["entry"]["call_id"].clone()).collect();
    assert_eq!(recorded, ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10"].map(|c| json!(c)));
}

#[test]
fn an_interrupted_call_becomes_a_result() {
    let _core = Core::new();
    let _toolbox = test_seam::install(vec![], |_, _| Err::<mcp::Outcome, _>(mcp::Interrupted));
    let calls = vec![call("c1", "run-shell-unsandboxed", "{\"command\": \"ls\"}")];
    let (results, lines) = out::captured(|| tool_results(&mut Session::default(), &calls));
    assert_eq!(contents(&results), ["aborted by user (CTRL-C)"]);
    assert_eq!(records(&lines), [tool_result("c1", "run-shell-unsandboxed", false, "aborted by user (CTRL-C)")]);
}

#[test]
fn a_tool_error_is_recorded_as_failed() {
    let _core = Core::new();
    let _toolbox = test_seam::install(vec![], |_, _| Ok(mcp::Outcome { text: "nope".into(), attachments: vec!["a.png".into()], ok: false }));
    let (_, lines) = out::captured(|| tool_results(&mut Session::default(), &[call("c1", "read-file", "{}")]));
    assert_eq!(records(&lines), [json!({"type": "entry", "entry": {"kind": "tool_result", "call_id": "c1", "tool": "read-file",
                                                                    "ok": false, "content": "nope", "attachments": ["a.png"]}})]);
}

#[test]
fn a_reply_is_recorded_with_its_calls_and_native_content() {
    let _core = Core::new();
    let msg = json!({"role": "assistant", "content": null, "anthropic_content": [{"type": "thinking"}], "thinking_prefix": "p",
                     "tool_calls": [call("c1", "read-file", "{\"path\": \"x\"}"), call("c2", "run-shell", "{cut")]});
    let ((), lines) = out::captured(|| record_reply(&msg));
    assert_eq!(records(&lines), [
        json!({"type": "entry", "entry": {"kind": "assistant", "text": "", "calls": 2,
                                         "native": {"anthropic_content": [{"type": "thinking"}], "thinking_prefix": "p"}}}),
        json!({"type": "entry", "entry": {"kind": "tool_call", "call_id": "c1", "tool": "read-file", "arguments": {"path": "x"}}}),
        json!({"type": "entry", "entry": {"kind": "tool_call", "call_id": "c2", "tool": "run-shell", "arguments": {}}}),
    ]);
    let ((), lines) = out::captured(|| record_reply(&json!({"role": "assistant", "content": ["odd"]})));
    assert_eq!(records(&lines)[0]["entry"], json!({"kind": "assistant", "text": "['odd']"}));
}

#[test]
fn a_withdrawal_names_the_kind_and_spares_the_summary() {
    let _core = Core::new();
    let system = json!({"role": "system", "content": "S"});
    let shell = json!({"role": "user", "content": "$ ls", "mica_kind": "shell", "mica_context_messages": 3});
    let mut messages = vec![system.clone(), json!({"role": "assistant", "content": "a"}), shell];
    let ((), lines) = out::captured(|| withdraw_last_user(&mut messages, "why"));
    assert_eq!(records(&lines), [json!({"type": "retract", "kind": "shell", "reason": "why"})]);
    // the two messages merged into the withdrawn one stay counted
    assert_eq!(messages, [system.clone(), json!({"role": "assistant", "content": "a", "mica_context_messages": 3})]);

    let summary = json!({"role": "user", "content": "[context compaction: ...", "mica_kind": "compaction"});
    let mut messages = vec![system.clone(), summary];
    let ((), lines) = out::captured(|| withdraw_last_user(&mut messages, "why"));
    assert!(records(&lines).is_empty());
    assert_eq!(messages.len(), 2);

    // nothing before it to carry the count: the system prompt never does
    let mut messages = vec![system.clone(), json!({"role": "user", "content": "x", "mica_context_messages": 2})];
    let ((), lines) = out::captured(|| withdraw_last_user(&mut messages, "why"));
    assert_eq!(records(&lines), [json!({"type": "retract", "kind": "user", "reason": "why"})]);
    assert_eq!(messages, [system]);
}

#[test]
fn attachment_names_ride_on_the_tool_message() {
    let _core = Core::new();
    let _toolbox = test_seam::install(vec![], |_, _| Ok(("attached".into(), vec!["pic.png".into()])));
    let calls = vec![call("c1", "read-binary", "{\"path\": \"pic.png\"}"), call("c2", "read-file", "{}")];
    let (results, _) = out::intercept(|| tool_results(&mut Session::default(), &calls));
    assert_eq!(results[0]["content"], "attached");
    assert_eq!(results[0]["attachments"], json!(["pic.png"]));
}

#[test]
fn a_plain_result_has_no_attachments_key() {
    let _core = Core::new();
    let _toolbox = toolbox("plain");
    let (results, _) = out::intercept(|| tool_results(&mut Session::default(), &[call("c1", "read-file", "{}")]));
    assert!(results[0].get("attachments").is_none(), "{}", results[0]);
}

#[test]
fn a_reply_cut_off_mid_tool_call_is_dropped_unfired() {
    let core = Core::new();
    let _toolbox = toolbox("ran");
    core.env.model.script(json!([{"tools": [{"id": "c1", "name": "run-shell", "args": "{\"command\": "}], "truncate": true}]));
    let mut session = Session::default();
    let (end, lines) = out::captured(|| submit("go", None, None, &mut session));
    assert_eq!(end, TurnEnd::Failed);
    let notices: Vec<&Value> = lines.iter().filter(|l| l["event"]["type"] == "notice").map(|l| &l["event"]["text"]).collect();
    assert_eq!(notices, ["[the model's reply was cut off mid-tool-call (stream-truncated) --- not saved, retry]"]);
    assert!(session.messages.is_empty(), "{:?}", session.messages); // the first reply: the user's message goes too
    assert_eq!(records(&lines), [json!({"type": "retract", "kind": "user", "reason": "the model's reply was cut off mid-tool-call"})]);
    assert!(test_seam::calls().is_empty());
}

#[test]
fn a_submit_with_a_context_files_two_text_parts_and_one_without_a_string() {
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}]));
    let mut session = Session::default();
    let (end, _) = out::captured(|| submit("hi", Some("[now: 1]"), None, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    // the context block starts with a newline, so the two parts never run together
    assert_eq!(session.messages[0], json!({"role": "user", "content": [
        {"type": "text", "text": "hi"}, {"type": "text", "text": "\n<turn-context>\n[now: 1]\n</turn-context>"}]}));
    assert_eq!(user_message("x", None, None), json!({"role": "user", "content": "x"}));
    assert_eq!(user_message("x", Some(""), None), json!({"role": "user", "content": "x"})); // an empty context is none
    assert_eq!(user_message("x", None, Some("mail")), json!({"role": "user", "content": "x"})); // no context: the plain string
}

#[test]
fn a_harness_line_is_one_tagged_block_and_never_the_humans_words() {
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}, {"text": "two"}, {"text": "three"}]));
    let one_block = |text: &str| json!({"role": "user", "content": [
        {"type": "text", "text": format!("<turn-context>\n[harness: {text}]\n[now: 1]\n</turn-context>")}]});
    let mut session = Session::default();
    for (text, origin) in [("check your macromail", "mail"), ("Carry on.", "harness"), ("a newer origin", "future")] {
        let (end, _) = out::captured(|| submit(text, Some("[now: 1]"), Some(origin), &mut session));
        assert_eq!(end, TurnEnd::Answered);
        assert_eq!(*session.messages.iter().rev().find(|m| m["role"] == "user").unwrap(), one_block(text), "{origin}");
    }
    // a starter's task keeps its words, as two parts
    assert_eq!(user_message("do it", Some("[now: 1]"), Some("agent")), json!({"role": "user", "content": [
        {"type": "text", "text": "do it"}, {"type": "text", "text": "\n<turn-context>\n[now: 1]\n</turn-context>"}]}));
    // and the rule is mitp's, the one a loaded entry gets
    assert_eq!(user_message("x", Some("[now: 1]"), Some("mail"))["content"],
               microprotocol::context::user_content("x", Some("[now: 1]"), Some("mail")));
}

#[test]
fn a_submit_with_direct_output_puts_the_copies_in_the_turn_context_block() {
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}]));
    let copy: microprotocol::entry::DirectOutput = serde_json::from_value(
        json!({"call": "toolu_1", "tool": "run-shell", "id": "k3f9q2c1", "text": "ok\n"})).unwrap();
    let mut session = Session::default();
    let sub = Submit::new("hi", "[now: 1]").with_direct_output(vec![copy.clone()]);
    let (end, _) = out::captured(|| submit_with(&sub, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    assert_eq!(session.messages[0]["content"],
               microprotocol::context::user_content_with("hi", Some("[now: 1]"), None, &[copy]));
    let text = session.messages[0]["content"][1]["text"].as_str().unwrap();
    assert!(text.contains("<direct-output call=\"toolu_1\" id=\"k3f9q2c1\">"), "{text}");
    // no copies: the plain rule
    assert_eq!(user_message_for(&Submit::new("x", "")), user_message("x", None, None));
}

#[test]
fn a_submit_with_instructions_and_mail_reaches_the_model() {
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}]));
    let files = vec![microprotocol::entry::Instructions {
        id: "AGENTS.md".into(), level: "user".into(), path: "$(user-config)/AGENTS.md".into(), text: "Be brief.".into(),
        ..Default::default()}];
    let mail = vec![microprotocol::entry::Mail { id: "20261207000000-a-b".into(), text: "hello from a".into() }];
    let sub = Submit::new("hi", "[now: 1]").with_instructions(files.clone()).with_mail(mail.clone());
    let mut session = Session::default();
    let (end, _) = out::captured(|| submit_with(&sub, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    let text = serde_json::to_string(&session.messages[0]["content"]).unwrap();
    assert!(text.contains("Be brief."), "{text}");
    assert!(text.contains("hello from a"), "{text}");
    assert_eq!(session.messages[0]["content"],
               microprotocol::context::user_content_full("hi", Some("[now: 1]"), None, &[], &mail, &files));
}

#[test]
fn a_diff_of_an_instruction_file_reaches_the_model_as_a_diff_block() {
    // 003803: the ready line claims instructions-diff, so miha sends the edit as a diff; the model gets the diff, not the file
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}]));
    let (old, new) = ("one\ntwo\nthree\n", "one\n2\nthree\n");
    let diff = microprotocol::instructions_diff::make_diff(old, new);
    let files = vec![microprotocol::entry::Instructions {
        id: "user-memory".into(), level: "user".into(), path: "$(user-config)/MEMORY.md".into(), text: diff, diff: true,
        from: Some(microprotocol::instructions_diff::text_hash(old)), to: Some(microprotocol::instructions_diff::text_hash(new)),
        changed: Vec::new(), cache_point: false}];
    let sub = Submit::new("hi", "[now: 1]").with_instructions(files);
    let mut session = Session::default();
    let (end, _) = out::captured(|| submit_with(&sub, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    let text = serde_json::to_string(&session.messages[0]["content"]).unwrap();
    assert!(text.contains("diff=\\\"true\\\" from="), "{text}");
    assert!(text.contains("@@") && text.contains("+2"), "{text}");
}

#[test]
fn the_instructions_heading_of_the_all_level_reads_as_a_list() {
    // microprotocol 8.24.0: level `all` carries a list, not a file ("a all instruction file" before)
    let core = Core::new();
    let _toolbox = toolbox("plain");
    core.env.model.script(json!([{"text": "one"}]));
    let files = vec![microprotocol::entry::Instructions {
        id: "skills".into(), level: "all".into(), path: "skills".into(), text: "a list".into(),
        ..Default::default()}];
    let sub = Submit::new("hi", "[now: 1]").with_instructions(files);
    let mut session = Session::default();
    let (end, _) = out::captured(|| submit_with(&sub, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    let text = serde_json::to_string(&session.messages[0]["content"]).unwrap();
    assert!(text.contains("a list for every level"), "{text}");
    assert!(!text.contains("a all instruction file"), "{text}");
}

#[test]
fn a_yield_ends_the_turn_once_its_results_are_in() {
    let core = Core::new();
    let _toolbox = test_seam::install(vec![], |_, _| {
        request_yield(); // microharness's `yield`, sent while the call runs
        Ok(("queued".into(), Vec::new()))
    });
    core.env.model.script(json!([{"tools": [{"id": "c1", "name": "run-slash-command", "args": {"command": "/new-convo"}}]}]));
    let mut session = Session::default();
    let (end, lines) = out::captured(|| submit("start over", None, None, &mut session));
    assert_eq!(end, TurnEnd::Yielded);
    assert_eq!(core.env.model.requests().len(), 1);
    assert_eq!(session.messages.last().unwrap()["content"], "queued"); // the results are in first
    assert_eq!(records(&lines), [
        json!({"type": "entry", "entry": {"kind": "assistant", "text": "", "calls": 1}}),
        json!({"type": "entry", "entry": {"kind": "tool_call", "call_id": "c1", "tool": "run-slash-command",
                                         "arguments": {"command": "/new-convo"}}}),
        tool_result("c1", "run-slash-command", true, "queued"),
    ]);
}

#[test]
fn compaction_runs_at_submit_and_mid_run() {
    let core = Core::new();
    core.configure(|c| {
        c.compact_at = 50;
        c.keep_recent = 2;
    });
    let _toolbox = toolbox("ran");
    core.env.model.script(json!([
        {"text": "summary one"},
        {"tools": [{"id": "c1", "name": "run-shell", "args": {"command": "ls"}}]},
        {"text": "summary two"},
        {"text": "done"},
    ]));
    let mut session = Session::default();
    for i in 0..4 {
        session.messages.push(json!({"role": "user", "content": format!("question {i}")}));
        session.messages.push(json!({"role": "assistant", "content": format!("answer {i}")}));
    }
    session.last_usage.insert("prompt_tokens".into(), json!(1000)); // a real reading past the budget
    let (end, lines) = out::captured(|| submit("go on", None, None, &mut session));
    assert_eq!(end, TurnEnd::Answered);
    // each compaction is recorded, before what belongs to the compacted context
    let records = records(&lines);
    let shape: Vec<String> = records.iter().map(|r| format!("{} {}", r["type"], r["entry"]["kind"])).collect();
    assert_eq!(shape, ["\"compacted\" null", "\"entry\" \"assistant\"", "\"entry\" \"tool_call\"",
                       "\"entry\" \"tool_result\"", "\"compacted\" null", "\"entry\" \"assistant\""]);
    assert_eq!((&records[0]["summary"], &records[0]["kept"]), (&json!("summary one"), &json!(2)));
    assert_eq!((&records[4]["summary"], &records[4]["kept"]), (&json!("summary two"), &json!(2)));
    assert!(records[0]["pre_tokens"] == 1000 && records[0]["post_tokens"].is_i64(), "{:?}", records[0]);
    // the summarising request's usage rides on the record
    assert_eq!((&records[0]["usage"]["input"], &records[0]["usage"]["output"]), (&json!(100), &json!(5)), "{:?}", records[0]);
    assert!(records[0]["usage"]["latency_ms"].is_i64(), "{:?}", records[0]);
    assert_eq!(session.messages[1]["mica_kind"], "compaction");
    assert_eq!(core.env.model.remaining(), 0);
    assert_eq!(session.messages.last().unwrap()["content"], "done");
    assert!(session.last_usage.is_empty() || session.last_usage.get("prompt_tokens") != Some(&json!(1000)));
}

#[test]
fn the_api_error_line_is_at_error_and_cut_at_2_kib() {
    let _core = Core::new();
    let long = format!("500 {}", "x".repeat(5000));
    let (_, events) = crate::testing::logged(|| out::intercept(|| api_error(&long, &[])));
    let line = events.iter().find(|e| e.kind == "api-error").expect("an api-error line");
    assert_eq!(line.level, "error");
    assert!(line.fields["error"].as_str().unwrap().ends_with("bytes cut]"), "{}", line.line);
    assert!(line.line.len() < 2400, "{}", line.line.len());
}

#[test]
fn the_refusal_line_keeps_the_type_and_category_not_the_explanation() {
    let _core = Core::new();
    let mut messages = vec![json!({"role": "system", "content": "S"}), json!({"role": "user", "content": "go"})];
    let resp = json!({"stop_details": {"type": "refusal", "category": "cyber", "explanation": "secret-words"}});
    let (_, events) = crate::testing::logged(|| out::intercept(|| refusal(&resp, &mut messages)));
    let line = events.iter().find(|e| e.kind == "refusal").expect("a refusal line");
    assert_eq!((line.fields["type"].as_str(), line.fields["category"].as_str()), (Some("refusal"), Some("cyber")));
    assert!(!line.line.contains("secret-words"), "{}", line.line);
}

#[test]
fn failure_notes_say_what_enter_will_do() {
    let cases = [
        (json!({"role": "user", "content": "go"}), Some("your message is kept; press Enter to retry")),
        (json!({"role": "tool", "content": "x"}), Some("the run so far is kept; press Enter to continue it")),
        (json!({"role": "assistant", "content": "hi"}), None),
    ];
    for (last, note) in cases {
        let _core = Core::new();
        let messages = vec![json!({"role": "system", "content": "S"}), last.clone()];
        let ((), out) = out::intercept(|| {
            api_error("down", &messages);
            stream_failed(&json!({"stop_details": {"type": "stream-truncated"}}), &messages);
        });
        assert!(out.contains("[api error: down") && out.contains("cut off mid-stream"), "{out}");
        match note {
            None => assert!(!out.contains("press Enter"), "{out}"),
            Some(note) => assert_eq!(out.matches(note).count(), 2, "{out}"),
        }
        assert_eq!(messages.last(), Some(&last)); // nothing discarded
    }
}

#[test]
fn interrupted_refused_truncated_and_answered_runs() {
    let core = Core::new();
    // a Ctrl-C while awaiting the model: the model stalls, the abort flag goes up
    core.env.model.script(json!([{"sleep": 10.0, "text": "late"}]));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&done);
    let poker = std::thread::spawn(move || {
        while !flag.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            microprotocol_util::request_abort();
        }
    });
    let (end, out) = out::intercept(|| run(&mut Session::default()));
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    poker.join().unwrap();
    microprotocol_util::take_abort();
    assert_eq!(end, TurnEnd::Interrupted);
    assert!(out.contains("[interrupted]"), "{out}");

    // no content, no tool_calls -> the refusal path, withdrawing the first message
    core.env.model.script(json!([{}]));
    let mut session = Session { messages: vec![json!({"role": "system", "content": "S"}), json!({"role": "user", "content": "q"})],
                                ..Default::default() };
    let (end, lines) = out::captured(|| run(&mut session));
    assert_eq!(end, TurnEnd::Failed);
    assert!(lines.iter().any(|l| l["event"]["text"].as_str().is_some_and(|t| t.starts_with("[the model produced no content"))), "{lines:?}");
    assert_eq!(records(&lines), [json!({"type": "retract", "kind": "user", "reason": "the model produced no content"})]);
    assert_eq!(session.messages.len(), 1);

    // truncated mid-tool-call -> dropped unfired
    let _toolbox = toolbox("ran");
    core.env.model.script(json!([{"tools": [{"id": "c1", "name": "run-shell", "args": "{\"command\": "}], "truncate": true}]));
    let (end, out) = out::intercept(|| run(&mut Session::default()));
    assert_eq!(end, TurnEnd::Failed);
    assert!(out.contains("cut off mid-tool-call"), "{out}");
    assert!(test_seam::calls().is_empty());

    // a plain answer -> done
    core.env.model.script(json!([{"text": "hi"}]));
    let mut session = Session::default();
    let (end, lines) = out::captured(|| run(&mut session));
    assert_eq!(end, TurnEnd::Answered);
    assert_eq!(session.messages.last().unwrap()["content"], "hi");
    assert_eq!(records(&lines), [json!({"type": "entry", "entry": {"kind": "assistant", "text": "hi"}})]);
}


#[test]
fn each_model_call_sends_one_status_before_the_turn_ends() {
    let core = Core::new();
    core.configure(|c| c.compact_at = 1000);
    let _toolbox = toolbox("ran");
    core.env.model.script(json!([
        {"tools": [{"id": "c1", "name": "run-shell", "args": {"command": "ls"}}]},
        {"tools": [{"id": "c2", "name": "run-shell", "args": {"command": "ls"}}]},
        {"text": "done"},
    ]));
    let (end, lines) = out::captured(|| submit("go", None, None, &mut Session::default()));
    assert_eq!(end, TurnEnd::Answered);
    let statuses: Vec<&Value> = lines.iter().filter(|l| l["type"] == "status").collect();
    // the fake model reports 100 prompt tokens a call: a tenth of the budget
    assert_eq!(statuses, [&json!({"type": "status", "status": {"percent": 10, "resendable": false}}); 3]);
    // each status follows its call's reply
    let kinds: Vec<&str> = lines.iter().filter_map(|l| match (l["type"].as_str(), l["entry"]["kind"].as_str()) {
        (Some("status"), _) => Some("status"),
        (Some("entry"), Some("assistant")) => Some("reply"),
        _ => None,
    }).collect();
    assert_eq!(kinds, ["reply", "status", "reply", "status", "reply", "status"]);
}

#[test]
fn the_status_follows_the_latest_prompt_tokens() {
    let core = Core::new();
    core.configure(|c| c.compact_at = 1000);
    let mut session = Session::default();
    let percents: Vec<i64> = [100, 300, 600].into_iter().map(|tokens| {
        session.last_usage.insert("prompt_tokens".into(), json!(tokens));
        let ((), lines) = out::captured(|| send_status(&session));
        lines[0]["status"]["percent"].as_i64().unwrap()
    }).collect();
    assert_eq!(percents, [10, 30, 60]);
}

#[test]
fn find_tools_is_the_cores_own_no_banner_no_toolbox_call() {
    let _core = Core::new();
    let deferred = json!({"type": "function", "function": {"name": "web-search", "description": "Search the web.",
                                                          "parameters": {"type": "object"}},
                          "_meta": {"mica/defer": true, "mica/when": "look something up online"}});
    let _toolbox = test_seam::install(vec![deferred], |_, _| Ok(("ran".to_string(), Vec::new())));
    let calls = vec![call("c1", "find-tools", "{\"query\": \"search the web\"}")];
    let (results, lines) = out::captured(|| tool_results(&mut Session::default(), &calls));
    assert!(contents(&results)[0].starts_with("found: web-search"), "{results:?}");
    assert!(test_seam::calls().is_empty());
    assert!(lines.iter().all(|l| l["type"] != "tool_use"), "{lines:?}");
    let recorded = records(&lines);
    assert_eq!(recorded[0]["entry"]["kind"], "tool_result");
    assert_eq!(recorded[0]["entry"]["tool"], "find-tools");
    assert_eq!(recorded[0]["entry"]["ok"], true);
}

/// a credit or cap error ends the turn failed (the message kept to resend) and keeps its limit for
/// the `turn_end`; the next run that gets an answer clears it
#[test]
fn a_usage_limit_ends_the_turn_failed_and_is_kept_until_the_next_run() {
    use crate::api::tests::{sse, Act, Fx};
    use microprotocol::limits::LimitKind;
    const CREDIT: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
    let fx = Fx::new(vec![Act::Status(400, "Bad Request", CREDIT), Act::Sse(vec![sse(json!({"content": "back"}), None, None), "data: [DONE]".into()])]);
    let _toolbox = toolbox("plain");
    let mut session = Session::default();
    let (end, lines) = out::captured(|| submit("go", None, None, &mut session));
    assert_eq!(end, TurnEnd::Failed);
    let limit = session.limit.clone().expect("the limit is kept for the turn_end");
    assert_eq!((limit.kind, limit.provider.as_deref(), limit.resets_at, limit.topup), (LimitKind::Credit, Some("fireworks"), None, true));
    let notices: Vec<&str> = lines.iter().filter(|l| l["event"]["type"] == "notice").filter_map(|l| l["event"]["text"].as_str()).collect();
    assert_eq!(notices, [format!("[api error: 400 Bad Request: {CREDIT} --- your message is kept; press Enter to retry]")]);
    assert_eq!(fx.server.requests().len(), 1);
    // a resend that is answered clears it
    let (end, _) = out::captured(|| run(&mut session));
    assert_eq!(end, TurnEnd::Answered);
    assert!(session.limit.is_none());
}

/// a failure that is no limit leaves none
#[test]
fn a_plain_failure_carries_no_limit() {
    use crate::api::tests::{Act, Fx};
    let _fx = Fx::new(vec![Act::Status(500, "Internal Server Error", "oops")]);
    let _toolbox = toolbox("plain");
    let mut session = Session::default();
    let (end, _) = out::captured(|| submit("go", None, None, &mut session));
    assert_eq!((end, session.limit), (TurnEnd::Failed, None));
}

#[test]
fn a_submit_with_marked_pieces_carries_its_cache_groups_and_one_without_carries_none() {
    let piece = |mark: bool| microprotocol::entry::Instructions { id: "a".into(), level: "user".into(), path: "p".into(), text: "t".into(),
                                                                 cache_point: mark, ..Default::default() };
    let with = Submit { instructions: vec![piece(true), piece(false), piece(true)], ..Submit::new("hi", "") };
    assert_eq!(user_message_for(&with)[crate::transcript::CACHE_GROUPS], json!(2));
    let without = Submit { instructions: vec![piece(false)], ..Submit::new("hi", "") };
    assert_eq!(user_message_for(&without).get(crate::transcript::CACHE_GROUPS), None);
    assert_eq!(user_message_for(&Submit::new("hi", "")).get(crate::transcript::CACHE_GROUPS), None);
}
