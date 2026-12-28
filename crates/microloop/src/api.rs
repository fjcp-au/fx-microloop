//! Chat-completions client with per-request usage logging --- speaks both
//! wire protocols.
//!
//! One provider per launch: `protocol` names the published API spec the
//! endpoint speaks --- request body shape and SSE event grammar together
//! (openai-chat-completions or anthropic-messages) --- and both are parsed into
//! the same OpenAI-shaped response the agent loop consumes.
//!
//! Streaming is the only path. Timeouts bound silence, not length: 10 s to
//! connect, 120 s between bytes. A failure before the response headers arrive
//! is resent once (nothing was consumed or shown); anything later surfaces as
//! an api error. The request runs on a worker thread so Ctrl-C interrupts a
//! stalled stream at once.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use microprotocol_util as tpu;
use microprotocol_util::clock::LocalTime;
use microprotocol_util::pyfmt::{dumps, take_chars, truthy};
use serde_json::{json, Map, Value};

use microprotocol_util::sessionlog::Level;
use microprotocol_util::sessionlog;
use microprotocol::ui_events::{Event, Severity, Voice};
use microprotocol::ApiProvider;

use microprotocol::limits::Limit;

use crate::limit::{self, Verdict};
use crate::{out, proxy, search, state, unix};

/// per-launch id: pins requests to one replica via x-session-affinity
pub fn session_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string())
}

fn client() -> String {
    format!("{}/{} (rust)", crate::BIN, env!("CARGO_PKG_VERSION")) // the binary's release, not tp::VERSION
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// with streaming, the read timeout bounds each silence between bytes
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// a stall before any byte arrived is safe to resend: nothing was consumed
const ATTEMPTS: usize = 2;

/// how a model request ended without a response
#[derive(Debug)]
pub enum ApiError {
    /// Ctrl-C while awaiting the model
    Interrupted,
    /// the request or the stream failed; the message is what the human sees
    Failed(String),
    /// the provider refused the request because a usage limit stopped it (credit out,
    /// a spending cap): the message is what the human sees, the limit is what the turn
    /// ends with (`turn_end.limit`)
    Limited { message: String, limit: Box<Limit> },
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Interrupted => f.write_str("interrupted"),
            ApiError::Failed(m) | ApiError::Limited { message: m, .. } => f.write_str(m),
        }
    }
}

// --- attachments --------------------------------------------------------------------
//
// a script tool may return attached files by NAME: the conversation stores them
// on the tool message's `attachments` key, and at REQUEST time the harness
// re-reads each named file from the conversation's attachments directory.

/// per tool result; past that the model never saw them anyway
const ATTACHMENT_MAX_RESULTS: usize = 4;

/// the media types BOTH wire protocols accept as image/document blocks
fn media_type(suffix: &str) -> Option<&'static str> {
    match suffix {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".gif" => Some("image/gif"),
        ".webp" => Some("image/webp"),
        ".pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn suffix(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// the text block standing in for an attachment whose file is gone (e.g. moved
/// to `attachments/dropped/` by the harness's `/attachments drop`), so the model
/// knows something was there; the same text every request, so caching holds
fn removed_attachment(name: &str) -> Value {
    json!({"type": "text", "text": format!("[attachment {name} removed]")})
}

/// the text block standing in for an image left out by the cap (see `ImageCap`):
/// it names the file, so the model can read it again when it needs it
fn left_out_attachment(name: &str) -> Value {
    json!({"type": "text", "text": format!("[attachment {name} left out: older than the newest images]")})
}

/// an attachment that passed the checks, its bytes not yet read
enum Probed {
    /// a block to send as it is (a missing file's placeholder)
    Text(Value),
    File { name: String, path: PathBuf, media: &'static str },
}

impl Probed {
    fn is_pdf(&self) -> bool {
        matches!(self, Probed::File { media, .. } if !media.starts_with("image/"))
    }
}

/// one attachment NAME -> what to send, or None (too big, an unknown media
/// type, or outside the attachments dir). a missing file is a placeholder text
/// block: the history may be older than its files. reads no bytes
fn probe_attachment(name: &str) -> Option<Probed> {
    let dir = state::attachments_dir();
    let base = tpu::realpath(&dir);
    let resolved = tpu::realpath(&dir.join(name));
    if !resolved.starts_with(&base) {
        return None;
    }
    let meta = match std::fs::metadata(&resolved) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Probed::Text(removed_attachment(name))),
        Err(_) => return None,
    };
    if meta.len() > tpu::ATTACHMENT_MAX_BYTES {
        return None;
    }
    let media = media_type(&suffix(&resolved))?;
    Some(Probed::File { name: name.to_string(), path: resolved, media })
}

/// a probed file -> a wire block, or None when it can no longer be read
fn encode_attachment(path: &Path, media: &str) -> Option<Value> {
    let raw = std::fs::read(path).ok()?;
    let payload = base64::engine::general_purpose::STANDARD.encode(raw);
    let kind = if media.starts_with("image/") { "image" } else { "document" };
    Some(json!({"type": kind, "source": {"type": "base64", "media_type": media, "data": payload}}))
}

/// one attachment NAME -> a wire block, or None (see `probe_attachment`; also
/// None for a file that cannot be read); the requests go through `attachment_plan`
#[cfg(test)]
fn lift_attachment(name: &str) -> Option<Value> {
    match probe_attachment(name)? {
        Probed::Text(block) => Some(block),
        Probed::File { path, media, .. } => encode_attachment(&path, media),
    }
}

/// how many images go in a request, and how the oldest are left out. past `max`,
/// the oldest `block * ceil((n - max) / block)` are sent as a text stand-in, so
/// the cut moves once per `block` new images and the prompt cache breaks that
/// rarely; it depends on the count alone, so every request is rebuilt the same
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCap {
    pub max: usize,
    pub block: usize,
}

impl Default for ImageCap {
    fn default() -> Self {
        state::image_cap()
    }
}

impl ImageCap {
    /// how many of `n` images (the oldest first) are left out
    pub fn left_out(self, n: usize) -> usize {
        if n <= self.max {
            return 0;
        }
        let block = self.block.max(1);
        ((n - self.max).div_ceil(block) * block).min(n)
    }
}

/// every message's attachments as wire blocks, in message order (an empty list
/// for any message but a tool's), with the oldest images past the cap left out
/// (`keep_pdfs`: whether a PDF is sent, and so counted with the images)
fn attachment_plan(messages: &[Value], keep_pdfs: bool) -> Vec<Vec<Value>> {
    attachment_plan_with(messages, keep_pdfs, state::image_cap())
}

fn attachment_plan_with(messages: &[Value], keep_pdfs: bool, cap: ImageCap) -> Vec<Vec<Value>> {
    let probed: Vec<Vec<Probed>> = messages.iter().map(|m| {
        if m.get("role").and_then(Value::as_str) != Some("tool") {
            return Vec::new();
        }
        let names = m.get("attachments").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        names.iter().take(ATTACHMENT_MAX_RESULTS).filter_map(|n| n.as_str().and_then(probe_attachment))
            .filter(|p| keep_pdfs || !p.is_pdf()).collect()
    }).collect();
    let files = probed.iter().flatten().filter(|p| matches!(p, Probed::File { .. })).count();
    let mut left_out = cap.left_out(files);
    probed.into_iter().map(|run| run.into_iter().filter_map(|p| match p {
        Probed::Text(block) => Some(block),
        Probed::File { name, .. } if left_out > 0 => {
            left_out -= 1;
            Some(left_out_attachment(&name))
        }
        Probed::File { path, media, .. } => encode_attachment(&path, media),
    }).collect()).collect()
}

