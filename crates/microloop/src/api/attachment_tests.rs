//! Attachments at request time: the lift (attachment names -> wire blocks),
//! both wire protocols, and the persistence discipline (names, never bytes).

use std::path::Path;

use base64::Engine;
use microprotocol_util::pyfmt::dumps;
use serde_json::{json, Value};

use super::*;
use crate::testing::{self, Core};

/// a 1x1 red PNG (70 bytes)
const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\
    \x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\xda\x63\xfc\xcf\xc0\x50\x0f\x00\x04\x85\x01\x80\x84\xa9\x8c\x21\x00\
    \x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

fn b64decode(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

fn store(dir: &Path, name: &str, raw: &[u8]) -> String {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), raw).unwrap();
    name.to_string()
}

fn provider(protocol: &str) -> ApiProvider {
    testing::provider("p", protocol, "http://127.0.0.1:9/")
}

fn anthropic_body(messages: &[Value]) -> Value {
    request_body(&provider("anthropic-messages"), &mut messages.to_vec(), Some(&[]))
}

fn openai_body(messages: &[Value]) -> Value {
    request_body(&provider("openai-chat-completions"), &mut messages.to_vec(), Some(&[]))
}

fn tools_message(result: &str, attachments: Option<Vec<String>>) -> Vec<Value> {
    let mut tool = json!({"role": "tool", "tool_call_id": "t1", "content": result});
    if let Some(names) = attachments {
        tool["attachments"] = json!(names);
    }
    vec![json!({"role": "user", "content": "look"}),
         json!({"role": "assistant", "content": "",
                "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "read-binary", "arguments": "{}"}}]}),
         tool]
}

/// the blocks one tool message lifts to (anthropic: the tool_result's siblings)
fn lifted(message: Value) -> Vec<Value> {
    let body = anthropic_body(&[message]);
    let content = body["messages"][0]["content"].as_array().unwrap().clone();
    content[1..].to_vec()
}

// --- the lift ----------------------------------------------------------------------------

#[test]
fn lift_reads_the_bytes_from_the_attachments_dir() {
    let core = Core::new();
    let dir = core.attachments();
    store(&dir, "copy.png", PNG);
    let blocks = lifted(json!({"role": "tool", "content": "see attached", "attachments": ["copy.png"]}));
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "image");
    assert_eq!(blocks[0]["source"]["media_type"], "image/png");
    assert_eq!(b64decode(blocks[0]["source"]["data"].as_str().unwrap()), PNG);
}

/// the history may be older than its files (e.g. `/attachments drop`): a
/// missing attachment lifts to a short placeholder, so the model knows
#[test]
fn lift_missing_file_leaves_a_placeholder() {
    let core = Core::new();
    core.attachments();
    let body = anthropic_body(&[json!({"role": "tool", "content": "see attached", "attachments": ["gone.png"]})]);
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["content"], "see attached");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "[attachment gone.png removed]");
}

/// the placeholder is the same every request, so the prompt cache holds
#[test]
fn lift_placeholder_is_stable() {
    let core = Core::new();
    core.attachments();
    let message = json!({"role": "tool", "content": "r", "attachments": ["gone.png"]});
    assert_eq!(lifted(message.clone()), lifted(message));
}

/// a present file is lifted as before, with no placeholder
#[test]
fn lift_present_file_has_no_placeholder() {
    let core = Core::new();
    store(&core.attachments(), "here.png", PNG);
    let blocks = lifted(json!({"role": "tool", "content": "r", "attachments": ["here.png"]}));
    assert_eq!(blocks.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["image"]);
}

/// several attachments, one missing: the placeholder takes its place, in order
#[test]
fn lift_one_missing_among_several() {
    let core = Core::new();
    let dir = core.attachments();
    let a = store(&dir, "a.png", PNG);
    let c = store(&dir, "c.png", PNG);
    let blocks = lifted(json!({"role": "tool", "content": "r", "attachments": [a, "b.png", c]}));
    assert_eq!(blocks.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["image", "text", "image"]);
    assert_eq!(blocks[1]["text"], "[attachment b.png removed]");
}

#[test]
fn lift_document_block_for_pdf() {
    let core = Core::new();
    store(&core.attachments(), "doc.pdf", b"%PDF-1.4 fake");
    let blocks = lifted(json!({"role": "tool", "content": "r", "attachments": ["doc.pdf"]}));
    assert_eq!((blocks[0]["type"].as_str(), blocks[0]["source"]["media_type"].as_str()), (Some("document"), Some("application/pdf")));
}

