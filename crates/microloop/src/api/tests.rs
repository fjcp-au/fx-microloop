//! The API client: a raw HTTP server on a Unix socket (`$TMPDIR`; the core
//! reaches it through the `unix-endpoint` feature) plays each scripted
//! response (SSE lines, an error status, a dropped connection, a stream
//! broken mid-reply); `out::intercept` captures what the core showed.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use microprotocol_testkit::Acceptor;

use super::*;
use crate::testing::{self, Core};

// --- the scripted server ------------------------------------------------------------

/// what the server does with one request
pub(crate) enum Act {
    /// 200, chunked SSE: each line, then the clean end
    Sse(Vec<String>),
    /// the same with extra response headers
    SseWith(Vec<(&'static str, &'static str)>, Vec<String>),
    /// an error status with this reason phrase and body
    Status(u16, &'static str, &'static str),
    /// the same with a `retry-after` header (in seconds)
    Throttle(u16, &'static str, &'static str, &'static str),
    /// read the request, close without a byte of reply
    Close,
    /// read the headers only, then hang up with the body unread (a server
    /// refusing a body over its size limit)
    HangUp,
    /// 200 and these lines, then the connection dies mid-body
    Break(Vec<String>),
    /// 200 and these lines, then a chunk announced and cut off half way
    Cut(Vec<String>),
    /// 200 and these lines, then silence for this long
    Stall(Vec<String>, Duration),
}

/// an HTTP server on a Unix socket playing one `Act` per connection, recording
/// every request as `{headers (lowercased names), body}`
pub(crate) struct Server {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Value>>>,
    _accept: Acceptor,
}

impl Server {
    pub(crate) fn start(acts: Vec<Act>) -> Server {
        let socket = socket_path();
        let listener = UnixListener::bind(&socket).unwrap_or_else(|e| panic!("bind {}: {e}", socket.display()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&seen);
        let mut acts = std::collections::VecDeque::from(acts);
        let accept = Acceptor::spawn_unix(listener, socket.clone(), move |stream| {
            let act = acts.pop_front().unwrap_or_else(|| Act::Sse(vec!["data: [DONE]".into()]));
            let seen = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _ = serve(stream, act, &seen);
            });
        });
        Server { socket, seen, _accept: accept }
    }

    pub(crate) fn url(&self) -> String {
        microprotocol_testkit::unix_url(&self.socket, "/v1/chat/completions")
    }

    pub(crate) fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }

    /// the JSON body of the i-th request
    pub(crate) fn body(&self, i: usize) -> Value {
        self.requests()[i]["body"].clone()
    }
}

/// a short unique socket path under `$TMPDIR` (a macOS socket path is limited
/// to `MAX_SOCKET_PATH` bytes), the leftover of a crashed run removed
pub(crate) fn socket_path() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("ms-{}-{n}.sock", std::process::id()));
    assert!(path.as_os_str().len() <= microprotocol_testkit::MAX_SOCKET_PATH, "socket path too long: {}", path.display());
    let _ = std::fs::remove_file(&path);
    path
}

fn serve(stream: UnixStream, act: Act, seen: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut headers = Map::new();
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim_end().is_empty() {
            break;
        }
        if let Some((k, v)) = h.trim_end().split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap_or(0);
            }
            headers.insert(k.to_lowercase(), json!(v.trim()));
        }
    }
    if matches!(act, Act::HangUp) {
        let _ = out.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    seen.lock().unwrap().push(json!({"headers": headers, "body": body}));
    let start = |out: &mut UnixStream, extra: &[(&str, &str)]| -> std::io::Result<()> {
        write!(out, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n")?;
        for (k, v) in extra {
            write!(out, "{k}: {v}\r\n")?;
        }
        write!(out, "\r\n")?;
        out.flush()
    };
    let chunk = |out: &mut UnixStream, line: &str| -> std::io::Result<()> {
        let data = format!("{line}\n");
        write!(out, "{:x}\r\n{data}\r\n", data.len())?;
        out.flush()
    };
    match act {
        Act::Close | Act::HangUp => Ok(()),
        Act::Status(code, reason, text) => {
            write!(out, "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())?;
            out.flush()
        }
        Act::Throttle(code, reason, retry_after, text) => {
            write!(out, "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nRetry-After: {retry_after}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())?;
            out.flush()
        }
        Act::Sse(lines) | Act::SseWith(_, lines) if lines.is_empty() => {
            start(&mut out, &[])?;
            write!(out, "0\r\n\r\n")?;
            out.flush()
        }
        Act::Sse(lines) => {
            start(&mut out, &[])?;
            for l in &lines {
                chunk(&mut out, l)?;
            }
            write!(out, "0\r\n\r\n")?;
            out.flush()
        }
        Act::SseWith(extra, lines) => {
            start(&mut out, &extra)?;
            for l in &lines {
                chunk(&mut out, l)?;
            }
            write!(out, "0\r\n\r\n")?;
            out.flush()
        }
        Act::Break(lines) => {
            start(&mut out, &[])?;
            for l in &lines {
                chunk(&mut out, l)?;
            }
            // the connection drops where the next chunk should start (ureq reads
            // an EOF *inside* a chunk as a clean end: see a_cut_inside_a_chunk_surfaces_as_an_error)
            out.shutdown(std::net::Shutdown::Both)
        }
        Act::Cut(lines) => {
            start(&mut out, &[])?;
            for l in &lines {
                chunk(&mut out, l)?;
            }
            write!(out, "ff\r\ndata: {{\"cho")?;
            out.flush()?;
            out.shutdown(std::net::Shutdown::Both)
        }
        Act::Stall(lines, wait) => {
            start(&mut out, &[])?;
            for l in &lines {
                chunk(&mut out, l)?;
            }
            std::thread::sleep(wait);
            Ok(())
        }
    }
}

/// `data: {"choices": [{"delta": ...}], "usage"?: ..., finish_reason?}` --- an openai SSE line
pub(crate) fn sse(delta: Value, usage: Option<Value>, finish: Option<&str>) -> String {
    let mut chunk = json!({"choices": [{"delta": delta}]});
    if let Some(u) = usage {
        chunk["usage"] = u;
    }
    if let Some(f) = finish {
        chunk["choices"][0]["finish_reason"] = json!(f);
    }
    format!("data: {chunk}")
}

pub(crate) fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// --- the fixture ----------------------------------------------------------------------

pub(crate) fn provider(name: &str, protocol: &str, url: &str) -> ApiProvider {
    testing::provider(name, protocol, url)
}

/// a configured core (the testkit's lock held), a scripted server, and the
/// provider (fireworks, openai protocol) pointed at it
pub(crate) struct Fx {
    pub(crate) core: Core,
    pub(crate) server: Server,
}

impl Fx {
    pub(crate) fn new(acts: Vec<Act>) -> Fx {
        let core = Core::new();
        let server = Server::start(acts);
        core.configure(|c| c.provider = Some(provider("fireworks", "openai-chat-completions", &server.url())));
        Fx { core, server }
    }

    pub(crate) fn anthropic(acts: Vec<Act>) -> Fx {
        let fx = Fx::new(acts);
        fx.set(|p| {
            p.name = "anthropic".into();
            p.protocol = "anthropic-messages".into();
            p.auth = "x-api-key".into();
        });
        fx
    }

    /// change the live provider
    pub(crate) fn set(&self, f: impl FnOnce(&mut ApiProvider)) {
        self.core.set(f);
    }

    /// the usage log's rows
    /// the usage rows, after the header line
    pub(crate) fn usage(&self) -> Vec<Value> {
        let mut rows = self.core.env.usage();
        if !rows.is_empty() {
            assert_eq!(rows.remove(0), serde_json::from_str::<Value>(USAGE_LOG_HEADER).unwrap());
        }
        rows
    }
}

/// a tool list, as the toolbox would serve it
pub(crate) fn tool_list() -> Vec<Value> {
    vec![json!({"type": "function", "function": {"name": "read-file", "description": "read a file",
                                                  "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}})]
}

/// send_to_model with its terminal output captured
pub(crate) fn send(messages: Value, tools: Option<&[Value]>, echo: bool) -> (Result<Value, ApiError>, String) {
    let mut messages: Vec<Value> = messages.as_array().cloned().unwrap_or_default();

    crate::out::intercept(|| send_to_model(&mut messages, tools, echo))
}

pub(crate) fn hello() -> Value {
    json!([{"role": "user", "content": "hello"}])
}

fn header<'a>(headers: &'a [(String, String)], key: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// the conversation's attachments dir, created
fn attachments(fx: &Fx) -> std::path::PathBuf {
    let convo = fx.core.env.ms().join(".microspace/convos/c1");
    state::set_conversation(convo.clone());
    let dir = state::attachments_dir();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// --- attachments -------------------------------------------------------------------------

#[test]
fn test_openai_attachments_flush_before_the_next_non_tool_turn() {
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("p.png"), b"\x89PNG-fake");
    let messages = vec![
        json!({"role": "user", "content": "look"}),
        json!({"role": "assistant", "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}),
        json!({"role": "tool", "tool_call_id": "t1", "content": "caption", "attachments": ["p.png"]}),
        json!({"role": "user", "content": "again"}),
    ];
    let out = openai_attachments(&messages);
    let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "user", "user"]);
    let parts = &out[3]["content"];
    assert!(parts[0]["type"] == "text" && parts[0]["text"].as_str().unwrap().contains("caption")); // the tool text rides along
    assert_eq!(parts[0]["text"], "[attachments from tool_call t1]\ncaption");
    assert_eq!(parts[1]["type"], "image_url");
    assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    assert_eq!(out[4], json!({"role": "user", "content": "again"}));
    assert!(out[2].get("attachments").is_none()); // the key never crosses the wire
}

#[test]
fn test_openai_attachments_trailing_images_flush_at_the_end() {
    // "... and again at the end": a tool result that closes the list
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("p.png"), b"\x89PNG");
    let out = openai_attachments(&[json!({"role": "tool", "tool_call_id": "t1", "content": "cap", "attachments": ["p.png"]})]);
    assert_eq!(out.len(), 2);
    assert_eq!(out[1]["role"], "user");
    assert_eq!(out[1]["content"][0]["text"], "[attachments from tool_call t1]\ncap");
}

#[test]
fn test_lift_attachment_edges() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    assert_eq!(lift_attachment("gone.png").unwrap()["text"], "[attachment gone.png removed]"); // missing: a placeholder
    write(&dir.join("big.png"), &vec![b'x'; tpu::ATTACHMENT_MAX_BYTES as usize + 1]);
    assert_eq!(lift_attachment("big.png"), None);
    state::set_conversation(fx.core.env.root.join("no/such"));
    assert_eq!(lift_attachment("x.png").unwrap()["text"], "[attachment x.png removed]"); // no dir: the file is missing too
}

#[test]
fn test_lift_attachment_non_image_types() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    write(&dir.join("d.pdf"), b"%PDF-fake");
    write(&dir.join("n.txt"), b"plain");
    let pdf = lift_attachment("d.pdf").expect("a pdf lifts");
    assert_eq!(pdf["type"], "document");
    assert_eq!(pdf["source"]["media_type"], "application/pdf");
    assert_eq!(lift_attachment("n.txt"), None); // text files lift to nothing
}

#[test]
fn lift_attachment_media_types() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    for (name, media) in [("a.JPG", "image/jpeg"), ("b.jpeg", "image/jpeg"), ("c.gif", "image/gif"), ("d.webp", "image/webp")] {
        write(&dir.join(name), b"x");
        let block = lift_attachment(name).unwrap_or_else(|| panic!("{name} lifts"));
        assert_eq!((block["type"].as_str(), block["source"]["media_type"].as_str()), (Some("image"), Some(media)));
        assert_eq!(block["source"]["data"], "eA==");
    }
    write(&dir.join(".png"), b"x"); // a dotfile has no suffix
    write(&dir.join("trailing."), b"x");
    assert_eq!(lift_attachment(".png"), None);
    assert_eq!(lift_attachment("trailing."), None);
}

#[test]
fn test_lift_attachment_rejects_traversal() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    write(&dir.parent().unwrap().join("outside.png"), b"\x89PNG");
    assert_eq!(lift_attachment("../outside.png"), None); // not inside the dir: skipped
}

#[test]
fn test_attachment_dir_resolves_through_conversations() {
    // the Rust api reads conversation::attachments_dir directly, per call
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    write(&dir.join("p.png"), b"\x89PNG");
    assert!(lift_attachment("p.png").is_some());
    state::set_conversation(fx.core.env.root.join("elsewhere"));
    assert_eq!(lift_attachment("p.png").unwrap()["type"], "text"); // the next call follows the switch: not there
}

#[test]
fn test_lift_attachment_skips_types_the_apis_reject() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    for name in ["d.svg", "d.bmp"] {
        write(&dir.join(name), b"<svg/>");
        assert_eq!(lift_attachment(name), None, "{name}");
    }
}

#[test]
fn test_openai_events_skip_noise_and_stop_at_done() {
    let never = sse(json!({"content": "never"}), None, None);
    let fx = Fx::new(vec![Act::Sse(vec!["".into(), ": keep-alive".into(), "event: x".into(), "data: [DONE]".into(), never])]);
    let (result, _) = send(hello(), None, true);
    let result = result.expect("a clean end");
    assert_eq!(result["choices"][0]["message"], json!({"role": "assistant"})); // nothing after [DONE] is read
    assert!(result.get("stop_reason").is_none()); // [DONE] is the clean-end marker
    drop(fx);
}

#[test]
fn test_openai_attachments_contentless_tool_result_just_lifts_the_image() {
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("p.png"), b"\x89PNG");
    let out = openai_attachments(&[json!({"role": "tool", "tool_call_id": "t1", "content": "", "attachments": ["p.png"]})]);
    assert_eq!(out.len(), 2); // the (empty-text) tool message, then the lifted image as a user turn
    assert_eq!(out[1]["content"][0]["type"], "image_url");
}

