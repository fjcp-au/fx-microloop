//! The core's MCP client: tools come from the toolbox, over its Unix socket.
//!
//! The toolbox forwards each call to microharness, which shows the banner, asks
//! the gate and runs the tool --- so a call can block for as long as the human
//! takes. ^C (the abort flag) cancels the call: the toolbox is told
//! (`notifications/cancelled`) and the call ends as interrupted.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;

use microprotocol::mcp::{META_DEFER, META_WHEN};
use microprotocol_util as tpu;
use microprotocol_util::pyfmt::dumps;
use serde_json::{json, Map, Value};

struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
}

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

#[cfg(test)]
mod tests;

/// a call cut short by ^C
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

/// why a request got no reply
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoReply {
    /// ^C, on an abortable request
    Interrupted,
    /// the socket closed or failed: the toolbox hung up
    Gone,
}

/// connect and initialize; the first line carries the session token
pub fn connect(socket: &str, token: &str) -> Result<(), String> {
    let stream = UnixStream::connect(socket).map_err(|e| format!("cannot connect to the toolbox at {socket}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_millis(50))).map_err(|e| e.to_string())?;
    let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut client = Client { writer: stream, reader, next_id: 0 };
    client.line(&json!({"token": token})).map_err(|e| format!("toolbox handshake: {e}"))?;
    // not abortable, so no reply means the toolbox hung up
    let init = client.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {},
                                                    "clientInfo": {"name": crate::BIN, "version": env!("CARGO_PKG_VERSION")}}), false)
        .map_err(|_| "the toolbox did not answer initialize".to_string())?;
    if init.get("result").is_none() {
        return Err(format!("the toolbox refused initialize: {init}"));
    }
    client.line(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).map_err(|e| e.to_string())?;
    *CLIENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(client);
    Ok(())
}

impl Client {
    fn line(&mut self, message: &Value) -> std::io::Result<()> {
        writeln!(self.writer, "{}", dumps(message))?;
        self.writer.flush()
    }

    /// one request and its response. With `abortable`, ^C cancels it
    fn request(&mut self, method: &str, params: Value, abortable: bool) -> Result<Value, NoReply> {
        self.next_id += 1;
        let id = self.next_id;
        if self.line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).is_err() {
            return Err(NoReply::Gone);
        }
        let mut line = String::new();
        loop {
            if abortable && tpu::take_abort() {
                let _ = self.line(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                                          "params": {"requestId": id, "reason": "interrupted"}}));
                return Err(NoReply::Interrupted);
            }
            match self.reader.read_line(&mut line) {
                Ok(0) => return Err(NoReply::Gone),
                Ok(_) => {
                    let reply = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
                    line.clear();
                    if reply["id"] == json!(id) {
                        return Ok(reply);
                    }
                }
                // the read timeout: a chance to look at the abort flag (a
                // partial line stays in `line` and the next read appends)
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => return Err(NoReply::Gone),
            }
        }
    }

    /// several abortable requests written together, then read until each has
    /// its reply (they may come in any order); the answers are in request
    /// order. ^C sends `notifications/cancelled` for each id still open and
    /// those end `Interrupted`; the replies already in stay as they are
    fn request_many(&mut self, method: &str, params: Vec<Value>) -> Vec<Result<Value, NoReply>> {
        let mut answers: Vec<Option<Result<Value, NoReply>>> = params.iter().map(|_| None).collect();
        let mut open: Vec<(u64, usize)> = Vec::new();
        for (slot, params) in params.into_iter().enumerate() {
            self.next_id += 1;
            let id = self.next_id;
            if self.line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).is_err() {
                answers[slot] = Some(Err(NoReply::Gone));
            } else {
                open.push((id, slot));
            }
        }
        let mut line = String::new();
        while !open.is_empty() {
            if tpu::take_abort() {
                for (id, slot) in open.drain(..) {
                    let _ = self.line(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                                              "params": {"requestId": id, "reason": "interrupted"}}));
                    answers[slot] = Some(Err(NoReply::Interrupted));
                }
                break;
            }
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    for (_, slot) in open.drain(..) {
                        answers[slot] = Some(Err(NoReply::Gone));
                    }
                }
                Ok(_) => {
                    let reply = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
                    line.clear();
                    if let Some(at) = open.iter().position(|(id, _)| reply["id"] == json!(id)) {
                        let (_, slot) = open.remove(at);
                        answers[slot] = Some(Ok(reply));
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => {
                    for (_, slot) in open.drain(..) {
                        answers[slot] = Some(Err(NoReply::Gone));
                    }
                }
            }
        }
        answers.into_iter().map(|a| a.unwrap_or(Err(NoReply::Gone))).collect()
    }
}

