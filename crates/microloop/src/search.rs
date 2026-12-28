//! Tool search: tools the harness marks `mica/defer` are not loaded until the
//! model finds them with `find-tools`, a client-side tool of the core's own.
//!
//! - **Which tools:** a tool carries the harness's two flags in `_meta`
//!   (`mica/defer`, `mica/when`), kept by `mcp::tools()` at the top level of the
//!   tool. With none deferred nothing here changes the request, byte for byte.
//! - **Anthropic:** every tool stays in `tools`; a deferred one is sent with
//!   `defer_loading: true` and `find-tools` (never deferred) goes last. A
//!   `find-tools` result is `tool_reference` blocks and nothing else (text beside
//!   them is a 400), built for the request from the names the stored result lists.
//! - **Other providers:** a deferred tool is left out of `tools` until a
//!   `find-tools` result in the history names it; the loaded tools follow
//!   `find-tools`, in the order they were found, so a load changes only the tail.
//! - **The loaded set is the history:** no stored state; a resumed conversation
//!   reloads the same set, and compaction (which drops the results) empties it.
//! - **The stored result:** its first line is `found: a, b`, the names the match
//!   loaded; a miss has no such line and is plain text on every provider.
//! - **The fallback:** a 400 or 422 naming `defer_loading` or `tool_reference`
//!   makes the core load everything for the rest of the session (`enter_fallback`).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use microprotocol::mcp::{catalogue, group_of, search_meta_of, when_line};
use serde_json::{json, Map, Value};

use crate::mcp::Outcome;

/// the client-side search tool's name
pub const FIND_TOOLS: &str = "find-tools";
/// the first line of a stored result that loaded tools
const FOUND_PREFIX: &str = "found: ";
const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 20;
/// the text of a result whose tools have all left the list
const GONE: &str = "(the tools this search found are no longer available; search again)";

static FALLBACK: AtomicBool = AtomicBool::new(false);
/// the harness sends the deferred-tools list as the `deferred-tools` block, so the description is fixed text
static LIST_IN_BLOCK: AtomicBool = AtomicBool::new(false);

/// the harness said it sends the `deferred-tools` block: `find-tools`' description stops listing the tools
pub fn set_list_in_block(sent: bool) {
    LIST_IN_BLOCK.store(sent, Ordering::SeqCst);
}

/// the description of `find-tools` when the list rides in the `deferred-tools` block: fixed, so a new
/// or changed deferred tool never changes the prompt's prefix
pub const FIXED_DESCRIPTION: &str = "Find tools that are not loaded yet. The deferred-tools block of your \
instructions lists them, each with a line for when to use it. A listed tool is not callable until you \
find it. Give words that describe what you need, or a tool's name; the matches become callable.";

/// the provider rejected deferral: every tool is loaded, with no `find-tools`
pub fn in_fallback() -> bool {
    FALLBACK.load(Ordering::SeqCst)
}

pub fn enter_fallback() {
    FALLBACK.store(true, Ordering::SeqCst);
}

#[cfg(test)]
pub fn reset_fallback() {
    FALLBACK.store(false, Ordering::SeqCst);
}

fn name_of(tool: &Value) -> &str {
    tool["function"]["name"].as_str().unwrap_or("")
}

fn is_deferred(tool: &Value) -> bool {
    search_meta_of(tool).0
}

/// the tool as the providers get it: without the core's own `_meta`
fn stripped(tool: &Value) -> Value {
    let mut tool = tool.clone();
    if let Some(object) = tool.as_object_mut() {
        object.remove("_meta");
    }
    tool
}

/// the harness's `when`, else the description's first sentence, clipped
fn when_of(tool: &Value) -> String {
    let (_, when) = search_meta_of(tool);
    when_line(&when, tool["function"]["description"].as_str().unwrap_or(""))
}

/// the deferred tools, in list order
fn deferred(tools: &[Value]) -> Vec<&Value> {
    tools.iter().filter(|t| is_deferred(t) && name_of(t) != FIND_TOOLS).collect()
}

