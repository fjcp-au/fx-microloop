//! Tool search: the plan of the tools list, the references-only results, the
//! loaded set from history, the ranking and the fallback's trigger.

use super::*;
use crate::api::{request_body, request_headers, thinking_prefix};
use crate::testing::provider;

fn tool(name: &str, description: &str, defer: bool, when: &str) -> Value {
    let mut tool = json!({"type": "function", "function": {"name": name, "description": description,
                                                           "parameters": {"type": "object"}}});
    let mut meta = Map::new();
    if defer {
        meta.insert("mica/defer".into(), json!(true));
    }
    if !when.is_empty() {
        meta.insert("mica/when".into(), json!(when));
    }
    if !meta.is_empty() {
        tool["_meta"] = Value::Object(meta);
    }
    tool
}

fn toolbox() -> Vec<Value> {
    vec![
        tool("run-shell", "Run a shell command.", false, ""),
        tool("calendar__create-event", "Create an event on the calendar.", true, "schedule a meeting or an appointment"),
        tool("calendar__list-events", "List the events of a day.", true, ""),
        tool("web-search", "Search the web. Returns ranked results.", true, "look something up online"),
        tool("read-binary", "Read an image or a PDF as an attachment.", true, "see a picture"),
    ]
}

fn names_of(tools: &[Value]) -> Vec<&str> {
    tools.iter().map(|t| t["function"]["name"].as_str().or(t["name"].as_str()).unwrap()).collect()
}

fn find_call(id: &str, query: &str) -> Value {
    json!({"role": "assistant", "content": "", "tool_calls": [{"id": id, "type": "function",
        "function": {"name": FIND_TOOLS, "arguments": json!({"query": query}).to_string()}}]})
}

fn result(id: &str, content: &str) -> Value {
    json!({"role": "tool", "tool_call_id": id, "content": content})
}

fn run_query(query: &str, tools: &[Value], anthropic: bool) -> String {
    let args = json!({"query": query});
    run(args.as_object().unwrap(), tools, anthropic).text
}

fn anthropic() -> microprotocol::ApiProvider {
    provider("anthropic", "anthropic-messages", "u")
}

fn chat() -> microprotocol::ApiProvider {
    provider("fireworks", "openai-chat-completions", "u")
}

// --- nothing deferred: the request is as it was -------------------------------------------

#[test]
fn test_no_flags_the_tools_go_as_they_are() {
    let tools: Vec<Value> = toolbox().iter().map(|t| tool(t["function"]["name"].as_str().unwrap(), "d", false, "")).collect();
    for for_anthropic in [false, true] {
        assert_eq!(plan(for_anthropic, &tools, &[]), tools);
    }
    let mut messages = vec![json!({"role": "user", "content": "hi"})];
    let body = request_body(&chat(), &mut messages, Some(&tools));
    assert_eq!(body["tools"], json!(tools));
    let body = request_body(&anthropic(), &mut messages, Some(&tools));
    let sent = body["tools"].as_array().unwrap();
    assert_eq!(names_of(sent), names_of(&tools));
    assert!(sent.iter().all(|t| t.get("defer_loading").is_none()), "{sent:?}");
}

#[test]
fn test_a_when_alone_defers_nothing_and_is_not_sent() {
    let tools = vec![tool("a", "A.", false, "when you need a")];
    assert_eq!(plan(false, &tools, &[]), vec![tool("a", "A.", false, "")]);
}

// --- Anthropic: every tool listed, the deferred ones flagged -------------------------------

#[test]
fn test_anthropic_flags_exactly_the_deferred_tools_and_find_tools_is_last_and_loaded() {
    let mut messages = vec![json!({"role": "user", "content": "hi"})];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    let sent = body["tools"].as_array().unwrap();
    assert_eq!(names_of(sent), ["run-shell", "calendar__create-event", "calendar__list-events", "web-search", "read-binary", FIND_TOOLS]);
    let flagged: Vec<&str> = sent.iter().filter(|t| t["defer_loading"] == true).map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(flagged, ["calendar__create-event", "calendar__list-events", "web-search", "read-binary"]);
    assert!(sent.last().unwrap().get("defer_loading").is_none());
    assert!(!body.to_string().contains("mica/"), "the flags are the core's own: {body}");
    // the catalogue: each name with its `when`, grouped by server
    let catalogue = sent.last().unwrap()["description"].as_str().unwrap();
    assert!(catalogue.contains("[calendar]\ncalendar__create-event: schedule a meeting or an appointment"), "{catalogue}");
    assert!(catalogue.contains("[built-in]\nweb-search: look something up online"), "{catalogue}");
    assert!(catalogue.contains("calendar__list-events: List the events of a day"), "{catalogue}");
}

#[test]
fn test_anthropic_sends_no_beta_header() {
    let headers = request_headers(&anthropic());
    assert!(headers.iter().all(|(k, v)| !k.to_lowercase().contains("beta") && !v.to_lowercase().contains("beta")), "{headers:?}");
}