/// openai tool messages are text-only, so a tool result carrying an image is
/// split: a user message after the results carries the image_url parts (and
/// any removed-attachment placeholders, as text parts). the attachments key
/// never crosses the wire, nor do the core's private keys; a pdf is dropped on
/// this path. (the anthropic path rebuilds every message)
fn openai_attachments(messages: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    let plan = attachment_plan(messages, false);
    for (m, blocks) in messages.iter().zip(plan) {
        if m.get("role").and_then(Value::as_str) == Some("tool") {
            let mut stripped = m.clone();
            if let Some(obj) = stripped.as_object_mut() {
                obj.remove("attachments");
                crate::transcript::strip(obj);
            }
            out.push(stripped);
            if !blocks.is_empty() {
                if truthy(m.get("content").unwrap_or(&Value::Null)) {
                    let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                    let content = m["content"].as_str().map(String::from).unwrap_or_else(|| tpu::pyfmt::py_str(&m["content"]));
                    pending.push(json!({"type": "text", "text": format!("[attachments from tool_call {id}]\n{content}")}));
                }
                for b in blocks {
                    if b["type"] == "text" {
                        pending.push(b);
                        continue;
                    }
                    let url = format!("data:{};base64,{}", b["source"]["media_type"].as_str().unwrap_or(""),
                                      b["source"]["data"].as_str().unwrap_or(""));
                    pending.push(json!({"type": "image_url", "image_url": {"url": url}}));
                }
            }
            continue;
        } else if !pending.is_empty() {
            out.push(json!({"role": "user", "content": std::mem::take(&mut pending)}));
        }
        let mut m = m.clone();
        if let Some(obj) = m.as_object_mut() {
            // anthropic's thinking means nothing to another provider
            obj.remove(ANTHROPIC_CONTENT);
            obj.remove(THINKING_PREFIX);
            crate::transcript::strip(obj);
        }
        out.push(m);
    }
    if !pending.is_empty() {
        out.push(json!({"role": "user", "content": pending}));
    }
    out
}

/// the provider's key; microharness refuses to start a micro session without one
pub fn api_key() -> Result<String, String> {
    let provider = state::provider();
    provider.api_key.clone().ok_or_else(|| format!("error: no API key for provider '{}'", provider.name))
}

// --- usage log ----------------------------------------------------------------------

pub fn usage_log_file() -> std::path::PathBuf {
    tpu::state_dir().join("usage-log.jsonl")
}

/// the usage log's first line (docs/segment-format.md in fx-microprotocol)
pub const USAGE_LOG_HEADER: &str = r#"{"format":"mica-usage-log","version":2}"#;

/// the log starts with the header: a missing (or empty) log is created
/// holding just the header, atomically (a temp file linked into place), so two
/// cores starting the log at once agree
fn ensure_usage_log_header(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > 0 => return Ok(()),
        Ok(_) => remove_if_present(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let tmp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{USAGE_LOG_HEADER}\n"))?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

fn remove_if_present(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `a` when it is truthy, else `b()`
fn or(a: Option<&Value>, b: impl FnOnce() -> Value) -> Value {
    match a {
        Some(v) if truthy(v) => v.clone(),
        _ => b(),
    }
}

fn get<'a>(m: &'a Value, key: &str) -> Option<&'a Value> {
    m.get(key).filter(|v| !v.is_null())
}

fn round1(x: f64) -> Value {
    serde_json::Number::from_f64((x * 10.0).round() / 10.0).map(Value::Number).unwrap_or(Value::Null)
}

fn seconds_header_to_ms(value: Option<&str>) -> Value {
    value.and_then(|v| v.trim().parse::<f64>().ok()).map(|s| round1(s * 1000.0)).unwrap_or(Value::Null)
}

fn int_or_none(value: Option<&str>) -> Value {
    value.and_then(|v| v.trim().parse::<i64>().ok()).map(Value::from).unwrap_or(Value::Null)
}

/// anthropic reports cache activity as two usage fields, absent when no
/// caching: (read from the cache, written to it), or None
fn anthropic_cache_tokens(usage: &Value) -> Option<(i64, i64)> {
    let (read, created) = (get(usage, "cache_read_input_tokens"), get(usage, "cache_creation_input_tokens"));
    if read.is_none() && created.is_none() {
        return None;
    }
    Some((read.and_then(Value::as_i64).unwrap_or(0), created.and_then(Value::as_i64).unwrap_or(0)))
}

/// anthropic usage carries input_tokens (+ two cache fields), never
/// prompt_tokens: normalize to the OpenAI shape once, here.
pub fn normalized_usage(usage: &Value) -> Value {
    let mut usage = usage.clone();
    if get(&usage, "prompt_tokens").is_none() && get(&usage, "input_tokens").is_some() {
        let n = |k: &str| get(&usage, k).and_then(Value::as_i64).unwrap_or(0);
        let total = n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
        if let Some(obj) = usage.as_object_mut() {
            obj.insert("prompt_tokens".into(), json!(total));
        }
    }
    usage
}

/// the prompt-cache lifetime a request asks for: anthropic only ("5m" when none is
/// configured, the API's default), null for every other protocol
fn cache_ttl(provider: &ApiProvider) -> Value {
    if provider.protocol != "anthropic-messages" {
        return Value::Null;
    }
    json!(provider.anthropic_cache_ttl.as_deref().unwrap_or("5m"))
}

/// a request's usage as the wire's compaction record carries it (the usage event's
/// field names, absent figures left out), or None when the reply reported none
pub fn usage_summary(usage: &Value, latency_ms: f64) -> Option<microprotocol::core_wire::CompactionUsage> {
    let Event::Usage { input, cache_read, cache_created, output, reasoning, latency_ms, .. } = usage_event(usage, &BTreeMap::new(), latency_ms)? else {
        return None;
    };
    Some(microprotocol::core_wire::CompactionUsage { input, cache_read, cache_created, output, reasoning, latency_ms })
}

fn usage_row(usage: &Value, headers: &BTreeMap<String, String>, latency_ms: f64) -> Map<String, Value> {
    let provider = state::provider();
    let prompt_details = get(usage, "prompt_tokens_details").cloned().unwrap_or(json!({}));
    let completion_details = get(usage, "completion_tokens_details").cloned().unwrap_or(json!({}));
    let header = |k: &str| headers.get(k).map(String::as_str);
    let prompt = or(get(usage, "prompt_tokens"), || get(usage, "input_tokens").cloned().unwrap_or(Value::Null));
    let completion = or(get(usage, "completion_tokens"), || get(usage, "output_tokens").cloned().unwrap_or(Value::Null));
    let cached_header = int_or_none(header("fireworks-cached-prompt-tokens"));
    let cached = prompt_details.get("cached_tokens").cloned().unwrap_or(cached_header);
    // anthropic: cached means read from the cache, as the openai-style fields mean it;
    // what was written to the cache (billed above the base input price) has its own
    // column, on anthropic rows only
    let anthropic = anthropic_cache_tokens(usage);
    let cached = match anthropic {
        Some((read, _)) if !truthy(&cached) => json!(read),
        _ => cached,
    };
    let total = or(get(usage, "total_tokens"), || match (prompt.as_i64(), completion.as_i64()) {
        (Some(p), Some(c)) if !prompt.is_null() && !completion.is_null() => json!(p + c),
        _ => Value::Null,
    });
    let mut row = Map::new();
    row.insert("ts".into(), json!(LocalTime::now().iso_seconds()));
    row.insert("session".into(), json!(session_id()));
    row.insert("agent".into(), state::config().agent.map(Value::from).unwrap_or(Value::Null));
    row.insert("trigger".into(), json!(state::trigger()));
    row.insert("cache_ttl".into(), cache_ttl(&provider));
    row.insert("model".into(), json!(provider.model));
    row.insert("provider".into(), json!(provider.name));
    row.insert("service_tier".into(), json!(provider.openai_service_tier));
    row.insert("prompt_tokens".into(), prompt);
    row.insert("cached_prompt_tokens".into(), cached);
    if let Some((_, written)) = anthropic {
        row.insert("cache_write_tokens".into(), json!(written));
    }
    row.insert("completion_tokens".into(), completion);
    row.insert("reasoning_tokens".into(), completion_details.get("reasoning_tokens").cloned().unwrap_or(Value::Null));
    row.insert("total_tokens".into(), total);
    row.insert("ttft_ms".into(), seconds_header_to_ms(header("fireworks-server-time-to-first-token")));
    row.insert("server_processing_ms".into(), seconds_header_to_ms(header("fireworks-server-processing-time")));
    row.insert("latency_ms".into(), round1(latency_ms));
    row
}

/// append one per-request row; a failed request logs a row too, with `error`
/// set. never let logging break the request path.
pub fn log_usage(usage: &Value, headers: &BTreeMap<String, String>, latency_ms: f64, error: Option<&str>) {
    let mut row = usage_row(usage, headers, latency_ms);
    row.insert("error".into(), error.map(Value::from).unwrap_or(Value::Null));
    let path = usage_log_file();
    let _ = (|| -> std::io::Result<()> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        ensure_usage_log_header(&path)?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        writeln!(f, "{}", dumps(&Value::Object(row)))
    })();
}