#[test]
fn lift_unknown_media_cannot_be_shown() {
    let core = Core::new();
    store(&core.attachments(), "x.bin", b"\0\x01\x02");
    assert!(lifted(json!({"role": "tool", "content": "r", "attachments": ["x.bin"]})).is_empty());
}

/// the file grew one byte past the cap
#[test]
fn lift_grew_past_the_cap_skips() {
    let core = Core::new();
    let big = [PNG, &vec![0u8; microprotocol_util::ATTACHMENT_MAX_BYTES as usize]].concat();
    store(&core.attachments(), "big.png", &big);
    assert!(lifted(json!({"role": "tool", "content": "r", "attachments": ["big.png"]})).is_empty());
}

/// the per-result cap is 4
#[test]
fn lift_caps_results_per_tool_result() {
    let core = Core::new();
    let dir = core.attachments();
    let names: Vec<String> = (0..6).map(|i| store(&dir, &format!("p{i}.png"), PNG)).collect();
    assert_eq!(lifted(json!({"role": "tool", "content": "r", "attachments": names})).len(), 4);
}

/// the runner's name check is the real gate; this is the belt under it
#[test]
fn lift_never_leaves_the_attachments_dir() {
    let core = Core::new();
    let dir = core.attachments();
    std::fs::create_dir_all(dir.parent().unwrap().parent().unwrap().join("secrets")).unwrap();
    store(&dir.parent().unwrap().parent().unwrap().join("secrets"), "key.png", PNG);
    assert!(lifted(json!({"role": "tool", "content": "r", "attachments": ["../../secrets/key.png"]})).is_empty());
}

// --- the anthropic wire --------------------------------------------------------------------

#[test]
fn anthropic_tool_result_carries_the_image() {
    let core = Core::new();
    let name = store(&core.attachments(), "copy.png", PNG);
    let body = anthropic_body(&tools_message("see attached", Some(vec![name])));
    let content = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
    assert_eq!(content.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["tool_result", "image"]);
    assert_eq!(content[0]["content"], "see attached"); // the text is untouched
    assert!(content[0].get("attachments").is_none()); // the key never crosses the wire
    assert_eq!(b64decode(content[1]["source"]["data"].as_str().unwrap()), PNG);
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content.last().unwrap()["cache_control"], json!({"type": "ephemeral"})); // the breakpoint survives
}

#[test]
fn anthropic_document_block_for_pdf() {
    let core = Core::new();
    let name = store(&core.attachments(), "doc.pdf", b"%PDF-1.4 fake");
    let body = anthropic_body(&tools_message("r", Some(vec![name])));
    let content = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
    assert_eq!(content.len(), 2);
    assert_eq!((content[0]["type"].as_str(), content[1]["type"].as_str()), (Some("tool_result"), Some("document")));
}

#[test]
fn anthropic_no_attachments_keeps_a_plain_tool_result() {
    let core = Core::new();
    core.attachments();
    let body = anthropic_body(&tools_message("plain text result", None));
    let content = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0], json!({"type": "tool_result", "tool_use_id": "t1", "content": "plain text result",
                                  "cache_control": {"type": "ephemeral"}}));
}

// --- the openai wire ------------------------------------------------------------------------

#[test]
fn openai_attachment_splits_into_a_user_message() {
    let core = Core::new();
    let name = store(&core.attachments(), "copy.png", PNG);
    let body = openai_body(&tools_message("see attached", Some(vec![name])));
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles[roles.len() - 2..], ["tool", "user"]); // the image message follows the results
    let tool = &messages[messages.len() - 2];
    assert_eq!(tool["content"], "see attached");
    assert!(tool.get("attachments").is_none());
    let parts = messages.last().unwrap()["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "text");
    assert!(parts[0]["text"].as_str().unwrap().contains("t1"));
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"));
    assert_eq!(b64decode(url.split_once(',').unwrap().1), PNG);
}

/// a missing attachment's placeholder rides in the user message as a text part
#[test]
fn openai_missing_attachment_leaves_a_placeholder() {
    let core = Core::new();
    let name = store(&core.attachments(), "copy.png", PNG);
    let body = openai_body(&tools_message("see attached", Some(vec!["gone.png".into(), name])));
    let parts = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
    assert_eq!(parts.iter().map(|p| p["type"].as_str().unwrap()).collect::<Vec<_>>(), ["text", "text", "image_url"]);
    assert_eq!(parts[1]["text"], "[attachment gone.png removed]");
}