#[test]
fn test_openai_attachments_pdf_only_is_not_announced() {
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("d.pdf"), b"%PDF-fake");
    let tool = json!({"role": "tool", "tool_call_id": "t1", "content": "read d.pdf"});
    let mut with = tool.clone();
    with["attachments"] = json!(["d.pdf"]);
    assert_eq!(openai_attachments(&[with]), vec![tool]);
}

#[test]
fn test_openai_attachments_strip_the_cores_private_keys() {
    let _fx = Fx::new(vec![]);
    let private = |m: Value| {
        let mut m = m;
        m["mica_kind"] = json!("shell");
        m["mica_context_messages"] = json!(2);
        m
    };
    let user = json!({"role": "user", "content": "q"});
    let tool = json!({"role": "tool", "tool_call_id": "t1", "content": "r"});
    assert_eq!(openai_attachments(&[private(user.clone()), private(tool.clone())]), vec![user, tool]);
}

#[test]
fn openai_attachments_cap_per_result_and_non_string_content() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    for i in 0..6 {
        write(&dir.join(format!("{i}.png")), b"\x89PNG");
    }
    let names: Vec<String> = (0..6).map(|i| format!("{i}.png")).collect();
    let out = openai_attachments(&[json!({"role": "tool", "tool_call_id": "t", "content": ["x"], "attachments": names})]);
    let parts = out[1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 1 + ATTACHMENT_MAX_RESULTS); // past four the model never saw them anyway
    assert_eq!(parts[0]["text"], "[attachments from tool_call t]\n['x']"); // a non-string content, as py_str renders it
}

// --- anthropic tool runs: every result first, then the attachments ---------------------------------

fn anthropic_provider() -> ApiProvider {
    provider("anthropic", "anthropic-messages", "u")
}

fn tool_uses(ids: &[&str]) -> Value {
    json!({"role": "assistant", "content": "", "tool_calls": ids.iter().map(|id| json!({"id": id, "type": "function",
        "function": {"name": "read-binary", "arguments": "{}"}})).collect::<Vec<_>>()})
}

#[test]
fn test_anthropic_parallel_results_with_images_merge_into_one_user_message() {
    let fx = Fx::new(vec![]);
    let dir = attachments(&fx);
    write(&dir.join("a.png"), b"\x89PNG");
    write(&dir.join("b.png"), b"\x89PNG");
    let messages = vec![json!({"role": "user", "content": "go"}), tool_uses(&["t1", "t2"]),
        json!({"role": "tool", "tool_call_id": "t1", "content": "first", "attachments": ["a.png"]}),
        json!({"role": "tool", "tool_call_id": "t2", "content": "second", "attachments": ["b.png"]})];
    let body = anthropic_body(&anthropic_provider(), &messages, None);
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3); // user, assistant tool_uses, ONE merged user message
    let blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 4); // both results, then both images
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "t1");
    assert_eq!(blocks[1]["type"], "tool_result");
    assert_eq!(blocks[1]["tool_use_id"], "t2");
    assert_eq!(blocks[2]["type"], "image");
    assert_eq!(blocks[2]["source"]["media_type"], "image/png");
    assert_eq!(blocks[3]["type"], "image");
    assert_eq!(blocks[3]["cache_control"], json!({"type": "ephemeral"})); // the breakpoint stays on the last block
}

#[test]
fn test_anthropic_image_result_beside_a_text_only_result_stays_merged() {
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("a.png"), b"\x89PNG");
    let messages = vec![json!({"role": "user", "content": "go"}), tool_uses(&["t1", "t2"]),
        json!({"role": "tool", "tool_call_id": "t1", "content": "with picture", "attachments": ["a.png"]}),
        json!({"role": "tool", "tool_call_id": "t2", "content": "plain"})];
    let body = anthropic_body(&anthropic_provider(), &messages, None);
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    let blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 3); // both results first, then the one image
    assert_eq!(blocks[0]["tool_use_id"], "t1");
    assert_eq!(blocks[1]["tool_use_id"], "t2");
    assert_eq!(blocks[2]["type"], "image");
}

#[test]
fn test_anthropic_single_result_with_an_image_keeps_its_shape() {
    let fx = Fx::new(vec![]);
    write(&attachments(&fx).join("a.png"), b"\x89PNG");
    let messages = vec![json!({"role": "user", "content": "go"}), tool_uses(&["t1"]),
        json!({"role": "tool", "tool_call_id": "t1", "content": "here", "attachments": ["a.png"]})];
    let body = anthropic_body(&anthropic_provider(), &messages, None);
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    let blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2); // result, then its image --- as before the merge
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[1]["type"], "image");
}

#[test]
fn test_anthropic_parallel_text_results_share_one_user_message() {
    let _fx = Fx::new(vec![]);
    let messages = vec![json!({"role": "user", "content": "go"}), tool_uses(&["t1", "t2"]),
        json!({"role": "tool", "tool_call_id": "t1", "content": "one"}),
        json!({"role": "tool", "tool_call_id": "t2", "content": "two"})];
    let body = anthropic_body(&anthropic_provider(), &messages, None);
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3); // a run of tool messages is one user message even with no attachments
    let blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[1]["cache_control"], json!({"type": "ephemeral"}));
}

// --- headers, body, signing -------------------------------------------------------------

#[test]
fn test_request_headers_affinity_and_default_versions() {
    let fx = Fx::new(vec![]);
    let mut p = state::provider();
    p.fireworks_session_affinity = true;
    let headers = request_headers(&p);
    assert_eq!(header(&headers, "x-session-affinity"), Some(session_id()));
    assert_eq!(header(&headers, "User-Agent"), Some(format!("fx-microloop/{} (rust)", env!("CARGO_PKG_VERSION")).as_str()));
    assert_eq!(header(&headers, "anthropic-version"), None);

    let mut anthropic = provider("anthropic", "anthropic-messages", &fx.server.url());
    assert_eq!(header(&request_headers(&anthropic), "anthropic-version"), Some("2023-06-01"));
    anthropic.headers = vec![("anthropic-version".into(), "custom".into())];
    assert_eq!(header(&request_headers(&anthropic), "anthropic-version"), Some("custom")); // the table may override
    anthropic.headers = vec![("User-Agent".into(), "mine".into())];
    assert_eq!(header(&request_headers(&anthropic), "User-Agent"), Some("mine"));
}

#[test]
fn test_request_body_carries_the_service_tier() {
    let fx = Fx::new(vec![]);
    let mut p = state::provider();
    p.openai_service_tier = Some("auto".into());
    let body = request_body(&p, &mut [json!({"role": "user", "content": "x"})], None);
    assert_eq!(body["service_tier"], "auto");
    p.openai_service_tier = Some(String::new()); // empty: falsy, left out
    assert!(request_body(&p, &mut [], None).get("service_tier").is_none());
    drop(fx);
}

#[test]
fn test_sign_request_api_key_header() {
    let fx = Fx::new(vec![]);
    let mut p = state::provider();
    p.auth = "api-key".into();
    let mut headers = vec![];
    sign_request(&p, &mut headers).unwrap();
    assert_eq!(headers, vec![("api-key".to_string(), "fw_test".to_string())]);
    p.auth = "bearer".into();
    sign_request(&p, &mut headers).unwrap();
    assert_eq!(header(&headers, "Authorization"), Some("Bearer fw_test"));
    p.auth = "x-api-key".into();
    sign_request(&p, &mut headers).unwrap();
    assert_eq!(header(&headers, "x-api-key"), Some("fw_test"));
    drop(fx);
}

#[test]
fn test_openai_stream_blank_tool_arguments_are_normalized() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"tool_calls": [{"index": 0, "id": "t1", "type": "function", "function": {"name": "check-code", "arguments": ""}}]}), None, None),
        sse(json!({}), None, Some("tool_calls")),
        "data: [DONE]".into(),
    ])]);
    let result = send(json!([{"role": "user", "content": "check it"}]), None, true).0.unwrap();
    let calls = &result["choices"][0]["message"]["tool_calls"];
    assert_eq!(calls[0]["function"], json!({"name": "check-code", "arguments": "{}"}));
    assert_ne!(result["stop_reason"], "error"); // blank is not truncation: the turn saved
}

#[test]
fn test_openai_stream_truncated_tool_arguments_still_flag_truncation() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(
        json!({"tool_calls": [{"index": 0, "id": "t1", "type": "function", "function": {"name": "run-shell", "arguments": "{\"command\": "}}]}),
        None,
        None,
    )])]);
    let result = send(json!([{"role": "user", "content": "run it"}]), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "error");
    assert_eq!(result["stop_details"]["type"], "stream-truncated");
    assert_eq!(result["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{}"); // normalized after the flag
}

#[test]
fn test_request_body_normalizes_blank_tool_arguments() {
    let fx = Fx::new(vec![]);
    let mut messages = vec![json!({"role": "assistant", "tool_calls": [{"id": "t1", "type": "function",
                                                                       "function": {"name": "check-code", "arguments": ""}}]})];
    request_body(&state::provider(), &mut messages, None);
    assert_eq!(messages[0]["tool_calls"][0]["function"]["arguments"], "{}"); // repaired in place

    let anthropic = provider("anthropic", "anthropic-messages", &fx.server.url());
    let body = request_body(&anthropic, &mut messages, Some(&[]));
    let blocks = &body["messages"][0]["content"];
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[0]["input"], json!({}));
    assert_eq!(messages[0]["tool_calls"][0]["function"]["arguments"], "{}");
    assert!(body.get("tools").is_none()); // an empty tool list is no tools
}

#[test]
fn test_anthropic_stream_tool_use_blocks_accumulate() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t9", "name": "run-shell"}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"command\": \"ls\"}"}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 7, "delta": {"type": "input_json_delta", "partial_json": "orphan"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let result = send(json!([{"role": "user", "content": "run it"}]), None, true).0.unwrap();
    let calls = &result["choices"][0]["message"]["tool_calls"];
    assert_eq!(calls[0]["id"], "t9");
    assert_eq!(calls[0]["function"]["name"], "run-shell");
    assert_eq!(calls[0]["function"]["arguments"], r#"{"command": "ls"}"#); // the orphaned index was dropped
    assert_eq!(calls.as_array().unwrap().len(), 1);
}

#[test]
fn anthropic_tool_use_without_an_index_takes_the_next_slot() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "content_block": {"type": "tool_use", "id": "a", "name": "x"}}"#,
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "content_block": {"type": "tool_use", "id": "b", "name": "y"}}"#,
        "event: message_delta",
        r#"data: {"type": "message_delta", "delta": {"stop_reason": "tool_use"}}"#,
    ]))]);
    let result = send(hello(), None, false).0.unwrap();
    let ids: Vec<&str> = result["choices"][0]["message"]["tool_calls"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(result["stop_reason"], "tool_use");
    assert_eq!(result["choices"][0]["message"]["tool_calls"][1]["function"]["arguments"], "{}"); // blank: born wire-valid
}

// --- helpers -----------------------------------------------------------------------------