/// the definition of `find-tools`: its description is the catalogue (`name: when` lines, grouped) unless the
/// harness sends the list as a block, and then it is `FIXED_DESCRIPTION`
fn find_tools_definition(deferred: &[&Value]) -> Value {
    let description = if LIST_IN_BLOCK.load(Ordering::SeqCst) {
        FIXED_DESCRIPTION.to_string()
    } else {
        format!("Find tools that are not loaded yet. The tools below are deferred: they are \
                not callable until you find them. Give words that describe what you need, \
                or a tool's name; the matches become callable. Deferred tools:\n\n{}",
                catalogue(deferred.iter().map(|t| (name_of(t), when_of(t)))))
    };
    json!({"type": "function", "function": {
        "name": FIND_TOOLS,
        "description": description,
        "parameters": {"type": "object", "properties": {
            "query": {"type": "string", "description": "words describing what you need, or a tool's name"},
            "limit": {"type": "integer", "description": format!("most matches to load (default {DEFAULT_LIMIT})")},
        }, "required": ["query"]},
    }})
}

/// the ids of the calls to `find-tools` in the history
pub fn find_call_ids(messages: &[Value]) -> HashSet<String> {
    messages.iter()
        .filter(|m| m["role"] == "assistant")
        .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
        .filter(|tc| tc["function"]["name"] == FIND_TOOLS)
        .filter_map(|tc| tc["id"].as_str().map(String::from))
        .collect()
}

/// the names a stored `find-tools` result loaded: its first line, `found: a, b`
pub fn found_names(content: &Value) -> Vec<String> {
    let first = content.as_str().and_then(|text| text.lines().next()).unwrap_or("");
    match first.strip_prefix(FOUND_PREFIX) {
        Some(names) => names.split(", ").map(str::trim).filter(|n| !n.is_empty()).map(String::from).collect(),
        None => Vec::new(),
    }
}

/// every name a `find-tools` result in the history loaded, in the order found
fn loaded_names(messages: &[Value]) -> Vec<String> {
    let ids = find_call_ids(messages);
    let mut seen = HashSet::new();
    messages.iter()
        .filter(|m| m["role"] == "tool" && m["tool_call_id"].as_str().is_some_and(|id| ids.contains(id)))
        .flat_map(|m| found_names(&m["content"]))
        .filter(|name| seen.insert(name.clone()))
        .collect()
}

/// the tools of one request, from the whole list the toolbox gave and the history
///
/// Nothing deferred (or the fallback): the list as it is, minus `_meta`. Else
/// Anthropic gets every tool, the deferred ones flagged `defer_loading`, then
/// `find-tools`; any other provider the loaded tools, then `find-tools`, then
/// the tools found so far.
pub fn plan(anthropic: bool, tools: &[Value], messages: &[Value]) -> Vec<Value> {
    let deferred = deferred(tools);
    if in_fallback() || deferred.is_empty() {
        return tools.iter().map(stripped).collect();
    }
    let mut planned: Vec<Value> = Vec::new();
    for tool in tools {
        if !is_deferred(tool) {
            planned.push(stripped(tool));
        } else if anthropic {
            let mut flagged = stripped(tool);
            flagged["defer_loading"] = json!(true);
            planned.push(flagged);
        }
    }
    planned.push(find_tools_definition(&deferred));
    if !anthropic {
        for name in loaded_names(messages) {
            if let Some(tool) = deferred.iter().find(|t| name_of(t) == name) {
                planned.push(stripped(tool));
            }
        }
    }
    planned
}

/// the content of an Anthropic `find-tools` result: `tool_reference` blocks and
/// nothing else, only to tools in `current`; None for a result with no names
/// (a miss), which goes as the text it is
pub fn reference_content(stored: &Value, current: &HashSet<&str>) -> Option<Value> {
    let names = found_names(stored);
    if names.is_empty() {
        return None;
    }
    let refs: Vec<Value> = names.iter().filter(|n| current.contains(n.as_str()))
        .map(|n| json!({"type": "tool_reference", "tool_name": n})).collect();
    Some(if refs.is_empty() { json!(GONE) } else { Value::Array(refs) })
}

/// whether these tools (the toolbox's list) would go with deferral
pub fn offers_deferral(tools: &[Value]) -> bool {
    !in_fallback() && !deferred(tools).is_empty()
}

/// whether a request's tools include `find-tools`: deferral is in play
pub fn deferral_in(tools: &Value) -> bool {
    tools.as_array().into_iter().flatten().any(|t| t["name"] == FIND_TOOLS || name_of(t) == FIND_TOOLS)
}


/// a 400 or 422 that blames the deferral fields, and not a stale reference
/// (that is a bug in the request, which a resend would repeat)
pub fn rejects_deferral(failure: &str) -> bool {
    let status = failure.split_whitespace().next().unwrap_or("");
    matches!(status, "400" | "422")
        && (failure.contains("defer_loading") || failure.contains("tool_reference"))
        && !failure.contains("not found in available tools")
}

