//! A build without the `unix-endpoint` feature (every shipped build) never reaches a
//! Unix socket: the request fails before any connection is tried.

use super::*;

fn run(url: &str, proxy: Option<&str>) -> Vec<Wire> {
    let (tx, rx) = mpsc::channel();
    stream_worker(url.to_string(), proxy.map(String::from), vec![], "{}".into(), tx);
    rx.try_iter().collect()
}

#[test]
fn a_socket_url_fails_the_request_without_a_connection() {
    // a listener on the socket would show a connection; a refused request makes none
    let socket = std::env::temp_dir().join(format!("mlu-refused-{}.sock", std::process::id()));
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http+unix://{}/x", socket.to_string_lossy().replace('/', "%2F"));
    for proxy in [None, Some("http://127.0.0.1:9")] {
        let wires = run(&url, proxy);
        let [Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
        assert!(message.contains(&url) && message.contains("off in releases"), "{message}");
    }
    assert!(listener.accept().is_err(), "the core connected to the socket");
    let _ = std::fs::remove_file(&socket);
}

#[test]
fn a_unix_scheme_url_is_refused_too() {
    let wires = run("unix:/tmp/m.sock", None);
    let [Wire::Failed(message)] = &wires[..] else { panic!("{}", wires.len()) };
    assert_eq!(message, "http: invalid format"); // ureq will not make a request for it
}