#[test]
fn test_int_or_none() {
    assert_eq!(int_or_none(Some("42")), json!(42));
    assert_eq!(int_or_none(Some(" 7 ")), json!(7)); // whitespace is stripped
    assert_eq!(int_or_none(Some("junk")), Value::Null);
    assert_eq!(int_or_none(None), Value::Null);
}

#[test]
fn test_seconds_header_to_ms() {
    assert_eq!(seconds_header_to_ms(Some("0.25")), json!(250.0));
    assert_eq!(seconds_header_to_ms(Some("junk")), Value::Null);
    assert_eq!(seconds_header_to_ms(None), Value::Null);
}

// --- api_key -----------------------------------------------------------------------------

#[test]
fn test_api_key_missing_exits() {
    let fx = Fx::new(vec![]);
    fx.set(|p| p.api_key = None);
    let err = api_key().unwrap_err().to_string();
    assert_eq!(err, "error: no API key for provider 'fireworks'");
    // send_to_model refuses before any request goes out
    let (result, _) = send(hello(), None, true);
    assert!(matches!(result, Err(ApiError::Failed(m)) if m.contains("no API key")));
    assert!(fx.server.requests().is_empty());
}

#[test]
fn test_api_key_present() {
    let _fx = Fx::new(vec![]);
    assert_eq!(api_key().unwrap(), "fw_test");
}

// --- log_usage ---------------------------------------------------------------------------

#[test]
fn test_log_usage_appends_row() {
    let fx = Fx::new(vec![]);
    let headers: BTreeMap<String, String> = [("fireworks-server-time-to-first-token", "0.5"), ("fireworks-server-processing-time", "1.0")]
        .iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    log_usage(&json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
                      "prompt_tokens_details": {"cached_tokens": 8},
                      "completion_tokens_details": {"reasoning_tokens": 2}}), &headers, 1234.5, None);
    let rows = fx.usage();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!((row["prompt_tokens"].clone(), row["cached_prompt_tokens"].clone()), (json!(10), json!(8)));
    assert_eq!((row["reasoning_tokens"].clone(), row["ttft_ms"].clone()), (json!(2), json!(500.0)));
    assert_eq!((row["server_processing_ms"].clone(), row["latency_ms"].clone()), (json!(1000.0), json!(1234.5)));
    assert_eq!(row["model"], "test-model");
    assert_eq!(row["session"].as_str().unwrap().len(), 12);
    assert_eq!(row["provider"], "fireworks");
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["total_tokens"], 15);
    let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["ts", "session", "agent", "trigger", "cache_ttl", "model", "provider", "service_tier",
                      "prompt_tokens", "cached_prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens", "ttft_ms", "server_processing_ms",
                      "latency_ms", "error"]);
}

#[test]
fn log_usage_reads_the_fireworks_cached_tokens_header() {
    let fx = Fx::new(vec![]);
    let headers: BTreeMap<String, String> = [("fireworks-cached-prompt-tokens".to_string(), "64".to_string())].into();
    log_usage(&json!({"prompt_tokens": 100, "completion_tokens": 1}), &headers, 1.0, Some("boom"));
    let row = &fx.usage()[0];
    assert_eq!(row["cached_prompt_tokens"], 64);
    assert_eq!(row["total_tokens"], 101); // computed when the server leaves it out
    assert_eq!(row["error"], "boom");
}

#[test]
fn test_log_usage_maps_anthropic_usage_fields() {
    let fx = Fx::anthropic(vec![]);
    log_usage(&json!({"input_tokens": 10, "output_tokens": 5}), &BTreeMap::new(), 1.0, None);
    let row = &fx.usage()[0];
    assert_eq!((row["prompt_tokens"].clone(), row["completion_tokens"].clone()), (json!(10), json!(5)));
    assert_eq!(row["total_tokens"], 15);
    assert_eq!(row["service_tier"], Value::Null);
}

/// a hit and a write bill differently (0.1x and 1.25x or 2x the base input
/// price), so the row keeps them apart: cached is what was read
#[test]
fn anthropic_usage_rows_log_cache_reads_and_writes_apart() {
    let fx = Fx::anthropic(vec![]);
    log_usage(&json!({"input_tokens": 100, "cache_read_input_tokens": 80, "cache_creation_input_tokens": 15, "output_tokens": 5}),
              &BTreeMap::new(), 1.0, None);
    log_usage(&json!({"input_tokens": 100, "cache_creation_input_tokens": 15, "output_tokens": 5}), &BTreeMap::new(), 1.0, None);
    let rows = fx.usage();
    assert_eq!((rows[0]["cached_prompt_tokens"].clone(), rows[0]["cache_write_tokens"].clone()), (json!(80), json!(15)));
    assert_eq!((rows[1]["cached_prompt_tokens"].clone(), rows[1]["cache_write_tokens"].clone()), (json!(0), json!(15)));
    let keys: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
    assert_eq!(keys[8..12], ["prompt_tokens", "cached_prompt_tokens", "cache_write_tokens", "completion_tokens"]);
}

/// every row names the agent, what started the turn and the cache lifetime asked for
#[test]
fn usage_rows_name_the_agent_the_trigger_and_the_cache_lifetime() {
    let fx = Fx::anthropic(vec![]);
    fx.core.configure(|c| c.agent = Some("engineer".into()));
    state::set_trigger(None);
    log_one();
    state::set_trigger(Some("mail"));
    fx.set(|p| p.anthropic_cache_ttl = Some("1h".into()));
    log_one();
    fx.set(|p| p.protocol = "openai-chat-completions".into());
    log_one();
    let rows = fx.usage();
    let cols = |i: usize| (rows[i]["agent"].clone(), rows[i]["trigger"].clone(), rows[i]["cache_ttl"].clone());
    assert_eq!(cols(0), (json!("engineer"), json!("human"), json!("5m")));
    assert_eq!(cols(1), (json!("engineer"), json!("mail"), json!("1h")));
    assert_eq!(cols(2), (json!("engineer"), json!("mail"), Value::Null));
    state::set_trigger(None);
}

#[test]
fn a_compaction_summary_keeps_the_usage_figures_the_reply_reported() {
    let summary = usage_summary(&json!({"input_tokens": 100, "cache_read_input_tokens": 80, "cache_creation_input_tokens": 15,
                                        "output_tokens": 5}), 12.4).unwrap();
    assert_eq!(serde_json::to_value(&summary).unwrap(), json!({"input": 100, "cache_read": 80, "cache_created": 15, "output": 5, "latency_ms": 12}));
    assert_eq!(usage_summary(&json!({}), 1.0), None);
}

/// no cache fields: no cache columns filled, and no write column at all
#[test]
fn test_log_usage_anthropic_without_cache_fields_logs_null() {
    let fx = Fx::anthropic(vec![]);
    log_usage(&json!({"input_tokens": 10, "output_tokens": 5}), &BTreeMap::new(), 1.0, None);
    assert_eq!(fx.usage()[0]["cached_prompt_tokens"], Value::Null);
    assert!(fx.usage()[0].get("cache_write_tokens").is_none());
}

fn log_one() {
    log_usage(&json!({"prompt_tokens": 1}), &BTreeMap::new(), 1.0, None);
}

#[test]
fn the_usage_log_opens_with_its_header_once() {
    let fx = Fx::new(vec![]);
    log_one();
    log_one();
    let text = std::fs::read_to_string(usage_log_file()).unwrap();
    assert_eq!(text.lines().next(), Some(USAGE_LOG_HEADER));
    assert_eq!(text.matches("mica-usage-log").count(), 1);
    assert_eq!(fx.usage().len(), 2);
    // no temp file left behind
    let names: Vec<String> = std::fs::read_dir(usage_log_file().parent().unwrap()).unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("usage-log")).collect();
    assert_eq!(names, ["usage-log.jsonl"]);
}

#[test]
fn an_empty_usage_log_counts_as_new() {
    let fx = Fx::new(vec![]);
    std::fs::create_dir_all(usage_log_file().parent().unwrap()).unwrap();
    std::fs::write(usage_log_file(), "").unwrap();
    log_one();
    assert_eq!(fx.usage().len(), 1);
    let text = std::fs::read_to_string(usage_log_file()).unwrap();
    assert_eq!(text.lines().next(), Some(USAGE_LOG_HEADER));
}

#[test]
fn test_log_usage_never_breaks_the_request_path() {
    let fx = Fx::new(vec![]);
    std::fs::create_dir_all(usage_log_file()).unwrap(); // the row's file is a directory: the write fails
    log_usage(&json!({}), &BTreeMap::new(), 1.0, None); // swallowed
    assert!(usage_log_file().is_dir());
    drop(fx);
}

// --- send_to_model -----------------------------------------------------------------------

#[test]
fn test_send_to_model_streams_and_parses() {
    let fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"content": "hel"}), None, None),
        sse(json!({"content": "lo!"}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12})), None),
        "data: [DONE]".into(),
    ])]);
    let builtins = tool_list();
    let (result, out) = send(hello(), Some(&builtins), true);
    let result = result.unwrap();
    assert_eq!(result["choices"][0]["message"], json!({"role": "assistant", "content": "hello!"}));
    assert_eq!(result["usage"]["prompt_tokens"], 10);
    let body = fx.server.body(0);
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["tools"], json!(builtins));
    assert_eq!((CONNECT_TIMEOUT, READ_TIMEOUT), (Duration::from_secs(10), Duration::from_secs(120))); // connect, then the longest silence
    assert!(out.contains("hello!"), "{out:?}");
    assert_eq!(out.matches("hello!").count(), 1); // buffered and printed once, not streamed then reprinted
    let headers = &fx.server.requests()[0]["headers"];
    assert_eq!(headers["authorization"], "Bearer fw_test");
    assert_eq!(headers["content-type"], "application/json");
}

/// the shipped build reaches a model over TCP only: the one TCP end-to-end pair
/// (the rest of the suite uses the Unix socket), outside the sandbox for the listener.
/// One connection: read the request, answer a chunked SSE reply; its port
fn tcp_model(lines: &[String]) -> (u16, std::thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut reply = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    for l in lines {
        let data = format!("{l}\n");
        reply.push_str(&format!("{:x}\r\n{data}\r\n", data.len()));
    }
    reply.push_str("0\r\n\r\n");
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = Vec::new();
        let mut length = 0usize;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap() == 0 || h.trim_end().is_empty() {
                break;
            }
            if let Some((k, v)) = h.trim_end().split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse().unwrap_or(0);
                }
            }
            head.extend_from_slice(h.as_bytes());
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        let mut out = stream;
        out.write_all(reply.as_bytes()).unwrap();
        head
    });
    (port, handle)
}

#[test]
fn outside_a_tcp_request_streams_a_reply() {
    let fx = Fx::new(vec![]);
    let (port, model) = tcp_model(&[
        sse(json!({"content": "over tcp"}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 7, "completion_tokens": 2, "total_tokens": 9})), Some("stop")),
        "data: [DONE]".into(),
    ]);
    fx.set(|p| p.api_url = format!("http://127.0.0.1:{port}/v1/chat/completions"));
    // direct, or an inherited proxy answers for the port
    IGNORE_ENV_PROXY.set(true);
    let (result, out) = send(hello(), None, true);
    let result = result.unwrap();
    assert_eq!(result["choices"][0]["message"], json!({"role": "assistant", "content": "over tcp"}));
    assert!(out.contains("over tcp"), "{out:?}");
    let head = String::from_utf8(model.join().unwrap()).unwrap().to_lowercase();
    assert!(head.contains("authorization: bearer fw_test"), "{head}");
    let rows = fx.usage();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["prompt_tokens"], 7);
    assert_eq!(rows[0]["error"], Value::Null);
}

#[test]
fn outside_a_refused_tcp_connection_is_retried_as_a_connection_error() {
    let fx = Fx::new(vec![]);
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed); // nothing listens: connection refused, twice
    fx.set(|p| p.api_url = format!("http://127.0.0.1:{port}/v1"));
    IGNORE_ENV_PROXY.set(true);
    let (result, out) = send(hello(), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure") };
    assert!(out.contains("[no response from the model (ConnectionError) --- retrying]"), "{out:?}");
    let rows = fx.usage();
    let errors: Vec<&str> = rows.iter().map(|r| r["error"].as_str().unwrap()).collect();
    assert_eq!(errors, [format!("retried: {message}").as_str(), message.as_str()]);
}