// --- the request --------------------------------------------------------------------

pub(crate) fn request_headers(provider: &ApiProvider) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = vec![("User-Agent".into(), client())];
    for (k, v) in &provider.headers {
        set_header(&mut headers, k, v);
    }
    if provider.fireworks_session_affinity {
        set_header(&mut headers, "x-session-affinity", session_id());
    }
    if provider.protocol == "anthropic-messages" && !headers.iter().any(|(k, _)| k == "anthropic-version") {
        headers.push(("anthropic-version".into(), "2023-06-01".into())); // table `headers` may override
    }
    headers
}

fn set_header(headers: &mut Vec<(String, String)>, key: &str, value: &str) {
    match headers.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = value.to_string(),
        None => headers.push((key.to_string(), value.to_string())),
    }
}

/// the key signs the request however the endpoint expects
fn sign_request(provider: &ApiProvider, headers: &mut Vec<(String, String)>) -> Result<(), String> {
    let key = api_key()?;
    match provider.auth.as_str() {
        "bearer" => set_header(headers, "Authorization", &format!("Bearer {key}")),
        "x-api-key" => set_header(headers, "x-api-key", &key),
        _ => set_header(headers, "api-key", &key),
    }
    Ok(())
}

/// the wire demands a JSON-object string in every tool call's arguments: blank
/// or malformed values 400 the request. repaired in place so the next save
/// persists the fix.
pub fn request_body(provider: &ApiProvider, messages: &mut [Value], tools: Option<&[Value]>) -> Value {
    for m in messages.iter_mut() {
        if m.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(Value::Array(calls)) = m.get_mut("tool_calls") {
                calls.iter_mut().for_each(normalize_tool_call);
            }
        }
    }
    // tool search: the list the toolbox gave, as this request sends it (a list with
    // no deferred tool comes out as it went in)
    let anthropic = provider.protocol == "anthropic-messages";
    let planned: Option<Vec<Value>> = tools.map(|t| search::plan(anthropic, t, messages));
    let tools = planned.as_deref();
    if anthropic {
        return anthropic_body(provider, messages, tools);
    }
    let mut body = json!({"model": provider.model, "messages": openai_attachments(messages), "stream": true,
                          "stream_options": {"include_usage": true}});
    if let Some(tier) = provider.openai_service_tier.as_ref().filter(|t| !t.is_empty()) {
        body["service_tier"] = json!(tier);
    }
    if let Some(effort) = &provider.openai_reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(tools) = tools.filter(|t| !t.is_empty()) {
        body["tools"] = json!(tools);
    }
    body
}

/// a breakpoint on the message's last block (cache_control is legal only on content
/// blocks, never the message dict; thinking blocks take none)
fn mark_last_block(message: &mut Value, cache_control: &Value) {
    if let Some(Value::Array(blocks)) = message.get_mut("content") {
        if let Some(Value::Object(block)) = blocks.last_mut().filter(|b| !is_thinking(b)) {
            block.insert("cache_control".into(), cache_control.clone());
        }
    } else {
        let text = message["content"].clone();
        message["content"] = json!([{"type": "text", "text": text, "cache_control": cache_control}]);
    }
}

/// the request's cache breakpoint: the provider's cache lifetime as `ttl`
/// ("5m" or "1h", passed through as given), or none for the API's default (5m)
fn cache_control(provider: &ApiProvider) -> Value {
    match &provider.anthropic_cache_ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    }
}

