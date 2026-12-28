//! The Unix-socket endpoint: a model URL of the form `http+unix://<socket>/<path>`,
//! served here by a tiny scripted responder on a socket in `$TMPDIR`, so every test
//! runs inside the sandbox (no TCP bind).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// a responder on a fresh socket: connection n gets reply n (raw bytes), and every
/// request's head and body are kept; the socket file goes with it
struct Responder {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Responder {
    fn serve(replies: Vec<Vec<u8>>) -> Responder {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!("mlu-{}-{}.sock", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        assert!(socket.as_os_str().len() <= 103, "socket path too long for macOS: {}", socket.display());
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let blank = line == "\r\n";
                    head.push_str(&line);
                    if blank {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                kept.lock().unwrap().push((head, String::from_utf8_lossy(&body).into_owned()));
                let mut out = stream;
                let _ = out.write_all(&reply);
                let _ = out.flush();
            }
        });
        Responder { socket, seen }
    }

    /// the model URL for `path` on this socket
    fn url(&self, path: &str) -> String {
        ureq_unix::encode(&self.socket, path)
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        let _ = std::os::unix::net::UnixStream::connect(&self.socket); // wakes an accept still waiting
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn http(status: &str, headers: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}

/// everything the worker sends for one request
fn run(url: &str, body: &str) -> Vec<Wire> {
    let (tx, rx) = mpsc::channel();
    stream_worker(url.to_string(), None, vec![("Authorization".into(), "Bearer k".into())], body.to_string(), tx);
    rx.try_iter().collect()
}

fn lines(wires: &[Wire]) -> Vec<&str> {
    wires.iter().filter_map(|w| if let Wire::Line(l) = w { Some(l.as_str()) } else { None }).collect()
}

#[test]
fn a_request_over_a_socket_is_plain_http_for_the_path_after_it() {
    let model = Responder::serve(vec![http("200 OK", "Content-Type: text/event-stream\r\n", "data: a\n\ndata: b\n\n")]);
    let wires = run(&model.url("/v1/chat/completions?x=1"), "{\"q\":1}");

    let [Wire::Headers(headers), rest @ ..] = &wires[..] else { panic!("no headers first: {}", wires.len()) };
    assert_eq!(headers.get("content-type").map(String::as_str), Some("text/event-stream"));
    assert_eq!(lines(rest), ["data: a", "data: b"]);
    assert!(matches!(rest.last(), Some(Wire::End(Ok(())))));

    let seen = model.requests();
    assert_eq!(seen.len(), 1);
    let (head, body) = &seen[0];
    assert!(head.starts_with("POST /v1/chat/completions?x=1 HTTP/1.1\r\n"), "{head}");
    let head = head.to_ascii_lowercase();
    assert!(head.contains("host: localhost\r\n"), "{head}");
    assert!(head.contains("content-type: application/json\r\n"), "{head}");
    assert!(head.contains("authorization: bearer k\r\n"), "{head}");
    assert_eq!(body, "{\"q\":1}");
}

#[test]
fn a_chunked_reply_over_a_socket_streams_line_by_line() {
    let reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\ndata: x\n\r\n1\r\n\n\r\n0\r\n\r\n".to_vec();
    let model = Responder::serve(vec![reply]);
    let wires = run(&model.url("/s"), "{}");
    assert_eq!(lines(&wires), ["data: x"]);
    assert!(matches!(wires.last(), Some(Wire::End(Ok(())))));
}

#[test]
fn an_error_status_over_a_socket_fails_with_its_code_reason_and_body() {
    // not a 429: that is a rate limit, and is asked again (`a_per_minute_429_is_retried_after_its_retry_after`)
    let model = Responder::serve(vec![http("503 Service Unavailable", "", "slow down")]);
    let wires = run(&model.url("/s"), "{}");
    let [Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
    assert_eq!(message, "503 Service Unavailable: slow down");
}

#[test]
fn a_redirect_is_not_followed_and_is_not_a_reply() {
    // a 3xx must fail the request naming where it pointed, not stream its body as a reply;
    // the second connection would show a followed redirect
    for (status, location) in [("301 Moved Permanently", "http://localhost/elsewhere"), ("307 Temporary Redirect", "/v2/x")] {
        let model = Responder::serve(vec![http(status, &format!("Location: {location}\r\n"), "data: not a reply\n\n"),
                                          http("200 OK", "", "data: followed\n\n")]);
        let wires = run(&model.url("/s"), "{}");
        let [Wire::Failed(message)] = &wires[..] else { panic!("{status}: {}", wires.len()) };
        assert_eq!(message, &format!("{status}: redirected to {location}, not followed"));
        assert_eq!(model.requests().len(), 1, "{status}");
    }
    let model = Responder::serve(vec![http("302 Found", "", "")]);
    let wires = run(&model.url("/s"), "{}");
    let [Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
    assert_eq!(message, "302 Found: redirected to (no Location), not followed");
}

#[test]
fn a_socket_nobody_listens_on_is_retried_once_then_fails() {
    let gone = std::env::temp_dir().join(format!("mlu-gone-{}.sock", std::process::id()));
    let wires = run(&Responder { socket: gone, seen: Default::default() }.url("/s"), "{}");
    assert!(matches!(&wires[0], Wire::Retry("ConnectionError", _)), "{}", wires.len());
    let [_, Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
    assert!(!message.is_empty());
}

#[test]
fn a_malformed_socket_url_fails_without_a_request() {
    for url in ["http+unix://relative.sock/x", "http+unix://%2Ftmp%ZZ/x", "http+unix://"] {
        let wires = run(url, "{}");
        let [Wire::Failed(message)] = &wires[..] else { panic!("{url}: {}", wires.len()) };
        assert!(message.contains(url) && message.contains("expected `http+unix://"), "{message}");
    }
}

#[test]
fn a_socket_endpoint_is_never_sent_through_a_proxy() {
    let model = Responder::serve(vec![http("200 OK", "", "data: a\n\n")]);
    let (tx, rx) = mpsc::channel();
    // a socket has no proxy: one given anyway (here a dead one) is not used
    stream_worker(model.url("/s"), Some("http://127.0.0.1:9".into()), vec![], "{}".into(), tx);
    let wires: Vec<Wire> = rx.try_iter().collect();
    assert_eq!(lines(&wires), ["data: a"]);
}