#[test]
fn test_send_to_model_retries_once_when_no_response_arrives() {
    let fx = Fx::new(vec![Act::Close, Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()])]);
    let (result, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    assert_eq!(result.unwrap()["choices"][0]["message"]["content"], "ok");
    assert_eq!(fx.server.requests().len(), 2);
    // an io error after the connection was made (a hang-up, a silence) reads as Timeout
    assert!(out.contains("[no response from the model (Timeout) --- retrying]"), "{out:?}");
    let rows = fx.usage();
    assert_eq!(rows.len(), 2);
    let retried = rows[0]["error"].as_str().unwrap();
    assert!(retried.starts_with("retried: ") && !retried.starts_with("retried: Timeout:"), "{retried}"); // the error's own text
    assert_eq!(rows[1]["error"], Value::Null);
}

#[test]
fn test_send_to_model_gives_up_after_the_retry_and_logs_the_failure() {
    let fx = Fx::new(vec![]);
    // no socket file: nothing listens, connection refused, twice
    let missing = socket_path();
    fx.set(|p| p.api_url = microprotocol_testkit::unix_url(&missing, "/v1"));
    let (result, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure") };
    assert!(out.contains("[no response from the model (ConnectionError) --- retrying]"), "{out:?}");
    let rows = fx.usage();
    let errors: Vec<&str> = rows.iter().map(|r| r["error"].as_str().unwrap()).collect();
    assert_eq!(errors, [format!("retried: {message}").as_str(), message.as_str()]);
    assert_eq!(rows[1]["prompt_tokens"], Value::Null);
    assert_eq!(rows[1]["provider"], "fireworks");
}

/// a broken pipe or reset means the server hung up on the request: the same
/// body would be refused again, so it is not retried. A reply that never came
/// (the body was sent, then EOF) is not a hang-up: that one is retried
#[test]
fn a_hang_up_is_not_retried() {
    for kind in [std::io::ErrorKind::BrokenPipe, std::io::ErrorKind::ConnectionReset] {
        assert!(hung_up(&std::io::Error::from(kind)), "{kind:?}");
    }
    for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::UnexpectedEof, std::io::ErrorKind::ConnectionRefused,
                 std::io::ErrorKind::ConnectionAborted] {
        assert!(!hung_up(&std::io::Error::from(kind)), "{kind:?}");
    }
}

#[test]
fn a_hang_up_names_the_likely_cause_the_size_and_the_way_out() {
    let message = closed_early_message("Broken pipe (os error 32)", 4_200_000);
    assert!(message.starts_with("the server closed the connection before replying to the request (4.2 MB), \
                                 probably because it is over the server's size limit; not retried."), "{message}");
    assert!(message.contains("`/attachments shrink <n>`"), "{message}");
    assert!(message.ends_with("(Broken pipe (os error 32))"), "{message}");
    assert_eq!(body_size(999_999), "1000 KB");
    assert_eq!(body_size(1), "1 KB");
    assert_eq!(body_size(1_000_000), "1.0 MB");
}

/// the server hangs up with a big body half sent: one attempt, and the error says why
#[test]
fn send_to_model_reports_a_hang_up_mid_send_without_retrying() {
    let fx = Fx::new(vec![Act::HangUp, Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()])]);
    let big = "x".repeat(16_000_000); // far past the socket buffers, so the write is still going when the server hangs up
    let (result, out) = send(json!([{"role": "user", "content": big}]), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure, not a retry that succeeds: {result:?}") };
    assert!(message.starts_with("the server closed the connection before replying to the request (16.0 MB)"), "{message}");
    assert!(!out.contains("retrying"), "{out:?}");
    assert_eq!(fx.usage().len(), 1);
}

#[test]
fn test_send_to_model_logs_an_http_error_without_retrying() {
    let fx = Fx::new(vec![Act::Status(500, "Internal Server Error", "overloaded")]);
    let (result, _) = send(json!([{"role": "user", "content": "go"}]), None, true);
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if m == "500 Internal Server Error: overloaded"), "{result:?}");
    assert_eq!(fx.server.requests().len(), 1); // the server answered: a resend is the human's call
    assert_eq!(fx.usage()[0]["error"], "500 Internal Server Error: overloaded");
}

const CREDIT_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
const CAP_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-12-01 at 00:00 UTC."}}"#;
const RATE_BODY: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed the rate limit for your organization of 30,000 input tokens per minute."}}"#;
const QUOTA_BODY: &str = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;

/// a request refused for a usage limit is not resent, and fails as a `Limited` that names the provider
#[test]
fn a_credit_or_cap_error_fails_as_a_limit_without_a_resend() {
    use microprotocol::limits::LimitKind;
    let cases: [(Act, LimitKind, Option<i64>, &str, String); 4] = [
        (Act::Status(400, "Bad Request", CREDIT_BODY), LimitKind::Credit, None, "Your credit balance is too low", format!("400 Bad Request: {CREDIT_BODY}")),
        (Act::Status(400, "Bad Request", CAP_BODY), LimitKind::Cap, Some(1_796_083_200), "You have reached your specified API usage limits", format!("400 Bad Request: {CAP_BODY}")),
        (Act::Status(402, "Payment Required", "{\"error\":{\"message\":\"Insufficient credits.\",\"code\":402}}"), LimitKind::Credit, None, "Insufficient credits.",
         "402 Payment Required: {\"error\":{\"message\":\"Insufficient credits.\",\"code\":402}}".into()),
        (Act::Throttle(429, "Too Many Requests", "1", QUOTA_BODY), LimitKind::Credit, None, "You exceeded your current quota", format!("429 Too Many Requests: {QUOTA_BODY}")),
    ];
    for (act, kind, resets_at, said, message) in cases {
        let fx = Fx::new(vec![act, Act::Sse(vec![sse(json!({"content": "never"}), None, None), "data: [DONE]".into()])]);
        let (result, out) = send(hello(), None, true);
        let Err(ApiError::Limited { message: got, limit }) = result else { panic!("expected a limit: {result:?}") };
        assert_eq!(got, message);
        assert_eq!((limit.kind, limit.resets_at, limit.provider.as_deref()), (kind, resets_at, Some("fireworks")));
        assert!(limit.message.as_deref().unwrap().contains(said), "{limit:?}");
        assert_eq!(limit.topup, kind == LimitKind::Credit);
        assert_eq!(fx.server.requests().len(), 1); // never sent again
        assert!(!out.contains("retrying"), "{out:?}");
        assert_eq!(fx.usage()[0]["error"], json!(message)); // the usage row carries it, as any failure's
    }
}

/// a per-minute 429 clears in seconds: it is asked again after its `retry-after`, and says so
#[test]
fn a_per_minute_429_is_retried_after_its_retry_after() {
    let fx = Fx::new(vec![Act::Throttle(429, "Too Many Requests", "0", RATE_BODY),
                          Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()])]);
    let (result, out) = send(hello(), None, true);
    assert_eq!(result.unwrap()["choices"][0]["message"]["content"], "ok");
    assert_eq!(fx.server.requests().len(), 2);
    assert!(out.contains("[the provider rate-limited the request --- retrying in 0 s]"), "{out:?}");
    let rows = fx.usage();
    assert_eq!(rows[0]["error"], json!(format!("retried: 429 Too Many Requests: {RATE_BODY}")));
    assert_eq!(rows[1]["error"], Value::Null);
}

/// a 429 that comes again fails as it always has, after the existing attempts: no limit, no third request
#[test]
fn a_per_minute_429_that_persists_fails_as_before_with_no_limit() {
    let fx = Fx::new(vec![Act::Throttle(429, "Too Many Requests", "0", RATE_BODY), Act::Throttle(429, "Too Many Requests", "0", RATE_BODY),
                          Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()])]);
    let (result, _) = send(hello(), None, true);
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if *m == format!("429 Too Many Requests: {RATE_BODY}")), "{result:?}");
    assert_eq!(fx.server.requests().len(), 2);
}

/// a `retry-after` too long for a per-minute limit is not waited for: the first answer is the failure
#[test]
fn a_429_asking_for_a_long_wait_is_not_retried() {
    let fx = Fx::new(vec![Act::Throttle(429, "Too Many Requests", "3600", RATE_BODY), Act::Sse(vec!["data: [DONE]".into()])]);
    let (result, out) = send(hello(), None, true);
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if m.starts_with("429 Too Many Requests: ")), "{result:?}");
    assert_eq!(fx.server.requests().len(), 1);
    assert!(!out.contains("retrying"), "{out:?}");
}

/// an overloaded provider (529) and a 5xx are neither a limit nor a rate: as before, one request
#[test]
fn an_overloaded_provider_fails_as_before() {
    let fx = Fx::new(vec![Act::Status(529, "Overloaded", r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#)]);
    let (result, _) = send(hello(), None, true);
    // 529 has no standard reason phrase, so the message's reason is empty, as it was
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if m.starts_with("529 : {")), "{result:?}");
    assert_eq!(fx.server.requests().len(), 1);
}

/// the wait notice reads whole seconds, rounded up
#[test]
fn a_wait_reads_in_whole_seconds_rounded_up() {
    assert_eq!(wait_text(Duration::ZERO), "0 s");
    assert_eq!(wait_text(Duration::from_millis(1)), "1 s");
    assert_eq!(wait_text(Duration::from_millis(1500)), "2 s");
    assert_eq!(wait_text(Duration::from_secs(7)), "7 s");
}

/// a Ctrl-C while the worker waits ends it: it checks the reader is there and stops
#[test]
fn a_waiting_worker_stops_when_its_reader_has_gone() {
    let (tx, rx) = mpsc::channel();
    assert!(pause(&tx, Duration::from_millis(120)));
    assert!(matches!(rx.try_recv(), Ok(Wire::Tick)));
    drop(rx);
    assert!(!pause(&tx, Duration::from_secs(30))); // returns at once, not after thirty seconds
}

#[test]
fn test_send_to_model_logs_a_mid_stream_failure() {
    let fx = Fx::new(vec![Act::Break(vec![sse(json!({"content": "par"}), None, None)])]);
    let (result, _) = send(json!([{"role": "user", "content": "go"}]), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure: {result:?}") };
    let rows = fx.usage();
    assert_eq!(rows.len(), 1); // not resent: deltas were consumed
    assert_eq!(rows[0]["error"], json!(message));
    assert_eq!(fx.server.requests().len(), 1);
}

#[test]
fn test_send_to_model_aligns_a_ragged_answer_table() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"content": "cols:\n\n|a|b|\n|-|-|\n|1|2|"}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 4, "completion_tokens": 4, "total_tokens": 8})), None),
        "data: [DONE]".into(),
    ])]);
    let (result, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    assert_eq!(result.unwrap()["choices"][0]["message"]["content"], "cols:\n\n|a|b|\n|-|-|\n|1|2|"); // the model's text is kept
    assert!(out.contains("cols:"), "{out:?}"); // the answer echoes (alignment is the front end's draw)
}

#[test]
fn test_send_to_model_accumulates_tool_call_fragments() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"tool_calls": [{"index": 0, "id": "t1", "type": "function", "function": {"name": "read-file", "arguments": "{\"pat"}}]}), None, None),
        sse(json!({"tool_calls": [{"index": 0, "function": {"arguments": "h\": \"x.txt\"}"}}]}), None, None),
        sse(json!({"tool_calls": [{"index": 1, "id": "t2", "type": "function", "function": {"name": "ask-human", "arguments": "{}"}}]}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 5, "total_tokens": 5})), None),
        "data: [DONE]".into(),
    ])]);
    let (result, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    let message = result.unwrap()["choices"][0]["message"].clone();
    assert!(message.get("content").is_none());
    let ids: Vec<&str> = message["tool_calls"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["t1", "t2"]);
    assert_eq!(message["tool_calls"][0]["function"]["arguments"], r#"{"path": "x.txt"}"#);
    assert!(!out.contains("hello!"), "{out:?}"); // tool-call-only: no answer block at all
}

#[test]
fn test_send_to_model_streams_thinking_then_answer() {
    let fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "pondering "}), None, None),
        sse(json!({"reasoning_content": "the question"}), None, None),
        sse(json!({"content": "the answer"}), None, None),
        sse(json!({}), Some(json!({"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7})), None),
        "data: [DONE]".into(),
    ])]);
    let (result, out) = send(hello(), None, true);
    assert_eq!(result.unwrap()["choices"][0]["message"], json!({"role": "assistant", "content": "the answer"})); // reasoning is display-only
    assert!(!out.contains("pondering")); // thinking text never printed (its dot is the only trace)
    assert_eq!(out.matches('.').count(), 1); // one dot per logged thinking line
    assert!(out.contains("the answer"));
    drop(fx);
}