#[test]
fn test_anthropic_a_find_tools_result_is_only_tool_references() {
    let mut messages = vec![json!({"role": "user", "content": "book it"}), find_call("t1", "calendar"),
                            result("t1", "found: calendar__create-event, web-search")];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    let blocks = &body["messages"][2]["content"];
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["content"], json!([{"type": "tool_reference", "tool_name": "calendar__create-event"},
                                            {"type": "tool_reference", "tool_name": "web-search"}]));
}

#[test]
fn test_anthropic_every_reference_names_a_tool_in_the_request() {
    // a stale name (the tool is gone from the toolbox) is dropped: a reference to a
    // tool that is not in `tools` is a 400
    let mut messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "q"),
                            result("t1", "found: gone-tool, web-search")];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    let listed: Vec<&str> = names_of(body["tools"].as_array().unwrap());
    let blocks = body["messages"][2]["content"][0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert!(blocks.iter().all(|b| b["type"] == "tool_reference" && listed.contains(&b["tool_name"].as_str().unwrap())), "{blocks:?}");
}

#[test]
fn test_anthropic_a_result_of_only_stale_names_is_plain_text() {
    let mut messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "q"), result("t1", "found: gone-tool")];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    let content = &body["messages"][2]["content"][0]["content"];
    assert!(content.as_str().is_some_and(|text| text.contains("search again")), "{content}");
}

#[test]
fn test_anthropic_a_miss_stays_plain_text() {
    let miss = run_query("zzzz", &toolbox(), true);
    let mut messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "zzzz"), result("t1", &miss)];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    assert_eq!(body["messages"][2]["content"][0]["content"], json!(miss));
}

#[test]
fn test_a_result_of_another_tool_is_never_turned_into_references() {
    let mut messages = vec![json!({"role": "user", "content": "x"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "type": "function",
            "function": {"name": "run-shell", "arguments": "{}"}}]}),
        result("t1", "found: web-search")];
    let body = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    assert_eq!(body["messages"][2]["content"][0]["content"], "found: web-search");
}

#[test]
fn test_anthropic_a_load_leaves_the_tools_and_so_the_thinking_prefix_alone() {
    let before = request_body(&anthropic(), &mut [json!({"role": "user", "content": "x"})], Some(&toolbox()));
    let mut messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "web"), result("t1", "found: web-search")];
    let after = request_body(&anthropic(), &mut messages, Some(&toolbox()));
    assert_eq!(before["tools"], after["tools"]);
    assert_eq!(thinking_prefix(&before["system"], &before["tools"]), thinking_prefix(&after["system"], &after["tools"]));
}

// --- other providers: the tools array grows as tools are found -------------------------------

#[test]
fn test_other_providers_start_with_the_loaded_tools_and_find_tools() {
    let planned = plan(false, &toolbox(), &[]);
    assert_eq!(names_of(&planned), ["run-shell", FIND_TOOLS]);
    assert!(planned.iter().all(|t| t.get("_meta").is_none() && t.get("defer_loading").is_none()));
}

#[test]
fn test_other_providers_add_the_found_tools_after_find_tools_in_the_order_found() {
    let mut messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "web"), result("t1", "found: web-search"),
                            find_call("t2", "cal"), result("t2", "found: calendar__list-events, web-search")];
    let planned = plan(false, &toolbox(), &messages);
    assert_eq!(names_of(&planned), ["run-shell", FIND_TOOLS, "web-search", "calendar__list-events"]);
    let body = request_body(&chat(), &mut messages, Some(&toolbox()));
    assert_eq!(names_of(body["tools"].as_array().unwrap()), ["run-shell", FIND_TOOLS, "web-search", "calendar__list-events"]);
    // a result is the text the core stored, as it is
    assert_eq!(body["messages"][2]["content"], "found: web-search");
}

#[test]
fn test_the_loaded_set_is_the_history_and_compaction_empties_it() {
    let messages = vec![json!({"role": "user", "content": "x"}), find_call("t1", "web"), result("t1", "found: web-search")];
    assert_eq!(loaded_names(&messages), ["web-search"]);
    // a compacted history has the summary and no results
    let compacted = vec![json!({"role": "user", "content": "summary of what went before"})];
    assert!(loaded_names(&compacted).is_empty());
    assert_eq!(names_of(&plan(false, &toolbox(), &compacted)), ["run-shell", FIND_TOOLS]);
}

#[test]
fn test_only_find_tools_results_load_and_only_current_names() {
    let messages = vec![
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "type": "function",
            "function": {"name": "run-shell", "arguments": "{}"}}]}),
        result("t1", "found: web-search"),
        find_call("t2", "q"), result("t2", "found: gone-tool"),
    ];
    assert_eq!(names_of(&plan(false, &toolbox(), &messages)), ["run-shell", FIND_TOOLS]);
}

#[test]
fn test_a_core_with_no_flags_loads_everything_and_has_no_find_tools() {
    let tools = vec![tool("a", "A.", false, ""), tool("b", "B.", false, "")];
    assert_eq!(names_of(&plan(false, &tools, &[])), ["a", "b"]);
}