/// OpenAI chat messages -> an Anthropic /v1/messages request: the system prompt
/// lifts to `system`; tool results map to tool_result blocks; assistant tool
/// calls to tool_use blocks; cache_control breakpoints on the system block, on the first
/// user message's cache groups (capped by `prompt-cache-points`) and on the final block.
/// A run of consecutive tool messages merges into ONE user message --- every
/// tool_result first, then all the attachment blocks: anthropic merges
/// consecutive same-role messages, and a tool_result not immediately after its
/// tool_use (e.g. after another result's image) 400s the whole request.
fn anthropic_body(provider: &ApiProvider, messages: &[Value], tools: Option<&[Value]>) -> Value {
    let role = |m: &Value| m.get("role").and_then(Value::as_str).unwrap_or("").to_string();
    let system: Vec<String> = messages.iter()
        .filter(|m| role(m) == "system" && truthy(m.get("content").unwrap_or(&Value::Null)))
        .map(|m| m["content"].as_str().map(String::from).unwrap_or_else(|| tpu::pyfmt::py_str(&m["content"])))
        .collect();
    let system = json!(system.join("\n\n"));
    // the second breakpoint: tools then system come first in the cached prefix, so one mark on
    // the system block lets another agent with the same system and tools read them (an empty
    // system takes none: an empty text block is refused)
    let system_body = match system.as_str() {
        Some(text) if !text.is_empty() => json!([{"type": "text", "text": text, "cache_control": cache_control(provider)}]),
        _ => system.clone(),
    };
    let tools: Option<Value> = tools.filter(|t| !t.is_empty()).map(|tools| Value::Array(tools.iter().map(|t| {
        let mut tool = json!({
            "name": t["function"]["name"],
            "description": t["function"].get("description").cloned().unwrap_or(json!("")),
            "input_schema": t["function"].get("parameters").cloned().unwrap_or(json!({})),
        });
        // a deferred tool (see `search`): listed, but not loaded until found
        if t["defer_loading"] == true {
            tool["defer_loading"] = json!(true);
        }
        tool
    }).collect()));
    // with `find-tools` in the list, its results go as tool_reference blocks (to the
    // tools of this very list: a reference to any other is a 400)
    let deferral = tools.as_ref().is_some_and(search::deferral_in);
    let find_calls = if deferral { search::find_call_ids(messages) } else { Default::default() };
    let current: std::collections::HashSet<&str> = tools.as_ref().and_then(Value::as_array).into_iter().flatten()
        .filter_map(|t| t["name"].as_str()).collect();
    // a thinking block is bound to the system prompt and tools it was made under:
    // once they change, it and every earlier block go (dropping the oldest run of
    // blocks is always valid; a gap in the middle is not)
    let prefix = thinking_prefix(&system, tools.as_ref().unwrap_or(&Value::Null));
    let stale = messages.iter().rposition(|m| m.get(ANTHROPIC_CONTENT).is_some()
        && m.get(THINKING_PREFIX).and_then(Value::as_str) != Some(prefix.as_str()));
    let mut converted: Vec<Value> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    let mut attachments: Vec<Value> = Vec::new();
    let mut plan = attachment_plan(messages, true);
    for (i, m) in messages.iter().enumerate() {
        match role(m).as_str() {
            "system" => flush_tool_run(&mut converted, &mut results, &mut attachments),
            "assistant" => {
                flush_tool_run(&mut converted, &mut results, &mut attachments);
                converted.push(anthropic_assistant(m, stale.is_none_or(|s| i > s)));
            }
            "tool" => {
                let mut content = or(m.get("content"), || json!(""));
                if m["tool_call_id"].as_str().is_some_and(|id| find_calls.contains(id)) {
                    if let Some(references) = search::reference_content(&content, &current) {
                        content = references;
                    }
                }
                results.push(json!({"type": "tool_result", "tool_use_id": m.get("tool_call_id").cloned().unwrap_or(Value::Null),
                                    "content": content}));
                attachments.append(&mut plan[i]);
            }
            r => {
                flush_tool_run(&mut converted, &mut results, &mut attachments);
                converted.push(json!({"role": r, "content": or(m.get("content"), || json!(""))}));
            }
        }
    }
    flush_tool_run(&mut converted, &mut results, &mut attachments);
    // the first user message of a new-layout start: its first group blocks take the other two points
    // (4 in all with the system prompt and the last block, the most allowed); `prompt-cache-points`
    // caps them, 0 marks none. An old record has no groups, so it is built as before
    let groups = messages.iter().find(|m| role(m) != "system")
        .and_then(|m| m.get(crate::transcript::CACHE_GROUPS)).and_then(Value::as_u64).unwrap_or(0) as usize;
    if groups > 0 {
        let most = state::config().cache_points.map_or(2, |n| usize::from(n).min(2));
        if let Some(first) = converted.first_mut().and_then(|m| m.get_mut("content")) {
            microprotocol::context::mark_cache_points(first, groups, &cache_control(provider), most);
        }
    }
    if let Some(last) = converted.last_mut() {
        mark_last_block(last, &cache_control(provider));
    }
    let mut body = json!({"model": provider.model, "max_tokens": provider.anthropic_max_tokens.unwrap_or(32_000),
                          "system": system_body, "messages": converted, "stream": true});
    if let Some(effort) = &provider.anthropic_effort {
        body["output_config"] = json!({"effort": effort});
    }
    if let Some(thinking) = &provider.anthropic_thinking {
        body["thinking"] = thinking.clone(); // the config's object, verbatim
    }
    if let Some(tools) = tools {
        body["tools"] = tools;
    }
    body
}

/// the transcript key of an assistant turn that thought: its content blocks in
/// the order received --- thinking blocks verbatim (the API wants them back
/// unchanged), tool_use blocks by id only (the call lives in tool_calls)
pub const ANTHROPIC_CONTENT: &str = "anthropic_content";
/// the fingerprint of the system prompt and tools that turn was made under
pub const THINKING_PREFIX: &str = "thinking_prefix";

fn is_thinking(block: &Value) -> bool {
    matches!(block.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking"))
}

/// FNV-1a over the request's system prompt and its loaded tools: stable across
/// builds, unlike std's DefaultHasher. A deferred tool (`defer_loading`) is left out:
/// the API keeps the cache, and so the thinking, through a change to one (113149 milo-0)
pub(crate) fn thinking_prefix(system: &Value, tools: &Value) -> String {
    // the system prompt's text whether it is sent as a string or as one marked block
    let system = system.get(0).and_then(|b| b.get("text")).unwrap_or(system);
    let loaded = match tools.as_array() {
        Some(list) => Value::Array(list.iter().filter(|t| t["defer_loading"] != json!(true)).cloned().collect()),
        None => tools.clone(),
    };
    let bytes = dumps(system).into_bytes().into_iter().chain([0]).chain(dumps(&loaded).into_bytes());
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}")
}

/// the thinking of these turns can no longer be sent back (compaction rewrote
/// what came before them), so they drop it from the next request on
pub fn unbind_thinking(messages: &mut [Value]) {
    for m in messages {
        if let Some(obj) = m.as_object_mut() {
            obj.remove(THINKING_PREFIX);
        }
    }
}

/// the buffered tool_result and attachment blocks of one run of consecutive
/// tool messages, emitted as a single user message (nothing to emit is a no-op)
fn flush_tool_run(converted: &mut Vec<Value>, results: &mut Vec<Value>, attachments: &mut Vec<Value>) {
    if results.is_empty() {
        return;
    }
    let mut blocks = std::mem::take(results);
    blocks.append(attachments);
    converted.push(json!({"role": "user", "content": blocks}));
}

/// an assistant turn as anthropic blocks: a turn that thought goes back in the
/// order it came (its thinking only while still valid); any other is rebuilt
/// from its text and tool calls
fn anthropic_assistant(m: &Value, keep_thinking: bool) -> Value {
    let calls: Vec<Value> = m.get("tool_calls").and_then(Value::as_array).into_iter().flatten().map(|tc| {
        let raw = tc["function"]["arguments"].as_str().unwrap_or("");
        json!({"type": "tool_use", "id": tc["id"], "name": tc["function"]["name"], "input": tool_call_input(raw)})
    }).collect();
    let content = m.get("content").cloned().unwrap_or(Value::Null);
    let mut blocks: Vec<Value> = Vec::new();
    if let Some(received) = m.get(ANTHROPIC_CONTENT).and_then(Value::as_array) {
        for block in received {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => blocks.extend(calls.iter().find(|c| c["id"] == block["id"]).cloned()),
                _ if is_thinking(block) => if keep_thinking { blocks.push(block.clone()) },
                _ => if block.get("text").is_some_and(truthy) { blocks.push(block.clone()) },
            }
        }
        // a call the received blocks never named still goes back, last
        blocks.extend(calls.iter().filter(|c| !received.iter().any(|b| b["id"] == c["id"])).cloned());
    } else {
        if truthy(&content) {
            blocks.push(json!({"type": "text", "text": content}));
        }
        blocks.extend(calls);
    }
    if blocks.is_empty() {
        // the API rejects empty text blocks but accepts "" or null content
        return json!({"role": "assistant", "content": or(Some(&content), || json!(""))});
    }
    json!({"role": "assistant", "content": blocks})
}