#[test]
fn test_send_to_model_thinking_only_tool_call() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "I should call a tool"}), None, None),
        sse(json!({"tool_calls": [{"index": 0, "id": "t1", "type": "function", "function": {"name": "read-file", "arguments": "{}"}}]}), None, None),
        "data: [DONE]".into(),
    ])]);
    let (result, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    let message = result.unwrap()["choices"][0]["message"].clone();
    assert!(message.get("content").is_none());
    assert_eq!(message["tool_calls"][0]["function"]["name"], "read-file");
    assert!(!out.contains("I should call a tool")); // thinking text never printed ...
    assert_eq!(out.matches('.').count(), 1); // ... but its progress dot is
    assert!(!out.contains("hello!") && !out.contains("answer")); // no answer block at all
}

#[test]
fn test_send_to_model_quiet_mode_is_silent() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "quiet\n"}), None, None),
        sse(json!({"content": "hidden"}), None, None),
        "data: [DONE]".into(),
    ])]);
    let (result, out) = send(json!([{"role": "user", "content": "x"}]), None, false);
    assert_eq!(result.unwrap()["choices"][0]["message"]["content"], "hidden");
    assert_eq!(out, "");
}

#[test]
fn test_send_to_model_thinking_dot_tracks_logged_lines() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "one\ntwo"}), None, None),
        sse(json!({"content": "answer"}), None, None),
        "data: [DONE]".into(),
    ])]);
    let (_, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    // "one" completed its line; "two" was flushed just before the answer began --- both logged
    assert_eq!(out.matches('.').count(), 2);
    assert!(!out.contains("one") && !out.contains("two") && out.contains("answer"));
}

#[test]
fn test_send_to_model_answer_opens_on_a_fresh_line_after_dots() {
    let _fx = Fx::new(vec![Act::Sse(vec![
        sse(json!({"reasoning_content": "thinking out loud\n"}), None, None),
        sse(json!({"content": "the answer"}), None, None),
        "data: [DONE]".into(),
    ])]);
    let (_, out) = send(json!([{"role": "user", "content": "go"}]), None, true);
    assert!(out.contains("the answer"), "{out:?}"); // the dots' line ends, then a blank, then the answer
}

fn sent_body(configure: impl FnOnce(&mut ApiProvider), anthropic: bool, messages: Value) -> Value {
    let stop = if anthropic { lines(&["event: message_stop", r#"data: {"type": "message_stop"}"#]) }
               else { vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()] };
    let fx = if anthropic { Fx::anthropic(vec![Act::Sse(stop)]) } else { Fx::new(vec![Act::Sse(stop)]) };
    fx.set(configure);
    send(messages, None, true).0.expect("a reply");
    fx.server.body(0)
}

#[test]
fn test_send_to_model_sends_reasoning_effort_when_configured() {
    let body = sent_body(|p| p.openai_reasoning_effort = Some("high".into()), false, hello());
    assert_eq!(body["reasoning_effort"], "high");
}

#[test]
fn test_send_to_model_passes_glm_effort_levels_through() {
    let body = sent_body(|p| p.openai_reasoning_effort = Some("max".into()), false, hello());
    assert_eq!(body["reasoning_effort"], "max");
}

#[test]
fn test_send_to_model_omits_reasoning_effort_when_unset() {
    let body = sent_body(|_| {}, false, hello());
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn test_send_to_model_anthropic_sends_effort_when_configured() {
    let body = sent_body(|p| p.anthropic_effort = Some("high".into()), true, hello());
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert!(body["max_tokens"].as_i64().unwrap() > 8_000); // the budget lives inside max_tokens
}

#[test]
fn test_send_to_model_anthropic_omits_thinking_when_unset() {
    let body = sent_body(|_| {}, true, hello());
    assert!(body.get("thinking").is_none());
    assert!(body.get("output_config").is_none());
}

/// the provider's cache lifetime rides the one breakpoint, on both of its
/// shapes (a string content made a block, and a run of tool results); unset,
/// the breakpoint names none and the API's default (5m) holds
#[test]
fn anthropic_cache_ttl_rides_the_breakpoint() {
    let body = sent_body(|p| p.anthropic_cache_ttl = Some("1h".into()), true, hello());
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["content"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"})); // on the wire
    let mut provider = anthropic_provider();
    provider.anthropic_cache_ttl = Some("5m".into());
    let run = [json!({"role": "user", "content": "go"}), tool_uses(&["t1"]),
               json!({"role": "tool", "tool_call_id": "t1", "content": "R"})];
    let body = anthropic_body(&provider, &run, None);
    assert_eq!(body["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "5m"}));
    let body = anthropic_body(&anthropic_provider(), &run, None);
    assert_eq!(body["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral"})); // no ttl key at all
}

#[test]
fn anthropic_sends_thinking_when_configured() {
    let thinking = json!({"type": "adaptive", "display": "summarized"});
    let body = sent_body(|p| p.anthropic_thinking = Some(thinking.clone()), true, hello());
    assert_eq!(body["thinking"], thinking); // the config's object, verbatim
}

#[test]
fn openai_never_sends_anthropic_thinking() {
    let body = sent_body(|p| p.anthropic_thinking = Some(json!({"type": "adaptive"})), false, hello());
    assert!(body.get("thinking").is_none());
}

/// an anthropic stream: a thinking block (its deltas, then its signature), a
/// text block and a tool call
fn thinking_stream(deltas: &[&str]) -> Vec<String> {
    let event = |name: &str, data: Value| [format!("event: {name}"), format!("data: {data}")];
    let mut out: Vec<String> = Vec::new();
    out.extend(event("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 6}}})));
    out.extend(event("content_block_start", json!({"type": "content_block_start", "index": 0,
                                                   "content_block": {"type": "thinking", "thinking": ""}})));
    for d in deltas {
        out.extend(event("content_block_delta", json!({"type": "content_block_delta", "index": 0,
                                                       "delta": {"type": "thinking_delta", "thinking": d}})));
    }
    out.extend(event("content_block_delta", json!({"type": "content_block_delta", "index": 0,
                                                   "delta": {"type": "signature_delta", "signature": "sig=="}})));
    out.extend(event("content_block_stop", json!({"type": "content_block_stop", "index": 0})));
    out.extend(event("content_block_start", json!({"type": "content_block_start", "index": 1,
                                                   "content_block": {"type": "text", "text": ""}})));
    out.extend(event("content_block_delta", json!({"type": "content_block_delta", "index": 1,
                                                   "delta": {"type": "text_delta", "text": "reading"}})));
    out.extend(event("content_block_start", json!({"type": "content_block_start", "index": 2,
                                                   "content_block": {"type": "tool_use", "id": "t1", "name": "read-file"}})));
    out.extend(event("content_block_delta", json!({"type": "content_block_delta", "index": 2,
                                                   "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"a\"}"}})));
    out.extend(event("message_stop", json!({"type": "message_stop"})));
    out
}

fn ok_stop() -> Act {
    Act::Sse(lines(&["event: message_stop", r#"data: {"type": "message_stop"}"#]))
}

#[test]
fn anthropic_summarized_thinking_gives_one_dot_per_line() {
    let _fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&["one\ntw", "o\nthree"]))]);
    let (result, out) = send(hello(), None, true);
    assert_eq!(out.matches('.').count(), 3, "{out:?}");
    assert!(!out.contains("three"));
    let message = &result.unwrap()["choices"][0]["message"];
    assert_eq!(message["anthropic_content"], json!([
        {"type": "thinking", "thinking": "one\ntwo\nthree", "signature": "sig=="},
        {"type": "text", "text": "reading"},
        {"type": "tool_use", "id": "t1"},
    ]));
    assert!(message["thinking_prefix"].as_str().is_some_and(|p| p.len() == 16));
}

#[test]
fn anthropic_thinking_is_echoed_as_thinking_deltas_beside_the_dots() {
    let _fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&["one\ntw", "o\nthree"]))]);
    let mut messages: Vec<Value> = hello().as_array().cloned().unwrap_or_default();
    let (result, lines) = crate::out::captured(|| send_to_model(&mut messages, None, true));
    result.unwrap();
    let events: Vec<&Value> = lines.iter().filter(|l| l["type"] == "ui").map(|l| &l["event"]).collect();
    let deltas: Vec<&str> = events.iter().filter(|e| e["type"] == "thinking-delta").filter_map(|e| e["text"].as_str()).collect();
    assert_eq!(deltas, ["one\ntw", "o\nthree"]);
    assert_eq!(events.iter().filter(|e| e["type"] == "thinking-dot").count(), 3); // the dots are unchanged
}

#[test]
fn thinking_deltas_are_not_echoed_when_the_send_does_not_echo() {
    let _fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&["one\n"]))]);
    let mut messages: Vec<Value> = hello().as_array().cloned().unwrap_or_default();
    let (result, lines) = crate::out::captured(|| send_to_model(&mut messages, None, false));
    result.unwrap();
    assert!(lines.iter().all(|l| l["event"]["type"] != "thinking-delta"));
}

#[test]
fn anthropic_omitted_thinking_gives_no_dot_but_keeps_its_signature() {
    let _fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&[""]))]);
    let (result, out) = send(hello(), None, true);
    assert_eq!(out.matches('.').count(), 0, "{out:?}");
    assert_eq!(result.unwrap()["choices"][0]["message"]["anthropic_content"][0],
               json!({"type": "thinking", "thinking": "", "signature": "sig=="}));
}

#[test]
fn anthropic_keeps_redacted_thinking_verbatim() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 0, "content_block": {"type": "redacted_thinking", "data": "opaque"}}"#,
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "hi"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let message = send(hello(), None, true).0.unwrap()["choices"][0]["message"].clone();
    assert_eq!(message["content"], "hi");
    assert_eq!(message["anthropic_content"], json!([{"type": "redacted_thinking", "data": "opaque"}, {"type": "text", "text": "hi"}]));
}

#[test]
fn anthropic_turn_without_thinking_stores_no_blocks() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let message = send(hello(), None, true).0.unwrap()["choices"][0]["message"].clone();
    assert_eq!(message, json!({"role": "assistant", "content": "hi"}));
}

/// a thinking turn, then the next request with its tool result: the second body
fn round_trip(first_system: &str, second_system: &str, second: impl FnOnce(&Fx)) -> Value {
    let fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&["hmm"])), ok_stop()]);
    let tools = tool_list();
    let mut messages = vec![json!({"role": "system", "content": first_system}), json!({"role": "user", "content": "go"})];
    let reply = crate::out::intercept(|| send_to_model(&mut messages, Some(&tools), false)).0.unwrap();
    messages[0] = json!({"role": "system", "content": second_system});
    messages.push(reply["choices"][0]["message"].clone());
    messages.push(json!({"role": "tool", "tool_call_id": "t1", "content": "file a"}));
    second(&fx);
    crate::out::intercept(|| send_to_model(&mut messages, Some(&tools), false)).0.unwrap();
    fx.server.body(1)
}

#[test]
fn anthropic_thinking_blocks_go_back_in_order() {
    let body = round_trip("rules", "rules", |_| {});
    assert_eq!(body["messages"][1], json!({"role": "assistant", "content": [
        {"type": "thinking", "thinking": "hmm", "signature": "sig=="},
        {"type": "text", "text": "reading"},
        {"type": "tool_use", "id": "t1", "name": "read-file", "input": {"path": "a"}},
    ]}));
}

#[test]
fn anthropic_thinking_is_dropped_once_the_system_prompt_changes() {
    let body = round_trip("rules", "new rules", |_| {});
    assert_eq!(body["messages"][1]["content"], json!([
        {"type": "text", "text": "reading"},
        {"type": "tool_use", "id": "t1", "name": "read-file", "input": {"path": "a"}},
    ]));
}

#[test]
fn switching_to_openai_sends_no_anthropic_blocks() {
    let fx = Fx::anthropic(vec![Act::Sse(thinking_stream(&["hmm"])),
                                Act::Sse(vec![sse(json!({"content": "ok"}), None, None), "data: [DONE]".into()])]);
    let mut messages = vec![json!({"role": "user", "content": "go"})];
    let reply = crate::out::intercept(|| send_to_model(&mut messages, None, false)).0.unwrap();
    messages.push(reply["choices"][0]["message"].clone());
    messages.push(json!({"role": "tool", "tool_call_id": "t1", "content": "file a"}));
    fx.set(|p| { p.protocol = "openai-chat-completions".into(); p.auth = "bearer".into(); });
    crate::out::intercept(|| send_to_model(&mut messages, None, false)).0.unwrap();
    let body = fx.server.body(1).to_string();
    assert!(!body.contains("anthropic_content") && !body.contains("thinking_prefix") && !body.contains("sig=="), "{body}");
}