#[test]
fn test_the_fallback_loads_everything_without_find_tools() {
    enter_fallback();
    let planned = plan(true, &toolbox(), &[]);
    reset_fallback();
    assert_eq!(names_of(&planned), ["run-shell", "calendar__create-event", "calendar__list-events", "web-search", "read-binary"]);
    assert!(planned.iter().all(|t| t.get("defer_loading").is_none() && t.get("_meta").is_none()));
}

#[test]
fn test_the_fallback_triggers_on_a_400_or_422_that_names_the_fields_only() {
    assert!(rejects_deferral("400 Bad Request: tools.1.defer_loading: Extra inputs are not permitted"));
    assert!(rejects_deferral("422 Unprocessable Entity: unknown block type tool_reference"));
    assert!(!rejects_deferral("500 Server Error: defer_loading"));
    assert!(!rejects_deferral("400 Bad Request: messages: text content blocks must be non-empty"));
    assert!(!rejects_deferral("400 Bad Request: tool_reference: tool 'x' not found in available tools"));
}

// --- the search -----------------------------------------------------------------------------

#[test]
fn test_an_exact_name_comes_first() {
    let text = run_query("web-search", &toolbox(), true);
    assert_eq!(text.lines().next().unwrap().split(", ").next().unwrap(), "found: web-search");
}

#[test]
fn test_a_when_line_matches() {
    assert_eq!(run_query("appointment", &toolbox(), true), "found: calendar__create-event");
}

#[test]
fn test_a_description_matches() {
    assert_eq!(run_query("PDF", &toolbox(), true), "found: read-binary");
}

#[test]
fn test_the_limit_caps_the_matches_and_only_deferred_tools_are_found() {
    let args = json!({"query": "calendar events", "limit": 1});
    let text = run(args.as_object().unwrap(), &toolbox(), true).text;
    assert_eq!(found_names(&json!(text)).len(), 1, "{text}");
    assert!(!text.contains("run-shell"), "{text}");
}

#[test]
fn test_other_providers_get_the_names_the_whens_and_the_definitions() {
    let text = run_query("appointment", &toolbox(), false);
    assert_eq!(text.lines().next(), Some("found: calendar__create-event"));
    assert!(text.contains("calendar__create-event: schedule a meeting or an appointment"), "{text}");
    assert!(text.contains(r#""name":"calendar__create-event""#), "{text}");
    assert_eq!(found_names(&json!(text)), ["calendar__create-event"]);
}

#[test]
fn test_a_miss_is_the_catalogue_not_an_empty_result() {
    let text = run_query("zzzz", &toolbox(), false);
    assert!(text.contains("no deferred tool matches \"zzzz\""), "{text}");
    assert!(text.contains("calendar (2)") && text.contains("built-in (2)"), "{text}");
    assert!(found_names(&json!(text)).is_empty());
}

/// the golden text (113149): changing it changes every agent's prompt prefix, so it is a release
/// the batch announces; edit it only on purpose
#[test]
fn test_find_tools_description_is_fixed_when_the_list_rides_in_a_block() {
    set_list_in_block(true);
    let first = find_tools_definition(&deferred(&toolbox()));
    let fewer = find_tools_definition(&deferred(&toolbox()[..3]));
    set_list_in_block(false);
    assert_eq!(first, fewer, "a deferred tool's change must not change find-tools");
    assert_eq!(first["function"]["description"], FIXED_DESCRIPTION);
    assert_eq!(FIXED_DESCRIPTION, "Find tools that are not loaded yet. The deferred-tools block of your instructions \
lists them, each with a line for when to use it. A listed tool is not callable until you find it. Give words \
that describe what you need, or a tool's name; the matches become callable.");
}

#[test]
fn test_the_configure_flag_fixes_the_description_and_its_absence_restores_the_list() {
    use microprotocol::core_wire::CoreConfig;
    let description = || find_tools_definition(&deferred(&toolbox()))["function"]["description"].as_str().unwrap().to_string();
    crate::state::configure(CoreConfig { deferred_tools: true, ..CoreConfig::default() });
    assert_eq!(description(), FIXED_DESCRIPTION);
    crate::state::configure(CoreConfig::default());
    assert!(description().contains("web-search: look something up online"));
}

#[test]
fn test_find_tools_description_lists_the_tools_until_the_harness_sends_the_block() {
    let description = find_tools_definition(&deferred(&toolbox()))["function"]["description"].as_str().unwrap().to_string();
    assert!(description.contains("[built-in]\nweb-search: look something up online"), "{description}");
}

#[test]
fn test_an_empty_query_is_an_error() {
    let args = json!({"query": " "});
    let outcome = run(args.as_object().unwrap(), &toolbox(), true);
    assert!(!outcome.ok && outcome.text.contains("needs a query"), "{}", outcome.text);
}

#[test]
fn test_the_default_when_is_the_first_sentence_clipped() {
    let long = tool("x", &format!("{}. More.", "a".repeat(200)), true, "");
    assert_eq!(when_of(&long).chars().count(), microprotocol::mcp::CATALOGUE_WHEN_MAX);
    assert_eq!(when_of(&tool("y", "Does y. Then z.", true, "")), "Does y");
}