/// a tool call's arguments as a JSON object, or None when it will not parse to
/// one (a stream cut off mid-call); blank reads as {}.
pub fn parsed_tool_arguments(raw: &str) -> Option<Map<String, Value>> {
    let text = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn tool_call_input(raw: &str) -> Value {
    match parsed_tool_arguments(raw) {
        Some(m) => Value::Object(m),
        None => json!({"_malformed_arguments": raw}),
    }
}

/// rewrite one tool call's `arguments` in place to a wire-valid JSON object
/// string, leaving valid non-blank JSON untouched.
pub fn normalize_tool_call(tc: &mut Value) {
    let Some(func) = tc.get_mut("function").filter(|f| f.is_object()) else { return };
    let ok = func.get("arguments").and_then(Value::as_str)
        .is_some_and(|raw| !raw.trim().is_empty() && parsed_tool_arguments(raw).is_some());
    if !ok {
        func["arguments"] = json!("{}");
    }
}

// --- the streaming worker -----------------------------------------------------------

enum Wire {
    /// the first attempt stalled before headers; the second is on its way
    /// (the error's kind, as the notice names it, and its text)
    Retry(&'static str, String),
    /// a per-minute rate limit: the request is sent again after the wait (the
    /// provider's text says what was refused)
    Throttled(Duration, String),
    /// the worker is waiting, and is still there: a reader that has gone is how it knows to stop
    Tick,
    Headers(BTreeMap<String, String>),
    Line(String),
    /// the stream ended (Ok) or broke mid-reply (Err)
    End(Result<(), String>),
    /// a request-level failure before any byte of the reply
    Failed(String),
    /// the same, and a usage limit (its provider is filled in by the reader)
    Limited(String, Limit),
}

#[cfg(test)]
thread_local! {
    /// set by a test that must reach its endpoint directly, whatever proxy
    /// variables the test process inherited (per thread: tests run in parallel)
    pub(crate) static IGNORE_ENV_PROXY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// the proxy for one endpoint: the scheme's proxy variable, `no_proxy` honoured
fn proxy_for(url: &str) -> Option<String> {
    #[cfg(test)]
    if IGNORE_ENV_PROXY.get() {
        return None;
    }
    tpu::net::proxy_for(url)
}

/// an agent for one endpoint: over the Unix socket `socket` when there is one (no
/// TLS, no proxy), else over TCP through `proxy` when there is one. A status of
/// 400 or more is a response, not an error (its body is the reason), and nothing
/// is followed: a redirect is a failure that names its Location
fn agent(proxy: Option<&str>, socket: Option<&Path>) -> ureq::Agent {
    let builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .proxy(None);
    #[cfg(feature = "unix-endpoint")]
    if let Some(socket) = socket {
        return ureq_unix::agent(builder.build(), socket);
    }
    #[cfg(not(feature = "unix-endpoint"))]
    let _ = socket; // unix::route never gives a socket in a build without the feature
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    let proxy = proxy.and_then(|p| ureq::Proxy::new(p).ok());
    builder.tls_config(tls).proxy(proxy).build().into()
}

fn retryable(e: &ureq::Error) -> bool {
    matches!(e, ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::Io(_) | ureq::Error::Timeout(_))
        && !closed_early(e)
}

/// the io error behind a transport failure, if there is one
fn io_cause(e: &ureq::Error) -> Option<&std::io::Error> {
    match e {
        ureq::Error::Io(io) => Some(io),
        _ => None,
    }
}

/// the server hung up on the request before replying: a broken pipe while
/// the body was still being written, or a reset. ureq writes the whole body
/// before reading, so a server that refuses a big body early (a 413) and
/// closes is never heard; sending the same body again gets the same answer
fn closed_early(t: &ureq::Error) -> bool {
    io_cause(t).is_some_and(hung_up)
}

/// the io errors of a peer that hung up. Not ConnectionAborted or an
/// unexpected EOF: those are a server that took the body and closed without
/// replying, which is worth the retry
fn hung_up(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
}

/// a request body's size, as the error names it
fn body_size(bytes: usize) -> String {
    if bytes < 1_000_000 {
        format!("{} KB", bytes.div_ceil(1000))
    } else {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    }
}

/// what a request the server hung up on reads as: the likely cause, and the way out
fn closed_early_message(error: &str, bytes: usize) -> String {
    format!("the server closed the connection before replying to the request ({}), probably because it is over the \
             server's size limit; not retried. If the conversation carries a large image, `/attachments shrink <n>` \
             makes it smaller ({error})", body_size(bytes))
}

fn stream_worker(url: String, proxy: Option<String>, headers: Vec<(String, String)>, body: String, tx: mpsc::Sender<Wire>) {
    // a Unix-socket URL is requested as plain HTTP for its path, over its socket
    let (url, socket) = match unix::route(&url) {
        Ok(routed) => routed,
        Err(message) => {
            let _ = tx.send(Wire::Failed(message));
            return;
        }
    };
    let agent = agent(proxy.as_deref(), socket.as_deref());
    for attempt in 1..=ATTEMPTS {
        let mut request = agent.post(&url).header("Content-Type", "application/json");
        for (k, v) in &headers {
            request = request.header(k.as_str(), v.as_str());
        }
        match request.send(body.as_str()) {
            // a redirect is not followed (the endpoint is the one configured) and is no reply
            Ok(resp) if resp.status().is_redirection() => {
                let reason = resp.status().canonical_reason().unwrap_or("");
                let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("(no Location)");
                let _ = tx.send(Wire::Failed(format!("{} {reason}: redirected to {location}, not followed", resp.status().as_u16())));
                return;
            }
            Ok(resp) if resp.status().as_u16() >= 400 => {
                let code = resp.status().as_u16();
                let reason = resp.status().canonical_reason().unwrap_or("").to_string();
                let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
                let mut text = String::new();
                let _ = resp.into_body().into_reader().take(1_000_000).read_to_string(&mut text);
                let message = format!("{code} {reason}: {}", take_chars(&text, 500));
                match limit::classify(code, &text) {
                    Verdict::Limit(l) => {
                        let _ = tx.send(Wire::Limited(message, l));
                    }
                    // a per-minute limit clears in seconds: wait as the reply says, and ask again
                    Verdict::Rate if attempt < ATTEMPTS => match limit::retry_wait(retry_after.as_deref()) {
                        Some(wait) => {
                            if tx.send(Wire::Throttled(wait, message)).is_ok() && pause(&tx, wait) {
                                continue;
                            }
                        }
                        None => {
                            let _ = tx.send(Wire::Failed(message));
                        }
                    },
                    Verdict::Rate | Verdict::Other => {
                        let _ = tx.send(Wire::Failed(message));
                    }
                }
                return;
            }
            Ok(resp) => {
                let map: BTreeMap<String, String> = resp.headers().iter()
                    .filter_map(|(n, v)| v.to_str().ok().map(|v| (n.as_str().to_lowercase(), v.to_string()))).collect();
                if tx.send(Wire::Headers(map)).is_err() {
                    return;
                }
                let mut reader = BufReader::new(resp.into_body().into_reader());
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw) {
                        Ok(0) => {
                            let _ = tx.send(Wire::End(Ok(())));
                            return;
                        }
                        Ok(_) => {
                            let text = String::from_utf8_lossy(&raw);
                            for line in text.split(['\n', '\r']).filter(|l| !l.is_empty()) {
                                if tx.send(Wire::Line(line.to_string())).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Wire::End(Err(format!("connection broken: {e}"))));
                            return;
                        }
                    }
                }
            }
            Err(e) if attempt < ATTEMPTS && retryable(&e) => {
                if tx.send(Wire::Retry(transport_name(&e), e.to_string())).is_err() {
                    return;
                }
            }
            Err(e) => {
                // a refused tunnel: the proxy's reply names the host and the rule to add
                let message = if matches!(e, ureq::Error::ConnectProxyFailed(_)) {
                    proxy::refusal(&url, proxy.as_deref(), &e.to_string())
                } else if closed_early(&e) {
                    closed_early_message(&e.to_string(), body.len())
                } else {
                    e.to_string()
                };
                let _ = tx.send(Wire::Failed(message));
                return;
            }
        }
    }
}

/// wait out a rate limit, in short steps that tell the reader the worker is still
/// there: false when the reader has gone (a Ctrl-C), and no request should follow
fn pause(tx: &mpsc::Sender<Wire>, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
        if tx.send(Wire::Tick).is_err() {
            return false;
        }
    }
}