#[test]
fn unbound_thinking_is_dropped_along_with_everything_before_it() {
    let thought = |text: &str, prefix: Option<&str>| {
        let mut m = json!({"role": "assistant", "content": text,
                           "anthropic_content": [{"type": "thinking", "thinking": text, "signature": "s"}, {"type": "text", "text": text}]});
        if let Some(p) = prefix { m["thinking_prefix"] = json!(p); }
        m
    };
    let prefix = thinking_prefix(&json!(""), &Value::Null);
    let mut messages = vec![thought("old", Some(&prefix)), json!({"role": "user", "content": "u"}),
                            thought("mid", Some(&prefix)), json!({"role": "user", "content": "v"}),
                            thought("new", Some(&prefix)), json!({"role": "user", "content": "w"})];
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &messages, None);
    assert!(body["messages"].to_string().matches(r#""type":"thinking""#).count() == 3); // all still bound
    unbind_thinking(&mut messages[2..3]);
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &messages, None);
    let kinds: Vec<Value> = body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant")
        .map(|m| m["content"].as_array().unwrap().iter().map(|b| b["type"].clone()).collect()).collect();
    assert_eq!(kinds, vec![json!(["text"]), json!(["text"]), json!(["thinking", "text"])]); // only the oldest go
}

#[test]
fn anthropic_assistant_appends_a_call_its_blocks_never_named() {
    let m = json!({"role": "assistant", "content": "",
                   "anthropic_content": [{"type": "redacted_thinking", "data": "d"}, {"type": "text", "text": ""}],
                   "tool_calls": [{"id": "t9", "type": "function", "function": {"name": "x", "arguments": "{}"}}]});
    assert_eq!(anthropic_assistant(&m, true)["content"], json!([
        {"type": "redacted_thinking", "data": "d"}, {"type": "tool_use", "id": "t9", "name": "x", "input": {}},
    ]));
    assert_eq!(anthropic_assistant(&m, false)["content"], json!([{"type": "tool_use", "id": "t9", "name": "x", "input": {}}]));
}

#[test]
fn anthropic_thinking_last_takes_no_cache_control() {
    let m = json!({"role": "assistant", "content": "", "thinking_prefix": thinking_prefix(&json!(""), &Value::Null),
                   "anthropic_content": [{"type": "thinking", "thinking": "t", "signature": "s"}]});
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &[m], None);
    assert!(!body.to_string().contains("cache_control"), "{body}");
}

#[test]
fn anthropic_max_tokens_comes_from_the_provider() {
    let body = sent_body(|p| p.anthropic_max_tokens = Some(1234), true, hello());
    assert_eq!(body["max_tokens"], 1234);
}

#[test]
fn test_send_to_model_raises_on_http_error() {
    let _fx = Fx::new(vec![Act::Status(500, "Internal Server Error", "")]);
    let (result, _) = send(hello(), None, true);
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if m.starts_with("500")), "{result:?}");
}

// --- anthropic-messages protocol --------------------------------------------------------

#[test]
fn test_send_to_model_anthropic_protocol() {
    let fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: message_start",
        r#"data: {"type": "message_start", "message": {"usage": {"input_tokens": 6}}}"#,
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi!"}}"#,
        "event: message_delta",
        r#"data: {"type": "message_delta", "usage": {"output_tokens": 3}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let (result, out) = send(hello(), None, true);
    let result = result.unwrap();
    let request = &fx.server.requests()[0];
    assert_eq!(request["body"]["max_tokens"], 32_000); // messages bodies need a cap
    assert_eq!(request["headers"]["anthropic-version"], "2023-06-01"); // keyed to the protocol
    assert_eq!(request["headers"]["x-api-key"], "fw_test"); // auth defaults by protocol
    assert_eq!(result["choices"][0]["message"]["content"], "hi!");
    // anthropic usage is normalized to the OpenAI shape: prompt_tokens = input + cache fields
    assert_eq!(result["usage"], json!({"input_tokens": 6, "output_tokens": 3, "prompt_tokens": 6}));
    assert!(out.contains("hi!"));
}

#[test]
fn test_send_to_model_anthropic_stream_error_becomes_stop_reason() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_start",
        r#"data: {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "par"}}"#,
        "event: error",
        r#"data: {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}"#,
    ]))]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "error");
    assert_eq!(result["stop_details"], json!({"type": "overloaded_error", "message": "Overloaded"}));
}

#[test]
fn anthropic_stream_error_without_details_reads_as_api_error() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&["event: error", r#"data: {"type": "error"}"#]))]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_details"], json!({"type": "api error"}));
}

#[test]
fn test_send_to_model_anthropic_marks_last_message_cacheable() {
    let fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: message_start",
        r#"data: {"type": "message_start", "message": {"usage": {"input_tokens": 6}}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    send(json!([
        {"role": "system", "content": "the rules"},
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": [{"type": "text", "text": "hi"}]},
        {"role": "tool", "tool_call_id": "t1", "content": "result"},
    ]), None, true).0.unwrap();
    let body = fx.server.body(0);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2], json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "result",
                                                                 "cache_control": {"type": "ephemeral"}}]})); // on the final block
    assert!(messages[..2].iter().all(|m| !m.to_string().contains("cache_control")));
    // the second breakpoint, so another agent with the same system and tools reads that prefix
    assert_eq!(body["system"], json!([{"type": "text", "text": "the rules", "cache_control": {"type": "ephemeral"}}]));
}

#[test]
fn test_send_to_model_anthropic_wraps_plain_text_last_message_for_breakpoint() {
    let body = sent_body(|_| {}, true, json!([{"role": "user", "content": "hello"}, {"role": "assistant", "content": "hi there"}]));
    assert_eq!(body["messages"][1], json!({"role": "assistant", "content": [{"type": "text", "text": "hi there",
                                                                               "cache_control": {"type": "ephemeral"}}]}));
}

#[test]
fn test_send_to_model_anthropic_empty_conversation_has_no_breakpoint() {
    let body = sent_body(|_| {}, true, json!([]));
    assert_eq!(body["messages"], json!([]));
}

#[test]
fn test_send_to_model_anthropic_empty_assistant_turn_is_empty_string() {
    let body = sent_body(|_| {}, true, json!([{"role": "user", "content": "hello"}, {"role": "assistant"},
                                              {"role": "user", "content": "try again"}]));
    assert_eq!(body["messages"][1], json!({"role": "assistant", "content": ""}));
    assert_eq!(body["messages"][2]["content"][0]["text"], "try again"); // the breakpoint still lands on the last turn
}

#[test]
fn anthropic_tool_results_carry_their_attachments_and_tools_convert() {
    let fx = Fx::anthropic(vec![Act::Sse(lines(&["event: message_stop", r#"data: {"type": "message_stop"}"#]))]);
    write(&attachments(&fx).join("p.png"), b"\x89PNG");
    let tools = vec![json!({"type": "function", "function": {"name": "f", "description": "does f", "parameters": {"type": "object"}}}),
                     json!({"type": "function", "function": {"name": "g"}})];
    send(json!([{"role": "system", "content": "A"}, {"role": "system", "content": ""}, {"role": "system", "content": "B"},
                {"role": "tool", "tool_call_id": "t1", "content": "", "attachments": ["p.png"]},
                {"role": "user", "content": "go"}]), Some(&tools), true).0.unwrap();
    let body = fx.server.body(0);
    assert_eq!(body["system"][0]["text"], "A\n\nB");
    let first = &body["messages"][0]["content"];
    assert_eq!(first[0], json!({"type": "tool_result", "tool_use_id": "t1", "content": ""}));
    assert_eq!(first[1]["type"], "image");
    assert_eq!(body["tools"], json!([{"name": "f", "description": "does f", "input_schema": {"type": "object"}},
                                     {"name": "g", "description": "", "input_schema": {}}]));
}

#[test]
fn test_send_to_model_anthropic_stop_details_surface() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: message_delta",
        r#"data: {"type": "message_delta", "delta": {"stop_reason": "refusal", "stop_details": {"type": "refusal"}}, "usage": {"output_tokens": 0}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "refusal");
    assert_eq!(result["stop_details"], json!({"type": "refusal"}));
}

#[test]
fn test_send_to_model_openai_normal_finish_is_stop() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(json!({"content": "all good"}), None, None), sse(json!({}), None, Some("stop")),
                                         "data: [DONE]".into()])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["choices"][0]["message"]["content"], "all good");
    assert_eq!(result["stop_reason"], "stop");
}

#[test]
fn test_send_to_model_openai_done_without_finish_is_not_truncated() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(json!({"content": "all good"}), None, None), "data: [DONE]".into()])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["choices"][0]["message"]["content"], "all good");
    assert!(result.get("stop_reason").is_none());
}

#[test]
fn test_send_to_model_openai_truncated_stream_surfaces_error() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(json!({"reasoning_content": "half a thought"}), None, None)])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "error");
    assert_eq!(result["stop_details"], json!({"type": "stream-truncated"}));
}

#[test]
fn test_send_to_model_anthropic_truncated_stream_surfaces_error() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "partial"}}"#,
    ]))]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "error");
    assert_eq!(result["stop_details"], json!({"type": "stream-truncated"}));
}

#[test]
fn test_send_to_model_tool_calls_arriving_without_finish_do_not_read_truncated() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(
        json!({"tool_calls": [{"index": 0, "id": "t1", "function": {"name": "run-shell", "arguments": "{}"}}]}), None, None)])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "run-shell");
    assert!(result.get("stop_reason").is_none());
}

#[test]
fn test_send_to_model_openai_content_filter_surfaces() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(json!({"content": ""}), None, Some("content_filter")), "data: [DONE]".into()])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "content_filter");
}