/// two results (one with an attachment): the image message comes after BOTH
#[test]
fn openai_image_message_follows_all_tool_results() {
    let core = Core::new();
    let name = store(&core.attachments(), "copy.png", PNG);
    let messages = vec![
        json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "read-binary", "arguments": "{}"}},
            {"id": "t2", "type": "function", "function": {"name": "read-file", "arguments": "{}"}}]}),
        json!({"role": "tool", "tool_call_id": "t1", "content": "r", "attachments": [name]}),
        json!({"role": "tool", "tool_call_id": "t2", "content": "plain"}),
    ];
    let body = openai_body(&messages);
    let roles: Vec<&str> = body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
}

#[test]
fn openai_no_attachments_is_a_passthrough() {
    let core = Core::new();
    core.attachments();
    let messages = tools_message("plain text result", None);
    assert_eq!(openai_body(&messages)["messages"], json!(messages));
}

// --- persistence discipline -------------------------------------------------------------------

/// the summarizer sees the messages as the model sees them (the attachments
/// key never crosses the wire; a named file that IS on disk and image-shaped
/// rides as an image block, a name with no file or a pdf leaves no trace):
/// the summary request is the conversation verbatim (a cached fork), instruction last
#[test]
fn compaction_transcript_keeps_attachment_names() {
    let core = Core::new();
    // a small tail so the head is non-empty under the test config
    core.configure(|c| c.keep_recent = 1);
    let dir = core.attachments();
    store(&dir, "copy.png", PNG);
    core.env.model.script(json!([{"text": "summary"}]));
    let keep = state::config().keep_recent;
    let mut messages = vec![json!({"role": "system", "content": "s"}),
                            json!({"role": "tool", "tool_call_id": "t1", "content": "see attached", "attachments": ["copy.png"]}),
                            json!({"role": "assistant", "content": "", "tool_calls": [
                                {"id": "t1", "type": "function", "function": {"name": "read-binary", "arguments": "{}"}}]}),
                            json!({"role": "user", "content": "go on"}),
                            json!({"role": "user", "content": "again"})];
    messages.extend((1..keep).map(|i| json!({"role": "user", "content": format!("u{i}")})));
    assert!(crate::compaction::compact(&messages, None, true, true).is_some());
    let request = &core.env.model.requests()[0]["body"]["messages"];
    let request = request.as_array().unwrap();
    // every message at its live position (system first), plus the instruction
    assert_eq!(request.len(), messages.len() + 2); // +1: the lifted image rides as its own user message
    let dumped = dumps(&json!(request));
    // the named file rides as its lifted block (name visible, bytes never in the transcript dump
    // we assert on text shapes: the image part carries base64 on the WIRE, not in stored history)
    assert!(dumped.contains("tool_call t1") && dumped.contains("see attached"), "{dumped}");
}

fn turn_context_parts() -> Value {
    json!([{"type": "text", "text": "hi"},
           {"type": "text", "text": "<turn-context>\n[now: 1]\n</turn-context>"}])
}

#[test]
fn openai_passes_a_users_text_parts_through_and_a_plain_one_stays_a_string() {
    let body = openai_body(&[json!({"role": "user", "content": turn_context_parts()}),
                             json!({"role": "assistant", "content": "ok"}),
                             json!({"role": "user", "content": "plain"})]);
    assert_eq!(body["messages"][0]["content"], turn_context_parts());
    assert_eq!(body["messages"][2]["content"], "plain");
}

#[test]
fn anthropic_passes_a_users_text_parts_through_the_breakpoint_on_the_last() {
    let body = anthropic_body(&[json!({"role": "user", "content": turn_context_parts()}),
                                json!({"role": "assistant", "content": "ok"}),
                                json!({"role": "user", "content": turn_context_parts()})]);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"], turn_context_parts()); // not the last message: untouched
    let last = messages[2]["content"].as_array().unwrap();
    assert_eq!((&last[0], &last[1]["text"]), (&turn_context_parts()[0], &turn_context_parts()[1]["text"]));
    assert!(last[0].get("cache_control").is_none() && last[1].get("cache_control").is_some(), "{last:?}");
}



// --- the image cap -----------------------------------------------------------------------------

/// one tool message per name, oldest first
fn one_each(names: &[String]) -> Vec<Value> {
    let mut messages = vec![json!({"role": "user", "content": "look"})];
    for (i, name) in names.iter().enumerate() {
        messages.push(json!({"role": "tool", "tool_call_id": format!("t{i}"), "content": "r", "attachments": [name]}));
    }
    messages
}