fn with_client<T>(f: impl FnOnce(&mut Client) -> T) -> Option<T> {
    CLIENT.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(f)
}

/// the model's tool list, in the OpenAI function shape the loop speaks
pub fn tools() -> Vec<Value> {
    #[cfg(test)]
    if let Some(tools) = test_seam::tools() {
        return tools;
    }
    let reply = with_client(|c| c.request("tools/list", json!({}), false)).and_then(Result::ok).unwrap_or(Value::Null);
    reply["result"]["tools"].as_array().into_iter().flatten().map(|t| {
        let mut tool = json!({
            "type": "function",
            "function": {"name": t["name"], "description": t.get("description").cloned().unwrap_or(json!("")),
                         "parameters": t.get("inputSchema").cloned().unwrap_or(json!({"type": "object"}))},
        });
        // the tool-search flags ride along at the top level (`search::plan` strips them
        // again); a tool with neither carries no `_meta`, so it is as it was before
        let mut meta = Map::new();
        for key in [META_DEFER, META_WHEN] {
            if let Some(value) = t["_meta"].get(key) {
                meta.insert(key.into(), value.clone());
            }
        }
        if !meta.is_empty() {
            tool["_meta"] = Value::Object(meta);
        }
        tool
    }).collect()
}

/// what one tool call came back with
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// the text the model sees
    pub text: String,
    /// the names of the files it attached (already in the conversation's attachments dir)
    pub attachments: Vec<String>,
    /// the tool succeeded: false for a tool error, a refused call or no toolbox
    pub ok: bool,
}

impl Outcome {
    fn failed(text: String) -> Outcome {
        Outcome { text, attachments: Vec::new(), ok: false }
    }
}

/// a plain answer: a success
impl From<(String, Vec<String>)> for Outcome {
    fn from((text, attachments): (String, Vec<String>)) -> Outcome {
        Outcome { text, attachments, ok: true }
    }
}

fn call_params(name: &str, args: &Map<String, Value>, call_id: &str) -> Value {
    json!({"name": name, "arguments": args, "_meta": {"mica/callId": call_id}})
}

/// one tool call through the toolbox
pub fn call(name: &str, args: &Map<String, Value>, call_id: &str) -> Result<Outcome, Interrupted> {
    #[cfg(test)]
    if let Some(result) = test_seam::call(name, args, call_id) {
        return result;
    }
    let params = call_params(name, args, call_id);
    outcome_of(with_client(|c| c.request("tools/call", params, true)))
}

/// several tool calls, written to the toolbox together so the harness can run
/// them side by side, and read until each is answered; the outcomes are in
/// call order. ^C cancels each call still open. Each call is `(name, arguments, call id)`
pub fn call_many(calls: &[(String, Map<String, Value>, String)]) -> Vec<Result<Outcome, Interrupted>> {
    #[cfg(test)]
    if test_seam::installed() {
        test_seam::batch(calls.len());
        return calls.iter().map(|(name, args, call_id)| call(name, args, call_id)).collect();
    }
    let params: Vec<Value> = calls.iter().map(|(name, args, call_id)| call_params(name, args, call_id)).collect();
    match with_client(|c| c.request_many("tools/call", params)) {
        Some(answers) => answers.into_iter().map(|a| outcome_of(Some(a))).collect(),
        None => calls.iter().map(|_| outcome_of(None)).collect(),
    }
}