#[test]
fn test_send_to_model_http_error_includes_response_body() {
    let _fx = Fx::new(vec![Act::Status(400, "Bad Request", r#"{"error":{"message":"messages: text content blocks must be non-empty"}}"#)]);
    let (result, _) = send(hello(), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure") };
    assert!(message.contains("text content blocks must be non-empty"), "{message}");
    assert!(message.starts_with("400 Bad Request: "), "{message}");
}

#[test]
fn test_anthropic_assistant_malformed_tool_arguments_do_not_raise() {
    let m = json!({"role": "assistant", "tool_calls": [
        {"id": "t1", "function": {"name": "run-shell", "arguments": "{\"command\": \"ls -\""}},
        {"id": "t2", "function": {"name": "x", "arguments": "[1,2]"}},
        {"id": "t3", "function": {"name": "y", "arguments": ""}},
    ]});
    let converted = anthropic_assistant(&m, true);
    let inputs: Vec<&Value> = converted["content"].as_array().unwrap().iter().map(|b| &b["input"]).collect();
    assert_eq!(inputs[0]["_malformed_arguments"], "{\"command\": \"ls -\"");
    assert_eq!(inputs[1]["_malformed_arguments"], "[1,2]");
    assert_eq!(*inputs[2], json!({}));
}

#[test]
fn test_send_to_model_truncated_mid_tool_call_reads_truncated() {
    let _fx = Fx::new(vec![Act::Sse(vec![sse(
        json!({"tool_calls": [{"index": 0, "id": "t1", "function": {"name": "run-shell", "arguments": "{\"command\": \"ls -\""}}]}), None, None)])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_reason"], "error");
    assert_eq!(result["stop_details"], json!({"type": "stream-truncated"}));
}

#[test]
fn test_anthropic_sse_ignores_noise_and_unknown_events() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        ": keep-alive comment",
        "event: message_start",
        r#"data: {"type": "message_start", "message": {"usage": {"input_tokens": 1}}}"#,
        "event: unknown_event",
        r#"data: {"type": "unknown_event"}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}"#,
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "index": 0, "delta": {"type": "exotic_delta", "text": "x"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["usage"]["input_tokens"], 1); // the noise did not derail the fold
}

#[test]
fn test_anthropic_thinking_lines_stay_silent_in_quiet_mode() {
    let _fx = Fx::anthropic(vec![Act::Sse(lines(&[
        "event: content_block_delta",
        r#"data: {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "pondering\n"}}"#,
        "event: message_stop",
        r#"data: {"type": "message_stop"}"#,
    ]))]);
    let (result, out) = send(hello(), None, false);
    assert_eq!(result.unwrap()["choices"][0]["message"], json!({"role": "assistant"})); // thinking is display-only
    assert_eq!(out, "");
}

#[test]
fn test_anthropic_usage_normalizes_cache_fields_into_prompt_tokens() {
    let raw = json!({"input_tokens": 100, "cache_read_input_tokens": 40, "cache_creation_input_tokens": 7});
    assert_eq!(normalized_usage(&raw)["prompt_tokens"], 147);
    assert_eq!(raw["input_tokens"], 100); // the input is copied, not mutated
    assert_eq!(normalized_usage(&json!({"prompt_tokens": 50}))["prompt_tokens"], 50); // openai shape untouched
}

// --- the worker's edge cases -------------------------------------------------------------

#[test]
fn a_stream_that_is_not_json_fails_without_a_usage_row() {
    let fx = Fx::new(vec![Act::Sse(lines(&["data: {not json"]))]);
    let (result, _) = send(hello(), None, true);
    let Err(ApiError::Failed(message)) = result else { panic!("expected a failure") };
    assert!(message.contains("Expecting property name enclosed in double quotes"), "{message}"); // json_error's wording
    assert!(fx.usage().is_empty()); // a JSONDecodeError is no RequestException: no row
    assert_eq!(ApiError::Failed("x".into()).to_string(), "x");
    assert_eq!(ApiError::Interrupted.to_string(), "interrupted");
}

#[test]
fn ctrl_c_interrupts_a_stalled_stream() {
    let _fx = Fx::new(vec![Act::Stall(vec![], Duration::from_secs(3))]);
    tpu::take_abort();
    let aborter = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(200));
        tpu::request_abort();
    });
    let (result, _) = send(hello(), None, true);
    aborter.join().unwrap();
    // the stalled server sent headers first, so the interrupt lands mid-stream
    assert!(matches!(result, Err(ApiError::Interrupted)), "{result:?}");
    assert!(!tpu::take_abort()); // consumed
}

#[test]
fn ctrl_c_interrupts_before_any_reply() {
    let fx = Fx::new(vec![]);
    let path = socket_path();
    let listener = UnixListener::bind(&path).unwrap(); // accepts (backlog), never answers
    fx.set(|p| p.api_url = microprotocol_testkit::unix_url(&path, "/v1"));
    tpu::take_abort();
    let aborter = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(200));
        tpu::request_abort();
    });
    let (result, _) = send(hello(), None, true);
    aborter.join().unwrap();
    assert!(matches!(result, Err(ApiError::Interrupted)), "{result:?}");
    drop(listener);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn fireworks_timing_headers_reach_the_usage_row() {
    let fx = Fx::new(vec![Act::SseWith(vec![("fireworks-server-time-to-first-token", "0.262"), ("fireworks-cached-prompt-tokens", "12")],
                                       vec![sse(json!({"content": "ok"}), Some(json!({"prompt_tokens": 20, "completion_tokens": 1})), Some("stop")),
                                            "data: [DONE]".into()])]);
    fx.set(|p| p.fireworks_session_affinity = true);
    send(hello(), None, false).0.unwrap();
    let row = &fx.usage()[0];
    assert_eq!(row["ttft_ms"], 262.0);
    assert_eq!(row["cached_prompt_tokens"], 12);
    assert_eq!(fx.server.requests()[0]["headers"]["x-session-affinity"], session_id());
}

#[test]
fn a_cut_inside_a_chunk_surfaces_as_an_error() {
    // ureq's chunked decoder reports an EOF inside a chunk as a broken connection: an
    // api error, never a saved reply, and a usage row that carries the error
    let fx = Fx::new(vec![Act::Cut(vec![sse(json!({"content": "par"}), None, None)])]);
    let (result, _) = send(hello(), None, true);
    assert!(matches!(result, Err(ApiError::Failed(ref m)) if m.starts_with("connection broken")), "{result:?}");
    let rows = fx.usage();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["error"].as_str().unwrap().starts_with("connection broken"), "{rows:?}");
}

#[test]
fn an_empty_stream_is_truncated() {
    let _fx = Fx::new(vec![Act::Sse(vec![])]);
    let result = send(hello(), None, true).0.unwrap();
    assert_eq!(result["stop_details"], json!({"type": "stream-truncated"}));
}

// --- unit cases ------------------------------------------------------------


#[test]
fn tool_call_repair() {
    let mut tc = json!({"id": "1", "function": {"name": "x", "arguments": ""}});
    normalize_tool_call(&mut tc);
    assert_eq!(tc["function"]["arguments"], json!("{}"));
    let mut tc = json!({"id": "1", "function": {"name": "x", "arguments": "{\"a\": 1"}});
    normalize_tool_call(&mut tc);
    assert_eq!(tc["function"]["arguments"], json!("{}"));
    let mut tc = json!({"id": "1", "function": {"name": "x", "arguments": "{\"a\": 1}"}});
    normalize_tool_call(&mut tc);
    assert_eq!(tc["function"]["arguments"], json!("{\"a\": 1}"));
}

#[test]
fn truncation_detection() {
    let mut view = StreamView::new(false);
    view.content.push("partial".into());
    assert_eq!(view.response()["stop_reason"], json!("error"));
    view.finished = true;
    assert!(view.response().get("stop_reason").is_none());
    let mut view = StreamView::new(false);
    view.openai_delta(&json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{\"a\""}}]}));
    assert_eq!(view.response()["stop_details"]["type"], json!("stream-truncated"));
    view.openai_delta(&json!({"tool_calls": [{"index": 0, "function": {"arguments": ": 1}"}}]}));
    let r = view.response();
    assert!(r.get("stop_reason").is_none());
    assert_eq!(r["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], json!("{\"a\": 1}"));
}

