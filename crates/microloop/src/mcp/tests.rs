//! mcp: `call_many` against a toolbox on a socket pair --- the requests go out
//! together, the answers come back in call order, and ^C cancels each open id.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::MutexGuard;
use std::thread::{self, JoinHandle};

use serde_json::{json, Map, Value};

use super::*;

/// install a client whose toolbox is `serve`'s end of a socket pair; the guard
/// keeps the tests one at a time (the client and the abort flag are process-wide)
fn install_toolbox<T: Send + 'static>(serve: impl FnOnce(BufReader<UnixStream>, UnixStream) -> T + Send + 'static)
    -> (MutexGuard<'static, ()>, JoinHandle<T>) {
    let serial = microprotocol_testkit::serial();
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let reader = BufReader::new(ours.try_clone().unwrap());
    *CLIENT.lock().unwrap() = Some(Client { writer: ours, reader, next_id: 0 });
    theirs.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server_reader = BufReader::new(theirs.try_clone().unwrap());
    (serial, thread::spawn(move || serve(server_reader, theirs)))
}

/// the next line of the client, parsed (Null when the client went quiet or closed)
fn next(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(n) if n > 0 => serde_json::from_str(&line).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn reply(writer: &mut UnixStream, request: &Value, text: &str) {
    let line = json!({"jsonrpc": "2.0", "id": request["id"], "result": {"content": [{"type": "text", "text": text}]}});
    writeln!(writer, "{line}").unwrap();
}

fn calls() -> Vec<(String, Map<String, Value>, String)> {
    ["a", "b", "c"].iter().map(|n| ("run-shell".to_string(), json!({"command": n}).as_object().unwrap().clone(), format!("call-{n}"))).collect()
}

fn texts(outcomes: &[Result<Outcome, Interrupted>]) -> Vec<String> {
    outcomes.iter().map(|o| o.as_ref().map(|o| o.text.clone()).unwrap_or_else(|_| "<interrupted>".into())).collect()
}

#[test]
fn call_many_writes_every_request_first_and_keeps_call_order() {
    let (_serial, server) = install_toolbox(|mut reader, mut writer| {
        // all three requests must arrive before any reply is sent
        let requests: Vec<Value> = (0..3).map(|_| next(&mut reader)).collect();
        for request in requests.iter().rev() {
            let text = format!("done {}", request["params"]["arguments"]["command"].as_str().unwrap_or("?"));
            reply(&mut writer, request, &text);
        }
        requests
    });
    let outcomes = call_many(&calls());
    assert_eq!(texts(&outcomes), ["done a", "done b", "done c"]);
    assert!(outcomes.iter().all(|o| o.as_ref().is_ok_and(|o| o.ok)));
    let requests = server.join().unwrap();
    assert_eq!(requests.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(), [json!(1), json!(2), json!(3)]);
    assert!(requests.iter().all(|r| r["method"] == "tools/call"));
    assert_eq!(requests[1]["params"]["_meta"]["mica/callId"], "call-b");
}

#[test]
fn an_abort_cancels_each_open_id_and_keeps_the_replies_already_in() {
    let (_serial, server) = install_toolbox(|mut reader, mut writer| {
        let requests: Vec<Value> = (0..3).map(|_| next(&mut reader)).collect();
        reply(&mut writer, &requests[1], "done b");
        tpu::request_abort();
        // the two cancellations, for the calls still open, in call order
        let cancelled: Vec<Value> = (0..2).map(|_| next(&mut reader)).collect();
        (writer, cancelled)
    });
    tpu::take_abort(); // (a stale flag from another test must not cut this one short)
    let outcomes = call_many(&calls());
    assert_eq!(texts(&outcomes), ["<interrupted>", "done b", "<interrupted>"]);
    let (_writer, cancelled) = server.join().unwrap();
    assert!(cancelled.iter().all(|c| c["method"] == "notifications/cancelled" && c.get("id").is_none()));
    assert_eq!(cancelled.iter().map(|c| c["params"]["requestId"].clone()).collect::<Vec<_>>(), [json!(1), json!(3)]);
    assert!(!tpu::take_abort()); // consumed
}

#[test]
fn a_toolbox_that_hangs_up_fails_the_open_calls_and_keeps_the_answered_ones() {
    let (_serial, server) = install_toolbox(|mut reader, mut writer| {
        let requests: Vec<Value> = (0..3).map(|_| next(&mut reader)).collect();
        reply(&mut writer, &requests[0], "done a");
    });
    let outcomes = call_many(&calls());
    server.join().unwrap();
    assert_eq!(texts(&outcomes), ["done a", "error: the toolbox is gone", "error: the toolbox is gone"]);
    assert_eq!(outcomes[1].as_ref().map(|o| o.ok), Ok(false));
}

#[test]
fn call_many_without_a_toolbox_fails_every_call() {
    let _serial = microprotocol_testkit::serial();
    *CLIENT.lock().unwrap() = None;
    assert_eq!(texts(&call_many(&calls())), ["error: no toolbox is connected"; 3]);
}