// --- the search ---------------------------------------------------------------------

fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// the indexes of the matches, best first: an exact name, then BM25 over the
/// name (thrice), the `when` line (twice) and the description
fn rank(query: &str, deferred: &[&Value]) -> Vec<usize> {
    let wanted = query.trim().to_lowercase();
    let mut terms = words(query);
    terms.sort();
    terms.dedup();
    let docs: Vec<Vec<String>> = deferred.iter().map(|t| {
        let mut doc = Vec::new();
        for _ in 0..3 {
            doc.extend(words(name_of(t)));
        }
        for _ in 0..2 {
            doc.extend(words(&when_of(t)));
        }
        doc.extend(words(t["function"]["description"].as_str().unwrap_or("")));
        doc
    }).collect();
    let count = docs.len() as f64;
    let average = (docs.iter().map(Vec::len).sum::<usize>() as f64 / count.max(1.0)).max(1.0);
    let mut scored: Vec<(usize, f64)> = docs.iter().enumerate().map(|(i, doc)| {
        let score = terms.iter().map(|term| {
            let frequency = doc.iter().filter(|w| *w == term).count() as f64;
            if frequency == 0.0 {
                return 0.0;
            }
            let containing = docs.iter().filter(|d| d.contains(term)).count() as f64;
            let idf = (1.0 + (count - containing + 0.5) / (containing + 0.5)).ln();
            idf * frequency * 2.2 / (frequency + 1.2 * (0.25 + 0.75 * doc.len() as f64 / average))
        }).sum::<f64>();
        (i, score)
    }).filter(|(_, score)| *score > 0.0).collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut ranked: Vec<usize> = scored.into_iter().map(|(i, _)| i).collect();
    if let Some(exact) = deferred.iter().position(|t| name_of(t).to_lowercase() == wanted) {
        ranked.retain(|i| *i != exact);
        ranked.insert(0, exact);
    }
    ranked
}

/// one `find-tools` call: the stored result, which loads the tools it lists.
/// Anthropic's request builder turns the names into references, so the result
/// there is the `found:` line alone
pub fn run(arguments: &Map<String, Value>, tools: &[Value], anthropic: bool) -> Outcome {
    let query = arguments.get("query").and_then(Value::as_str).unwrap_or("").trim();
    if query.is_empty() {
        return Outcome { text: "error: find-tools needs a query".into(), attachments: Vec::new(), ok: false };
    }
    let limit = arguments.get("limit").and_then(Value::as_u64).map_or(DEFAULT_LIMIT, |n| (n as usize).clamp(1, MAX_LIMIT));
    let deferred = deferred(tools);
    let matches: Vec<&Value> = rank(query, &deferred).into_iter().take(limit).map(|i| deferred[i]).collect();
    let text = if matches.is_empty() {
        miss(query, &deferred)
    } else {
        let names: Vec<&str> = matches.iter().map(|t| name_of(t)).collect();
        let mut text = format!("{FOUND_PREFIX}{}", names.join(", "));
        if !anthropic {
            let whens: Vec<String> = matches.iter().map(|t| format!("{}: {}", name_of(t), when_of(t))).collect();
            let definitions: Vec<String> = matches.iter()
                .map(|t| serde_json::to_string(&t["function"]).unwrap_or_default()).collect();
            text = format!("{text}\n\n{}\n\n{}", whens.join("\n"), definitions.join("\n"));
        }
        text
    };
    Outcome { text, attachments: Vec::new(), ok: true }
}

/// no match: the groups of deferred tools, never an empty result
fn miss(query: &str, deferred: &[&Value]) -> String {
    if deferred.is_empty() {
        return format!("no deferred tool matches \"{query}\": there are no deferred tools");
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for tool in deferred {
        match counts.iter_mut().find(|(g, _)| *g == group_of(name_of(tool))) {
            Some((_, n)) => *n += 1,
            None => counts.push((group_of(name_of(tool)), 1)),
        }
    }
    let groups: Vec<String> = counts.iter().map(|(g, n)| format!("{g} ({n})")).collect();
    format!("no deferred tool matches \"{query}\". The groups of deferred tools: {}. Search by a tool's name or \
             other words for what you need.", groups.join(", "))
}

#[cfg(test)]
mod tests;