/// the outcome of one call's reply (`None`: no toolbox is connected)
fn outcome_of(reply: Option<Result<Value, NoReply>>) -> Result<Outcome, Interrupted> {
    let reply = match reply {
        Some(Ok(reply)) => reply,
        Some(Err(NoReply::Interrupted)) => return Err(Interrupted),
        Some(Err(NoReply::Gone)) => return Ok(Outcome::failed("error: the toolbox is gone".into())),
        None => return Ok(Outcome::failed("error: no toolbox is connected".into())),
    };
    if let Some(error) = reply.get("error") {
        return Ok(Outcome::failed(format!("error: {}", error["message"].as_str().unwrap_or("the tool call failed"))));
    }
    let result = &reply["result"];
    let text: Vec<&str> = result["content"].as_array().into_iter().flatten()
        .filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect();
    let names = result["_meta"]["mica/attachments"].as_array().into_iter().flatten()
        .filter_map(|n| n.as_str().map(String::from)).collect();
    Ok(Outcome { text: text.join("\n"), attachments: names, ok: !result["isError"].as_bool().unwrap_or(false) })
}

/// the tests' toolbox: a fixed tool list and a scripted answer per call
#[cfg(test)]
pub mod test_seam {
    use std::cell::RefCell;

    use serde_json::{Map, Value};

    use super::{Interrupted, Outcome};

    type Answer = Box<dyn FnMut(&str, &Map<String, Value>) -> Result<Outcome, Interrupted>>;
    /// one call the fake toolbox saw: (tool, arguments, call id)
    pub type Call = (String, Map<String, Value>, String);

    thread_local! {
        static TOOLS: RefCell<Option<Vec<Value>>> = const { RefCell::new(None) };
        static ANSWER: RefCell<Option<Answer>> = const { RefCell::new(None) };
        static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
        static BATCHES: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    }

    /// clears the fake when dropped
    pub struct Installed;

    impl Drop for Installed {
        fn drop(&mut self) {
            TOOLS.with(|t| t.borrow_mut().take());
            ANSWER.with(|a| a.borrow_mut().take());
            CALLS.with(|c| c.borrow_mut().clear());
            BATCHES.with(|b| b.borrow_mut().clear());
        }
    }

    /// `answer` gives a plain `(text, attachments)` success or a whole `Outcome`
    pub fn install<R: Into<Outcome>>(tools: Vec<Value>,
                                     mut answer: impl FnMut(&str, &Map<String, Value>) -> Result<R, Interrupted> + 'static) -> Installed {
        TOOLS.with(|t| *t.borrow_mut() = Some(tools));
        ANSWER.with(|a| *a.borrow_mut() = Some(Box::new(move |name, args| answer(name, args).map(Into::into))));
        Installed
    }

    /// the calls made since install
    pub fn calls() -> Vec<Call> {
        CALLS.with(|c| c.borrow().clone())
    }

    /// the sizes of the `call_many` batches since install
    pub fn batches() -> Vec<usize> {
        BATCHES.with(|b| b.borrow().clone())
    }

    pub(super) fn batch(size: usize) {
        BATCHES.with(|b| b.borrow_mut().push(size));
    }

    pub(super) fn installed() -> bool {
        ANSWER.with(|a| a.borrow().is_some())
    }

    pub(super) fn tools() -> Option<Vec<Value>> {
        TOOLS.with(|t| t.borrow().clone())
    }

    pub(super) fn call(name: &str, args: &Map<String, Value>, call_id: &str) -> Option<Result<Outcome, Interrupted>> {
        let result = ANSWER.with(|a| a.borrow_mut().as_mut().map(|answer| answer(name, args)))?;
        CALLS.with(|c| c.borrow_mut().push((name.to_string(), args.clone(), call_id.to_string())));
        Some(result)
    }
}