fn stored_pngs(core: &Core, count: usize) -> Vec<String> {
    let dir = core.attachments();
    (0..count).map(|i| store(&dir, &format!("p{i:02}.png"), PNG)).collect()
}

fn count_of(blocks: &[Value], kind: &str) -> usize {
    blocks.iter().filter(|b| b["type"] == kind).count()
}

fn stand_ins(blocks: &[Value]) -> Vec<String> {
    blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str())
        .filter(|t| t.contains("left out")).map(String::from).collect()
}

fn all_blocks(body: &Value) -> Vec<Value> {
    body["messages"].as_array().unwrap().iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).collect()
}

#[test]
fn the_cut_depends_on_the_count_alone_and_moves_by_blocks() {
    let cap = ImageCap::default();
    assert_eq!((cap.max, cap.block), (20, 10));
    let left: Vec<usize> = [0, 5, 20, 21, 30, 31, 40, 41].iter().map(|n| cap.left_out(*n)).collect();
    assert_eq!(left, [0, 0, 0, 10, 10, 20, 20, 30]); // n = 21 sends 11, n = 30 sends 20, n = 31 sends 11
    assert_eq!(ImageCap { max: 3, block: 2 }.left_out(4), 2);
    assert_eq!(ImageCap { max: 3, block: 0 }.left_out(5), 2); // a block of 0 counts as 1
    assert_eq!(ImageCap { max: 0, block: 10 }.left_out(4), 4); // never more than there are
}

#[test]
fn twenty_images_are_all_sent() {
    let core = Core::new();
    let names = stored_pngs(&core, 20);
    let blocks = all_blocks(&anthropic_body(&one_each(&names)));
    assert_eq!(count_of(&blocks, "image"), 20);
    assert!(stand_ins(&blocks).is_empty());
}

#[test]
fn past_twenty_the_oldest_ten_go_as_stand_ins_naming_the_file() {
    let core = Core::new();
    let names = stored_pngs(&core, 25);
    let messages = one_each(&names);
    let body = anthropic_body(&messages);
    let blocks = all_blocks(&body);
    assert_eq!(count_of(&blocks, "image"), 15);
    let want: Vec<String> = (0..10)
        .map(|i| format!("[attachment p{i:02}.png left out: older than the newest images]")).collect();
    assert_eq!(stand_ins(&blocks), want);
    assert_eq!(body, anthropic_body(&messages)); // rebuilt the same every request: the cache holds
}

#[test]
fn a_pdf_counts_with_the_images_on_anthropic_and_not_on_openai() {
    let core = Core::new();
    let dir = core.attachments();
    let mut names = stored_pngs(&core, 20);
    names.push(store(&dir, "d.pdf", b"%PDF-1.4"));
    let blocks = all_blocks(&anthropic_body(&one_each(&names)));
    assert_eq!(stand_ins(&blocks).len(), 10); // 21 blocks: ten left out
    let openai = openai_body(&one_each(&names));
    let parts: Vec<Value> = openai["messages"].as_array().unwrap().iter()
        .filter(|m| m["role"] == "user").flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).collect();
    assert_eq!(count_of(&parts, "image_url"), 20); // the pdf is dropped: 20 images, none left out
    assert!(stand_ins(&parts).is_empty());
}

#[test]
fn the_cap_holds_on_the_openai_wire() {
    let core = Core::new();
    let names = stored_pngs(&core, 23);
    let body = openai_body(&one_each(&names));
    let parts: Vec<Value> = body["messages"].as_array().unwrap().iter()
        .filter(|m| m["role"] == "user").flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).collect();
    assert_eq!(count_of(&parts, "image_url"), 13);
    assert_eq!(stand_ins(&parts).len(), 10);
    assert!(stand_ins(&parts)[0].contains("p00.png"));
}

#[test]
fn a_smaller_cap_and_block_leave_out_what_the_config_says() {
    let core = Core::new();
    let names = stored_pngs(&core, 4);
    let plan = attachment_plan_with(&one_each(&names), true, ImageCap { max: 3, block: 2 });
    let kinds: Vec<&str> = plan.iter().flatten().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["text", "text", "image", "image"]);
}

#[test]
fn a_missing_file_is_no_image_and_does_not_count() {
    let core = Core::new();
    let mut names = stored_pngs(&core, 20);
    names.insert(0, "gone.png".into());
    let blocks = all_blocks(&anthropic_body(&one_each(&names)));
    assert_eq!(count_of(&blocks, "image"), 20);
    assert!(stand_ins(&blocks).is_empty());
}