/// what a failure to get a response is called in the retry notice: a connection
/// that could not be made (refused, no route, no such socket) is a ConnectionError;
/// every other io error (a silence, a hang-up) and a timeout read as a Timeout
fn transport_name(e: &ureq::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match e {
        ureq::Error::Io(io) if matches!(io.kind(), ConnectionRefused | NotFound | HostUnreachable | NetworkUnreachable | NetworkDown | AddrNotAvailable) => "ConnectionError",
        ureq::Error::Io(_) | ureq::Error::Timeout(_) => "Timeout",
        _ => "ConnectionError",
    }
}

/// the next wire message, or Interrupted when Ctrl-C arrives first
fn next(rx: &mpsc::Receiver<Wire>) -> Result<Option<Wire>, ApiError> {
    loop {
        if tpu::take_abort() {
            return Err(ApiError::Interrupted);
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(w) => return Ok(Some(w)),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// one model request, with the tool-search fallback: a 400 or 422 that names
/// `defer_loading` or `tool_reference` means the provider does not take deferral, so
/// the request is sent again with every tool loaded (and no `find-tools`), and so
/// is every later one this session
pub fn send_to_model(messages: &mut [Value], tools: Option<&[Value]>, echo: bool) -> Result<Value, ApiError> {
    let offered = tools.is_some_and(search::offers_deferral);
    match send_once(messages, tools, echo) {
        Err(ApiError::Failed(message)) if offered && search::rejects_deferral(&message) => {
            search::enter_fallback();
            tracing::info!(error = %crate::clip(&message), "request rejected; retrying without tool search");
            sessionlog::log("tool-search-fallback", json!({"error": crate::clip(&message)}));
            out::emit(Event::Notice { text: "[the provider does not take deferred tools --- loading every tool]".into(),
                                      voice: Voice::Plain, blank_after: false, separate: true,
                                      severity: Severity::Warning, net: None });
            send_once(messages, tools, echo)
        }
        other => other,
    }
}

/// one model request: build, log, sign, stream, reassemble. `messages` is
/// repaired in place (tool-call arguments).
fn send_once(messages: &mut [Value], tools: Option<&[Value]>, echo: bool) -> Result<Value, ApiError> {
    let provider = state::provider();
    let mut headers = request_headers(&provider);
    let body = request_body(&provider, messages, tools);
    sessionlog::log_request(&body);
    sign_request(&provider, &mut headers).map_err(ApiError::Failed)?;
    let t0 = Instant::now();
    let (tx, rx) = mpsc::channel();
    let url = provider.api_url.clone();
    let payload = dumps(&body);
    let proxy = if unix::is_unix(&url) { None } else { proxy_for(&url) }; // on the caller's thread, where a test's opt-out lives
    std::thread::spawn(move || stream_worker(url, proxy, headers, payload, tx));

    let fail = |message: String, t0: Instant| -> ApiError {
        tracing::error!(error = %crate::clip(&message), "request failed");
        log_usage(&json!({}), &BTreeMap::new(), t0.elapsed().as_secs_f64() * 1000.0, Some(&message));
        ApiError::Failed(message)
    };
    let mut attempt_t0 = Instant::now();
    let (resp_headers, latency_ms) = loop {
        match next(&rx)? {
            Some(Wire::Retry(name, error)) => {
                retried(&error, format!("[no response from the model ({name}) --- retrying]"), attempt_t0);
                attempt_t0 = Instant::now();
            }
            Some(Wire::Throttled(wait, error)) => {
                retried(&error, format!("[the provider rate-limited the request --- retrying in {}]", wait_text(wait)), attempt_t0);
                attempt_t0 = Instant::now();
            }
            Some(Wire::Tick) => {}
            Some(Wire::Headers(h)) => break (h, t0.elapsed().as_secs_f64() * 1000.0),
            Some(Wire::Failed(message)) => return Err(fail(message, t0)),
            Some(Wire::Limited(message, mut limit)) => {
                limit.provider = Some(provider.name.clone());
                tracing::warn!(error = %crate::clip(&message), provider = %provider.name, "request stopped by a usage limit");
                sessionlog::log_at(Level::Info, "limit", serde_json::to_value(&limit).unwrap_or(Value::Null));
                log_usage(&json!({}), &BTreeMap::new(), t0.elapsed().as_secs_f64() * 1000.0, Some(&message));
                return Err(ApiError::Limited { message, limit: Box::new(limit) });
            }
            Some(_) | None => return Err(fail("the request ended before any response".into(), t0)),
        }
    };

    let mut view = StreamView::new(echo);
    let anthropic = provider.protocol == "anthropic-messages";
    if anthropic {
        view.prefix = Some(thinking_prefix(&body["system"], body.get("tools").unwrap_or(&Value::Null)));
    }
    let consumed = if anthropic { consume_anthropic(&rx, &mut view) } else { consume_openai(&rx, &mut view) };
    match consumed {
        Ok(()) => {}
        Err(StreamFailure::Interrupted) => return Err(ApiError::Interrupted),
        Err(StreamFailure::Request(message)) => return Err(fail(message, t0)),
        Err(StreamFailure::Parse(message)) => return Err(ApiError::Failed(message)),
    }
    view.flush_thinking();
    if echo && !view.content.is_empty() {
        display_answer(&view.content.concat());
    }
    let data = view.response();
    let usage = data.get("usage").cloned().unwrap_or(json!({}));
    tracing::debug!(latency_ms = latency_ms.round() as i64, provider = %provider.name, "response received");
    log_usage(&usage, &resp_headers, latency_ms, None);
    if let Some(event) = usage_event(&usage, &resp_headers, latency_ms) {
        out::emit(event);
    }
    // the figures only: the reply itself is in the conversation, never in a log line
    sessionlog::log("response", json!({"latency_ms": round1(latency_ms), "usage": data.get("usage").cloned().unwrap_or(json!({})),
                                       "model": data.get("model").cloned().unwrap_or(Value::Null),
                                       "finish_reason": data["choices"][0].get("finish_reason").cloned().unwrap_or(Value::Null)}));
    Ok(data)
}

/// a request that is sent again: the usage row and the log carry the error's own
/// text, and the human a notice
fn retried(error: &str, notice: String, attempt_t0: Instant) {
    tracing::info!(error = %crate::clip(error), "request failed, retrying");
    sessionlog::log_at(Level::Warning, "api-retry", json!({"attempt": 1, "error": crate::clip(error)}));
    log_usage(&json!({}), &BTreeMap::new(), attempt_t0.elapsed().as_secs_f64() * 1000.0, Some(&format!("retried: {error}")));
    out::emit(Event::Notice { text: notice, voice: Voice::Plain, blank_after: false, separate: true, severity: Severity::Warning, net: None });
}

/// a wait, for the notice: whole seconds, rounded up
fn wait_text(wait: Duration) -> String {
    format!("{} s", wait.as_millis().div_ceil(1000))
}

/// the usage event: what a front end needs to show one request/response pair's
/// cost --- the usage-log row's fields on the wire, minus what the row keeps
/// server-side. Emitted only when the provider reported tokens (a failed or
/// usage-less request logs a row but sends no event); fields the provider does
/// not report are omitted, so the display composes from what is present.
fn usage_event(usage: &Value, headers: &BTreeMap<String, String>, latency_ms: f64) -> Option<Event> {
    usage.as_object().filter(|o| !o.is_empty())?;
    let n = |k: &str| get(usage, k).and_then(Value::as_i64);
    let prompt_details = get(usage, "prompt_tokens_details").cloned().unwrap_or(json!({}));
    let completion_details = get(usage, "completion_tokens_details").cloned().unwrap_or(json!({}));
    let header = |k: &str| headers.get(k).map(String::as_str);
    let header_i = |k: &str| header(k).and_then(|v| v.trim().parse::<i64>().ok());
    let input = n("prompt_tokens").or_else(|| n("input_tokens"));
    let cached = prompt_details.get("cached_tokens").and_then(Value::as_i64).or_else(|| header_i("fireworks-cached-prompt-tokens"));
    let output = n("completion_tokens").or_else(|| n("output_tokens"));
    let ttft = header("fireworks-server-time-to-first-token")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .map(|s| (s * 1000.0).round() as i64);
    let event = Event::Usage {
        input,
        cache_read: n("cache_read_input_tokens"),
        cache_created: n("cache_creation_input_tokens"),
        cached,
        output,
        reasoning: completion_details.get("reasoning_tokens").and_then(Value::as_i64),
        latency_ms: Some(latency_ms.round() as i64),
        ttft_ms: ttft,
    };
    let Event::Usage { input, cached, cache_read, cache_created, output, .. } = &event else { return None };
    (input.is_some() || cached.is_some() || cache_read.is_some() || cache_created.is_some() || output.is_some()).then_some(event)
}

enum StreamFailure {
    Interrupted,
    /// the connection broke mid-reply (a usage row records it)
    Request(String),
    /// the stream carried something that is not JSON
    Parse(String),
}

/// the stream's lines, as the consumers read them
fn lines(rx: &mpsc::Receiver<Wire>) -> impl Iterator<Item = Result<String, StreamFailure>> + '_ {
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        match next(rx) {
            Err(_) => {
                done = true;
                Some(Err(StreamFailure::Interrupted))
            }
            Ok(Some(Wire::Line(l))) => Some(Ok(l)),
            Ok(Some(Wire::End(Err(e)))) => {
                done = true;
                Some(Err(StreamFailure::Request(e)))
            }
            Ok(_) => None,
        }
    })
}

