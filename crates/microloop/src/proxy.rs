//! What the session proxy said when it refused a tunnel. ureq turns every
//! refused CONNECT into a bare "Proxy failed to connect" and drops the reply,
//! but the proxy's reply names the host and the `[toolbox]` rule to add --- so
//! on that error the core asks the proxy again, itself, and reads the answer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use microprotocol_util::net::url_parts;

const TIMEOUT: Duration = Duration::from_secs(10);
/// a refusal is a status line, a few headers and one sentence
const REPLY_CAP: u64 = 16 * 1024;

/// the failure message for a refused tunnel to `url`'s host: the proxy's own
/// reason when it gives one, else ureq's `error`, the host named either way.
/// `proxy` is the one the request went through
pub fn refusal(url: &str, proxy: Option<&str>, error: &str) -> String {
    let Some((_, host, port)) = url_parts(url) else { return error.to_string() };
    let reply = proxy.and_then(|proxy| ask(proxy, &host, port));
    describe(&host, port, reply.as_ref(), error)
}

/// (status code, reason) of a refusal
type Refused = (u16, String);

fn describe(host: &str, port: u16, reply: Option<&Refused>, error: &str) -> String {
    match reply {
        Some((code, reason)) => format!("the proxy refused {host}:{port} ({code}): {reason}"),
        None => format!("the proxy refused {host}:{port}: {error}"),
    }
}

fn ask(proxy: &str, host: &str, port: u16) -> Option<Refused> {
    let (_, proxy_host, proxy_port) = url_parts(proxy)?;
    let address = (proxy_host.as_str(), proxy_port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).ok()?;
    stream.set_read_timeout(Some(TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(TIMEOUT)).ok()?;
    probe(&mut stream, host, port)
}

/// send the CONNECT and read the refusal: None when the proxy let it through
/// (a tunnel this drops at once) or said nothing readable
fn probe(stream: &mut (impl Read + Write), host: &str, port: u16) -> Option<Refused> {
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    stream.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(Read::take(&mut *stream, REPLY_CAP));
    let status = read_line(&mut reader)?;
    let mut parts = status.splitn(3, ' ');
    let code: u16 = parts.nth(1)?.parse().ok()?;
    let phrase = parts.next().unwrap_or("").trim().to_string();
    if code == 200 {
        return None;
    }
    let (mut length, mut plain) = (None, false);
    loop {
        let line = read_line(&mut reader)?;
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse::<u64>().ok(),
            "content-type" => plain = value.trim().to_ascii_lowercase().starts_with("text/plain"),
            _ => {}
        }
    }
    // the denial is a plain-text sentence; the proxy's other refusals put the
    // message in the reason phrase, over a stock HTML page
    let mut body = Vec::new();
    if plain {
        let _ = match length {
            Some(n) => reader.take(n).read_to_end(&mut body),
            None => reader.read_to_end(&mut body),
        };
    }
    let body = String::from_utf8_lossy(&body).trim().to_string();
    Some((code, if body.is_empty() { phrase } else { body }))
}