#[test]
fn anthropic_conversion() {
    let provider = ApiProvider { name: "a".into(), protocol: "anthropic-messages".into(), auth: "x-api-key".into(),
        api_url: "u".into(), model: "m".into(), api_key: None, anthropic_max_tokens: None, openai_service_tier: None,
        headers: vec![], fireworks_session_affinity: false, anthropic_effort: Some("high".into()), openai_reasoning_effort: None,
        anthropic_thinking: None, anthropic_cache_ttl: None };
    let messages = vec![json!({"role": "system", "content": "S"}), json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "type": "function",
               "function": {"name": "read-file", "arguments": "{\"path\": \"x\"}"}}]}),
        json!({"role": "tool", "tool_call_id": "t1", "content": "R"})];
    let body = anthropic_body(&provider, &messages, Some(&[json!({"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}})]));
    assert_eq!(body["system"], json!([{"type": "text", "text": "S", "cache_control": {"type": "ephemeral"}}]));
    // the thinking fingerprint is the same for the marked block and the bare text
    assert_eq!(thinking_prefix(&body["system"], &body["tools"]), thinking_prefix(&json!("S"), &body["tools"]));
    let empty = anthropic_body(&provider, &[json!({"role": "user", "content": "hi"})], None);
    assert_eq!(empty["system"], json!("")); // an empty system takes no breakpoint
    assert_eq!(body["messages"][1], json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t1",
                                            "name": "read-file", "input": {"path": "x"}}]}));
    assert_eq!(body["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert_eq!(body["tools"][0], json!({"name": "f", "description": "", "input_schema": {"type": "object"}}));
}

#[test]
fn usage_normalization() {
    let u = normalized_usage(&json!({"input_tokens": 10, "cache_read_input_tokens": 5}));
    assert_eq!(u["prompt_tokens"], json!(15));
}

#[test]
fn usage_event_anthropic_shape() {
    let mut h = BTreeMap::new();
    h.insert("fireworks-server-time-to-first-token".into(), "0.412".into());
    let e = usage_event(&json!({"input_tokens": 10, "cache_read_input_tokens": 5,
                                "cache_creation_input_tokens": 2, "output_tokens": 7}), &h, 1234.4);
    assert_eq!(e, Some(Event::Usage { input: Some(10), cache_read: Some(5), cache_created: Some(2),
                                      cached: None, output: Some(7), reasoning: None,
                                      latency_ms: Some(1234), ttft_ms: Some(412) }));
}

#[test]
fn usage_event_openai_shape() {
    let mut h = BTreeMap::new();
    h.insert("fireworks-cached-prompt-tokens".into(), " 8 ".into());
    let e = usage_event(&json!({"prompt_tokens": 20, "completion_tokens": 9,
                                "prompt_tokens_details": {"cached_tokens": 8},
                                "completion_tokens_details": {"reasoning_tokens": 4}}), &h, 99.6);
    assert_eq!(e, Some(Event::Usage { input: Some(20), cache_read: None, cache_created: None,
                                      cached: Some(8), output: Some(9), reasoning: Some(4),
                                      latency_ms: Some(100), ttft_ms: None }));
    // the header fallback fills in when the body omits the detail
    let e = usage_event(&json!({"prompt_tokens": 20, "completion_tokens": 9}), &h, 0.0);
    assert_eq!(e, Some(Event::Usage { input: Some(20), cache_read: None, cache_created: None,
                                      cached: Some(8), output: Some(9), reasoning: None,
                                      latency_ms: Some(0), ttft_ms: None }));
}

#[test]
fn usage_event_needs_tokens() {
    // no usage object at all, or an empty one, or latency only -> no event
    assert_eq!(usage_event(&json!({}), &BTreeMap::new(), 5.0), None);
    let mut h = BTreeMap::new();
    h.insert("fireworks-server-time-to-first-token".into(), "0.2".into());
    assert_eq!(usage_event(&json!({}), &h, 5.0), None);
    assert!(usage_event(&json!({"prompt_tokens": 1}), &BTreeMap::new(), 5.0).is_some());
}

// --- answer-delta: StreamView streams the answer as it arrives ----------------------

/// the serial lock, without Core's fake model (a loopback bind the sandbox
/// refuses): StreamView alone, sandbox-runnable
struct Quiet {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Quiet {
    fn new() -> Quiet {
        Quiet { _lock: microprotocol_testkit::serial() }
    }
}

/// the UI events `f` sent, as (type, text) pairs
fn ui_events(f: impl FnOnce()) -> Vec<(String, String)> {
    crate::out::captured(f).1.iter().filter(|l| l["type"] == "ui").map(|l| {
        (l["event"]["type"].as_str().unwrap_or("").to_string(), l["event"]["text"].as_str().unwrap_or("").to_string())
    }).collect()
}

fn deltas(events: &[(String, String)]) -> Vec<&str> {
    events.iter().filter(|(t, _)| t == "answer-delta").map(|(_, text)| text.as_str()).collect()
}

#[test]
fn answer_deltas_stream_each_openai_piece() {
    let _quiet = Quiet::new();
    let mut view = StreamView::new(true);
    let events = ui_events(|| {
        view.openai_delta(&json!({"reasoning_content": "weighing it up\n"}));
        view.openai_delta(&json!({"content": "Done.\n\n| file "}));
        view.openai_delta(&json!({"content": ""}));
        view.openai_delta(&json!({"content": "|\n"}));
    });
    assert_eq!(deltas(&events), vec!["Done.\n\n| file ", "|\n"]);
    // the run's concatenation is the answer send_to_model closes it with
    assert_eq!(deltas(&events).concat(), view.content.concat());
    assert_eq!(events[0], ("thinking-delta".to_string(), "weighing it up\n".to_string()));
    assert_eq!(events[1].0, "thinking-dot", "thinking before the run, not inside it");
}

#[test]
fn answer_deltas_follow_a_mid_line_thinking_flush() {
    let _quiet = Quiet::new();
    let mut view = StreamView::new(true);
    let events = ui_events(|| {
        view.openai_delta(&json!({"reasoning_content": "no newline"}));
        view.openai_delta(&json!({"content": "Hi"}));
    });
    let kinds: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(kinds, vec!["thinking-delta", "thinking-dot", "answer-delta"]);
    assert_eq!(events[0].1, "no newline");
}

#[test]
fn no_answer_deltas_without_echo() {
    let _quiet = Quiet::new();
    let mut view = StreamView::new(false);
    let events = ui_events(|| {
        view.openai_delta(&json!({"content": "quiet"}));
        view.emit("ly", Delta::Answering);
    });
    assert!(events.is_empty());
    assert_eq!(view.content.concat(), "quietly");
}

#[test]
fn no_thinking_dot_inside_an_open_run() {
    let _quiet = Quiet::new();
    let mut view = StreamView::new(true);
    let events = ui_events(|| {
        view.emit("first thought\n", Delta::Thinking);
        view.emit("Part one. ", Delta::Answering);
        // interleaved thinking after a text block of the same response
        view.emit("second thought\n", Delta::Thinking);
        view.emit("third", Delta::Thinking);
        view.emit("Part two.", Delta::Answering);
        view.flush_thinking();
    });
    let kinds: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    // thinking inside the open run is a delta but never a dot
    assert_eq!(kinds, vec!["thinking-delta", "thinking-dot", "answer-delta", "thinking-delta", "thinking-delta", "answer-delta"]);
    let thoughts: Vec<&str> = events.iter().filter(|(t, _)| t == "thinking-delta").map(|(_, x)| x.as_str()).collect();
    assert_eq!(thoughts, vec!["first thought\n", "second thought\n", "third"]);
    assert_eq!(deltas(&events).concat(), "Part one. Part two.");
}

// --- tool search: the fallback ------------------------------------------------------------------

fn deferred_toolbox() -> Vec<Value> {
    let tool = |name: &str, deferred: bool| {
        let mut t = json!({"type": "function", "function": {"name": name, "description": "d", "parameters": {"type": "object"}}});
        if deferred {
            t["_meta"] = json!({"mica/defer": true});
        }
        t
    };
    vec![tool("run-shell", false), tool("web-search", true)]
}

#[test]
fn test_a_400_naming_defer_loading_resends_with_everything_loaded_for_the_session() {
    let fx = Fx::new(vec![
        Act::Status(400, "Bad Request", r#"{"error":{"message":"tools.1.defer_loading: Extra inputs are not permitted"}}"#),
        Act::Sse(vec![sse(json!({"content": "ok"}), None, Some("stop")), "data: [DONE]".into()]),
        Act::Sse(vec![sse(json!({"content": "again"}), None, Some("stop")), "data: [DONE]".into()]),
    ]);
    let tools = deferred_toolbox();
    let (first, _) = send(hello(), Some(&tools), true);
    assert!(first.is_ok(), "{first:?}");
    let (second, _) = send(hello(), Some(&tools), true);
    assert!(second.is_ok(), "{second:?}");
    let names = |body: Value| body["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(fx.server.requests().len(), 3);
    assert_eq!(names(fx.server.body(0)), ["run-shell", "find-tools"]);
    assert_eq!(names(fx.server.body(1)), ["run-shell", "web-search"]);
    assert_eq!(names(fx.server.body(2)), ["run-shell", "web-search"]);
    search::reset_fallback();
}

/// a refused `CONNECT` comes back from ureq as a bare "CONNECT proxy failed": the core
/// asks the proxy again, itself, and the message names the host and quotes the proxy
#[test]
fn outside_a_refused_tunnel_names_the_host_and_quotes_the_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = proxy.local_addr().unwrap().port();
    let denial = "denied by the sandbox network rules: no allow matches 'api.example.com' port 443";
    let server = std::thread::spawn(move || {
        proxy.set_nonblocking(true).unwrap();
        for _ in 0..2 { // ureq's CONNECT, then the core's own
            // a missing second request fails the test in seconds, not at nextest's timeout
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut conn = loop {
                match proxy.accept() {
                    Ok((conn, _)) => break conn,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("the proxy was asked fewer than twice: {e}"),
                }
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // the whole CONNECT head: answering a part of it can reset the connection under ureq
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).map(|n| n == 1).unwrap_or(false) {
                head.push(byte[0]);
            }
            let reply = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{denial}", denial.len());
            conn.write_all(reply.as_bytes()).unwrap();
        }
    });
    let (tx, rx) = mpsc::channel();
    stream_worker("https://api.example.com/v1".into(), Some(format!("http://127.0.0.1:{port}")), vec![], "{}".into(), tx);
    server.join().unwrap();
    let wires: Vec<Wire> = rx.try_iter().collect();
    let [Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
    assert_eq!(message, &format!("the proxy refused api.example.com:443 (403): {denial}"));
}

#[test]
fn test_a_400_that_does_not_name_the_fields_is_not_retried() {
    let fx = Fx::new(vec![Act::Status(400, "Bad Request", r#"{"error":{"message":"messages: text content blocks must be non-empty"}}"#)]);
    let tools = deferred_toolbox();
    let (result, _) = send(hello(), Some(&tools), true);
    assert!(matches!(result, Err(ApiError::Failed(_))));
    assert_eq!(fx.server.requests().len(), 1);
    assert!(!search::in_fallback());
}

// --- the probe of 113149 (milo-0): a deferred tool's change keeps the cache read -----------------

/// one live, non-streamed request to Anthropic: the reply
fn probe_request(url: &str, key: &str, body: &Value) -> Value {
    let proxy = proxy_for(url);
    let mut resp = agent(proxy.as_deref(), None).post(url)
        .header("content-type", "application/json").header("x-api-key", key).header("anthropic-version", "2023-06-01")
        .send(body.to_string().as_str()).expect("the probe's request");
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().expect("a reply body");
    let reply: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"));
    assert_eq!(status, 200, "{reply}");
    reply
}

/// (cache read, cache written) of a reply
fn probe_cache(reply: &Value) -> (i64, i64) {
    let n = |k: &str| reply["usage"][k].as_i64().unwrap_or(0);
    (n("cache_read_input_tokens"), n("cache_creation_input_tokens"))
}

/// The probe's key when `ANTHROPIC_API_KEY` is unset: read from the credentials file, never printed.
fn probe_key_from_credentials() -> String {
    let home = std::env::var("HOME").expect("HOME");
    let path = format!("{home}/.config/fx-agents/secrets/credentials.toml");
    let text = std::fs::read_to_string(&path).expect("credentials.toml");
    let mut in_table = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_table = line == "[inference.providers.anthropic]";
        } else if in_table && line.starts_with("api-key") {
            let value = line.split_once('=').expect("api-key =").1.trim();
            return value.trim_matches('"').to_string();
        }
    }
    panic!("no api-key under [inference.providers.anthropic] in credentials.toml");
}

/// 113149 milo-0, run by hand once, with `ANTHROPIC_API_KEY` set, or else read from the credentials file (`PROBE_MODEL` and `PROBE_URL`
/// are optional): `release-gate` with `unsandboxed: true` and nextest's `--run-ignored only` on this name.
/// Request 1 writes the cache (thinking on, one loaded and one deferred tool). Request 2 adds a
/// deferred tool and changes the other's description, behind a thinking turn: it must read what
/// request 1 wrote. Request 3, the control, changes the loaded tool: it must not.
#[test]
#[ignore = "a live Anthropic run: needs ANTHROPIC_API_KEY and the build queue's slot"]
fn outside_a_deferred_tool_change_keeps_the_cache_read_with_thinking_on() {
    let key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_else(|_| probe_key_from_credentials());
    let url = std::env::var("PROBE_URL").unwrap_or_else(|_| "https://api.anthropic.com/v1/messages".into());
    let model = std::env::var("PROBE_MODEL").unwrap_or_else(|_| "claude-sonnet-4-6".into());
    let tool = |name: &str, description: &str, deferred: bool| {
        let mut t = json!({"name": name, "description": description,
                           "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}});
        if deferred {
            t["defer_loading"] = json!(true);
        }
        t
    };
    // find-tools stays as it is: its description is not what the probe changes
    let find = || tool("find-tools", "Find tools that are not loaded yet.", false);
    let tools_1 = json!([tool("read-file", "read a file", false), tool("web-search", "search the web", true), find()]);
    let tools_2 = json!([tool("read-file", "read a file", false), tool("web-search", "search the web, newer wording", true),
                         tool("memory-search", "search the memory", true), find()]);
    let tools_3 = json!([tool("read-file", "read a file, newer wording", false), tool("web-search", "search the web", true), find()]);
    let system = "You are a careful assistant. Answer in one short sentence. ".repeat(400);
    let user = |text: &str, mark: bool| {
        let mut block = json!({"type": "text", "text": text});
        if mark {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
        json!({"role": "user", "content": [block]})
    };
    let body = |tools: &Value, messages: Vec<Value>| json!({
        "model": model, "max_tokens": 2048, "thinking": {"type": "enabled", "budget_tokens": 1024},
        "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
        "tools": tools, "messages": messages});

    let first = probe_request(&url, &key, &body(&tools_1, vec![user("What is 17 times 23?", true)]));
    let (_, written_1) = probe_cache(&first);
    assert!(written_1 > 1024, "request 1 wrote nothing to the cache: {}", first["usage"]);
    let content = first["content"].clone();
    assert!(content.as_array().unwrap().iter().any(|b| b["type"] == "thinking"), "no thinking turn: {content}");
    let history = |tail: Value| vec![user("What is 17 times 23?", true), json!({"role": "assistant", "content": content}), tail];

    let second = probe_request(&url, &key, &body(&tools_2, history(user("And times 29?", true))));
    let (read_2, _) = probe_cache(&second);
    let third = probe_request(&url, &key, &body(&tools_3, history(user("And times 31?", true))));
    let (read_3, _) = probe_cache(&third);
    eprintln!("probe: request 1 wrote {written_1}; request 2 read {read_2}; control request 3 read {read_3}");
    assert!(read_2 >= written_1, "a deferred tool's change cost the cache: read {read_2} of {written_1} written");
    assert!(read_3 < written_1, "the control read the cache although a loaded tool changed: {read_3}");
}

#[test]
fn test_thinking_prefix_ignores_the_deferred_tools_and_follows_the_loaded_ones() {
    let loaded = json!({"name": "read-file", "description": "reads", "input_schema": {"type": "object"}});
    let deferred = |name: &str, description: &str| json!({"name": name, "description": description,
        "input_schema": {"type": "object"}, "defer_loading": true});
    let system = json!("S");
    let base = json!([loaded, deferred("web-search", "searches")]);
    let prefix = thinking_prefix(&system, &base);
    // a deferred tool added, and another reworded: the prefix stays
    let changed = json!([loaded, deferred("web-search", "searches the web"), deferred("memory-search", "recalls")]);
    assert_eq!(thinking_prefix(&system, &changed), prefix);
    // a loaded tool reworded, or the system prompt: it moves
    let reworded = json!([{"name": "read-file", "description": "reads files", "input_schema": {"type": "object"}},
                          deferred("web-search", "searches")]);
    assert_ne!(thinking_prefix(&system, &reworded), prefix);
    assert_ne!(thinking_prefix(&json!("T"), &base), prefix);
}

/// a first user message in the grouped layout: two group blocks, the text, then the tail block
fn grouped_start() -> Vec<Value> {
    vec![json!({"role": "system", "content": "the rules"}),
         json!({"role": "user", "mica_cache_groups": 2, "content": [
             {"type": "text", "text": "<turn-context>g1</turn-context>"}, {"type": "text", "text": "\n<turn-context>g2</turn-context>"},
             {"type": "text", "text": "\nhello"}, {"type": "text", "text": "<turn-context>tail</turn-context>"}]})]
}

#[test]
fn anthropic_marks_four_cache_points_on_a_grouped_start() {
    let _core = Core::new();
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &grouped_start(), None);
    let blocks = body["messages"][0]["content"].as_array().unwrap();
    let marked: Vec<bool> = blocks.iter().map(|b| b.get("cache_control").is_some()).collect();
    assert_eq!(marked, [true, true, false, true], "{body}"); // two groups, and the last block
    assert!(body["system"][0].get("cache_control").is_some());
    assert_eq!(body.to_string().matches("cache_control").count(), 4, "{body}");
    assert!(!body.to_string().contains("mica_cache_groups"), "{body}");
}

#[test]
fn anthropic_cache_points_setting_zero_marks_only_system_and_last() {
    let core = Core::new();
    core.configure(|c| c.cache_points = Some(0));
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &grouped_start(), None);
    assert_eq!(body.to_string().matches("cache_control").count(), 2, "{body}");
    core.configure(|c| c.cache_points = Some(1));
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &grouped_start(), None);
    assert_eq!(body.to_string().matches("cache_control").count(), 3, "{body}");
}

#[test]
fn anthropic_old_start_marks_no_group_points() {
    let _core = Core::new();
    let messages = [json!({"role": "system", "content": "the rules"}), json!({"role": "user", "content": "hello"})];
    let body = anthropic_body(&testing::provider("a", "anthropic-messages", "http://x"), &messages, None);
    assert_eq!(body.to_string().matches("cache_control").count(), 2, "{body}");
}