fn parse_json(payload: &str) -> Result<Value, StreamFailure> {
    serde_json::from_str(payload).map_err(|e| StreamFailure::Parse(tpu::pyjson::json_error(payload, e)))
}

/// fold normalized openai-chat-completions events into the view
fn consume_openai(rx: &mpsc::Receiver<Wire>, view: &mut StreamView) -> Result<(), StreamFailure> {
    for line in lines(rx) {
        let line = line?;
        let Some(payload) = line.strip_prefix("data: ") else { continue };
        if payload.trim() == "[DONE]" {
            view.finished = true; // the stream's own clean-end marker
            break;
        }
        let chunk = parse_json(payload)?;
        if let Some(usage) = chunk.get("usage").filter(|u| truthy(u)) {
            view.usage = Some(usage.clone());
        }
        for choice in chunk.get("choices").and_then(Value::as_array).into_iter().flatten() {
            view.openai_delta(choice.get("delta").unwrap_or(&json!({})));
            if let Some(reason) = choice.get("finish_reason").filter(|r| truthy(r)) {
                view.finished = true;
                view.stop = json!({"stop_reason": reason});
            }
        }
    }
    Ok(())
}

/// fold typed anthropic-messages events into the view
fn consume_anthropic(rx: &mpsc::Receiver<Wire>, view: &mut StreamView) -> Result<(), StreamFailure> {
    let mut event = String::new();
    for line in lines(rx) {
        let line = line?;
        if let Some(name) = line.strip_prefix("event: ") {
            event = name.to_string();
            continue;
        }
        let Some(payload) = line.strip_prefix("data: ") else { continue };
        let payload = parse_json(payload)?;
        match event.as_str() {
            "message_start" => {
                if let Some(usage) = payload.get("message").and_then(|m| m.get("usage")).filter(|u| truthy(u)) {
                    view.usage = Some(usage.clone());
                }
            }
            "content_block_start" => view.anthropic_block(&payload),
            "content_block_delta" => {
                let delta = payload.get("delta").cloned().unwrap_or(json!({}));
                let index = payload.get("index").and_then(Value::as_i64).unwrap_or(-1);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            view.append_block(index, "text", text);
                            view.emit(text, Delta::Answering);
                        }
                    }
                    Some("thinking_delta") => {
                        // display "omitted" streams one empty delta per block: nothing to show
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            view.append_block(index, "thinking", text);
                            view.emit(text, Delta::Thinking);
                        }
                    }
                    Some("signature_delta") => {
                        view.append_block(index, "signature", delta.get("signature").and_then(Value::as_str).unwrap_or(""));
                    }
                    Some("input_json_delta") => {
                        view.append_arguments(index, delta.get("partial_json").and_then(Value::as_str).unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let mut usage = view.usage.clone().unwrap_or(json!({}));
                if let (Some(obj), Some(Value::Object(more))) = (usage.as_object_mut(), payload.get("usage")) {
                    obj.extend(more.clone());
                }
                view.usage = Some(usage);
                let delta = payload.get("delta").cloned().unwrap_or(json!({}));
                let mut stop = Map::new();
                for key in ["stop_reason", "stop_details"] {
                    if let Some(v) = delta.get(key).filter(|v| !v.is_null()) {
                        stop.insert(key.into(), v.clone());
                    }
                }
                view.stop = Value::Object(stop);
            }
            "error" => {
                // a mid-stream failure (overloaded_error etc.) must not read as a normal end
                let error = payload.get("error").cloned().unwrap_or(json!({}));
                let mut details = Map::new();
                details.insert("type".into(), or(error.get("type"), || json!("api error")));
                if let Some(message) = error.get("message").filter(|m| truthy(m)) {
                    details.insert("message".into(), message.clone());
                }
                view.stop = json!({"stop_reason": "error", "stop_details": details});
                return Ok(());
            }
            "message_stop" => return Ok(()),
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delta {
    Thinking,
    Answering,
}

/// accumulator for one SSE stream: echo state, assembled tool calls, usage,
/// and the terminal stop reason.
struct StreamView {
    echo: bool,
    content: Vec<String>,
    tool_calls: BTreeMap<i64, Value>,
    usage: Option<Value>,
    /// anthropic tool_use blocks arrive whole; openai ones stream by index
    tool_slot: i64,
    stop: Value,
    /// the stream reached finish_reason or [DONE]: it ended cleanly
    finished: bool,
    /// thinking deltas, buffered until a newline completes a line
    line: String,
    /// anthropic content blocks by index, kept when the turn thought
    blocks: BTreeMap<i64, Value>,
    /// the anthropic request's thinking_prefix, stamped on a turn that thought
    prefix: Option<String>,
    /// answer-delta lines are out with no closing answer yet: no thinking dot
    /// may land inside the run (docs/protocol.md § answer-delta, grouping)
    run_open: bool,
}

impl StreamView {
    fn new(echo: bool) -> Self {
        StreamView { echo, content: Vec::new(), tool_calls: BTreeMap::new(), usage: None, tool_slot: 0, stop: json!({}),
                     finished: false, line: String::new(), blocks: BTreeMap::new(), prefix: None, run_open: false }
    }

    fn response(&self) -> Value {
        let mut message = Map::new();
        message.insert("role".into(), json!("assistant"));
        if !self.content.is_empty() {
            message.insert("content".into(), json!(self.content.concat()));
        }
        if !self.tool_calls.is_empty() {
            message.insert("tool_calls".into(), Value::Array(self.tool_calls.values().cloned().collect()));
        }
        if self.blocks.values().any(is_thinking) {
            message.insert(ANTHROPIC_CONTENT.into(), Value::Array(self.blocks.values().cloned().collect()));
            if let Some(prefix) = &self.prefix {
                message.insert(THINKING_PREFIX.into(), json!(prefix));
            }
        }
        let mut response = Map::new();
        response.insert("choices".into(), json!([{"message": Value::Object(message.clone())}]));
        response.insert("usage".into(), normalized_usage(self.usage.as_ref().unwrap_or(&json!({}))));
        if let Value::Object(stop) = &self.stop {
            response.extend(stop.clone());
        }
        // a stream that ends without any finish chunk or [DONE] must not read as a
        // silent refusal: with no stop reason and no clean-end marker, the reply
        // was cut off --- tool calls still count unless their JSON is incomplete
        let unusable = message.get("tool_calls").and_then(Value::as_array).is_some_and(|calls| calls.iter().any(|tc| {
            parsed_tool_arguments(tc["function"]["arguments"].as_str().unwrap_or("")).is_none()
        }));
        if !response.contains_key("stop_reason") && !self.finished && (!message.contains_key("tool_calls") || unusable) {
            response.insert("stop_reason".into(), json!("error"));
            response.insert("stop_details".into(), json!({"type": "stream-truncated"}));
        }
        // after the check: the turn is born wire-valid (blank no-arg calls -> {})
        if let Some(Value::Array(calls)) = response.get_mut("choices").and_then(|c| c[0].get_mut("message")).and_then(|m| m.get_mut("tool_calls")) {
            calls.iter_mut().for_each(normalize_tool_call);
        }
        Value::Object(response)
    }

    fn emit(&mut self, text: &str, state: Delta) {
        if state == Delta::Thinking {
            // live only, never kept: clients show it in the Model Output view;
            // allowed inside an open reply run (docs/protocol.md § thinking-delta)
            if self.echo {
                out::emit(Event::ThinkingDelta { text: text.to_string() });
            }
            self.line.push_str(text);
            while let Some(i) = self.line.find('\n') {
                let done = self.line[..i].to_string();
                self.line = self.line[i + 1..].to_string();
                self.thinking_line_done(&done);
            }
        } else if !self.line.is_empty() {
            self.flush_thinking(); // thinking ended mid-line: log the remainder before the answer
        }
        if state == Delta::Answering {
            self.content.push(text.to_string());
            // every delta streamed here is closed by the response's one answer
            // (send_to_model's display_answer): the content it concatenates
            if self.echo {
                self.run_open = true;
                out::emit(Event::AnswerDelta { text: text.to_string() });
            }
        }
    }

    /// one completed thinking line: when echoing, a blue dot on the terminal ---
    /// cheap progress without printing the reasoning, which is not logged
    /// (none once the answer streams: interleaved thinking after a text block
    /// would put the dot inside the delta run)
    fn thinking_line_done(&self, _line: &str) {
        if self.echo && !self.run_open {
            out::emit(Event::ThinkingDot);
        }
    }

    fn flush_thinking(&mut self) {
        let text = std::mem::take(&mut self.line);
        if !text.is_empty() {
            self.thinking_line_done(&text);
        }
    }

    fn openai_delta(&mut self, delta: &Value) {
        if let Some(thought) = delta.get("reasoning_content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            self.emit(thought, Delta::Thinking);
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            self.emit(text, Delta::Answering);
        }
        for fragment in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            let index = fragment.get("index").and_then(Value::as_i64).unwrap_or(0);
            let slot = self.tool_calls.entry(index)
                .or_insert_with(|| json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}));
            if let Some(id) = fragment.get("id").filter(|v| truthy(v)) {
                slot["id"] = id.clone();
            }
            let func = fragment.get("function").cloned().unwrap_or(json!({}));
            if let Some(name) = func.get("name").filter(|v| truthy(v)) {
                slot["function"]["name"] = name.clone();
            }
            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                let joined = format!("{}{args}", slot["function"]["arguments"].as_str().unwrap_or(""));
                slot["function"]["arguments"] = json!(joined);
            }
        }
    }

    fn anthropic_block(&mut self, payload: &Value) {
        let block = payload.get("content_block").cloned().unwrap_or(json!({}));
        let index = payload.get("index").and_then(Value::as_i64).unwrap_or(self.tool_slot);
        let text = |key: &str| or(block.get(key), || json!(""));
        let kept = match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => {
                self.tool_calls.insert(index, json!({"id": text("id"), "type": "function",
                                                     "function": {"name": text("name"), "arguments": ""}}));
                json!({"type": "tool_use", "id": text("id")})
            }
            Some("text") => json!({"type": "text", "text": text("text")}),
            Some("thinking") => json!({"type": "thinking", "thinking": text("thinking"), "signature": text("signature")}),
            Some("redacted_thinking") => block.clone(),
            _ => return,
        };
        self.blocks.insert(index, kept);
        self.tool_slot = index + 1;
    }

    /// a delta's text onto its block's field
    fn append_block(&mut self, index: i64, key: &str, text: &str) {
        if let Some(field) = self.blocks.get_mut(&index).and_then(|b| b.get_mut(key)) {
            *field = json!(format!("{}{text}", field.as_str().unwrap_or("")));
        }
    }

    fn append_arguments(&mut self, index: i64, partial: &str) {
        if let Some(slot) = self.tool_calls.get_mut(&index) {
            let joined = format!("{}{partial}", slot["function"]["arguments"].as_str().unwrap_or(""));
            slot["function"]["arguments"] = json!(joined);
        }
    }
}

/// the finished answer in one piece: table columns aligned, in the answer colour
fn display_answer(answer: &str) {
    out::emit(Event::Answer { text: answer.to_string() });
}

/// tests/test_api.py, case by case (with a raw SSE server the sessionlog
/// tests share)
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod attachment_tests;
#[cfg(test)]
mod sessionlog_tests;
#[cfg(all(test, feature = "unix-endpoint"))]
mod unix_tests;
#[cfg(all(test, not(feature = "unix-endpoint")))]
mod unix_refused_tests;