fn read_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::net::TcpListener;

    use super::*;

    /// a stream that plays back `reply` and keeps what was written to it
    struct Duplex {
        reply:   Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl Duplex {
        fn new(reply: &str) -> Duplex {
            Duplex { reply: Cursor::new(reply.as_bytes().to_vec()), written: Vec::new() }
        }
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reply.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const DENIAL: &str = "denied by the sandbox network rules: no allow matches 'api.example.com' port 443 --- \
                          add { action = \"allow\", op = \"network\", host = \"api.example.com\", port = 443 } \
                          to a config.toml ([toolbox] rules)";

    fn plain(code: u16, phrase: &str, text: &str) -> String {
        format!("HTTP/1.1 {code} {phrase}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{text}",
                text.len())
    }

    #[test]
    fn a_denial_brings_back_the_rule_to_add() {
        let mut stream = Duplex::new(&plain(403, "Forbidden", DENIAL));
        assert_eq!(probe(&mut stream, "api.example.com", 443), Some((403, DENIAL.to_string())));
        assert_eq!(String::from_utf8(stream.written).unwrap(),
                   "CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n");
    }

    #[test]
    fn a_plain_body_is_read_to_its_length_only() {
        let mut stream = Duplex::new(&format!("{}TRAILING", plain(403, "Forbidden", "no")));
        assert_eq!(probe(&mut stream, "h", 1), Some((403, "no".into())));
        let mut stream = Duplex::new("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\n  to the end \n");
        assert_eq!(probe(&mut stream, "h", 1), Some((403, "to the end".into())));
    }

    #[test]
    fn other_refusals_give_their_reason_phrase() {
        let html = "HTTP/1.0 403 'x.test' resolves to 10.0.0.1 (loopback/private) --- refusing\r\n\
                    Content-Type: text/html;charset=utf-8\r\nContent-Length: 6\r\n\r\n<html>";
        assert_eq!(probe(&mut Duplex::new(html), "x.test", 443),
                   Some((403, "'x.test' resolves to 10.0.0.1 (loopback/private) --- refusing".into())));
        let empty = plain(502, "upstream unreachable: timed out", "");
        assert_eq!(probe(&mut Duplex::new(&empty), "x.test", 443), Some((502, "upstream unreachable: timed out".into())));
    }

    #[test]
    fn a_tunnel_or_an_unreadable_reply_gives_nothing() {
        assert_eq!(probe(&mut Duplex::new("HTTP/1.1 200 Connection Established\r\n\r\n"), "h", 443), None);
        assert_eq!(probe(&mut Duplex::new(""), "h", 443), None);
        assert_eq!(probe(&mut Duplex::new("garbage\r\n"), "h", 443), None);
        assert_eq!(probe(&mut Duplex::new("HTTP/1.1 403 Forbidden\r\n"), "h", 443), None, "cut off in the headers");
    }

    #[test]
    fn headers_without_a_colon_are_skipped() {
        let reply = "HTTP/1.1 403 Forbidden\r\nodd line\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\nwhy";
        assert_eq!(probe(&mut Duplex::new(reply), "h", 443), Some((403, "why".into())));
    }

    #[test]
    fn ipv6_hosts_are_bracketed() {
        let mut stream = Duplex::new("");
        probe(&mut stream, "::1", 8443);
        assert!(String::from_utf8(stream.written).unwrap().starts_with("CONNECT [::1]:8443 HTTP/1.1\r\nHost: [::1]:8443\r\n"));
    }

    #[test]
    fn the_message_names_the_host_either_way() {
        assert_eq!(describe("api.example.com", 443, Some(&(403, DENIAL.into())), "unused"),
                   format!("the proxy refused api.example.com:443 (403): {DENIAL}"));
        assert_eq!(describe("api.example.com", 443, None, "https://api.example.com/v1: Proxy failed to connect"),
                   "the proxy refused api.example.com:443: https://api.example.com/v1: Proxy failed to connect");
        assert_eq!(refusal("not a url", None, "the error"), "the error");
        assert_eq!(refusal("https://api.example.com/v1", None, "CONNECT proxy failed"), "the proxy refused api.example.com:443: CONNECT proxy failed");
    }

    /// runs outside the sandbox: binds a loopback port for a one-shot proxy
    #[test]
    fn outside_ask_reads_a_live_proxy_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = [0u8; 256];
            let _ = conn.read(&mut head);
            conn.write_all(plain(403, "Forbidden", DENIAL).as_bytes()).unwrap();
        });
        assert_eq!(ask(&format!("http://127.0.0.1:{port}"), "api.example.com", 443), Some((403, DENIAL.to_string())));
        server.join().unwrap();
        assert_eq!(ask("not a url", "h", 443), None);
    }
}
