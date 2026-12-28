//! HTTP over a Unix socket, for ureq 3: the URL form, and a ureq `Connector` and
//! `Transport` that speak HTTP/1.1 over one.
//!
//! A URL of `http+unix://<socket>/<request path>` names a Unix socket, with the
//! socket's absolute path percent-encoded in the authority (every byte but
//! `A-Za-z0-9-._~` as `%XX`), e.g. `http+unix://%2Frun%2Fmodel.sock/v1/chat/completions`
//! ([`encode`] builds one, [`split`] takes one apart). [`agent`] makes a ureq agent that
//! connects every request to one socket, `Host: localhost`, with no TLS and no proxy:
//! give it the `http://localhost/...` URL [`split`] returns.
//!
//! **A Unix endpoint is a deliberate feature, never a default.** A socket can be any
//! local service (a container runtime's, say), so a URL that a model or a server
//! names must never reach this crate: a consumer takes it as an optional dependency
//! behind a cargo feature that only the endpoints its owner configures (or its tests)
//! switch on, and builds every other agent without it.
//!
//! The traits are ureq's pluggable transport, in `ureq::unversioned`, which does not
//! follow semver: the workspace pins ureq to an exact version, and so must a consumer,
//! and a move of that pin is checked against this file first.

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};
use ureq::{Error, Timeout};

/// the scheme of a URL that names a Unix socket
pub const SCHEME: &str = "http+unix://";

/// the longest socket path macOS takes (`sun_path` is 104 bytes, one for the NUL)
pub const MAX_SOCKET_PATH: usize = 103;

/// the URL of `request_path` (with its leading slash, e.g. `/v1/chat`) on the socket at `socket`
pub fn encode(socket: &Path, request_path: &str) -> String {
    let mut url = String::from(SCHEME);
    for b in socket.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url.push_str(request_path);
    url
}

/// the socket path and the plain `http://localhost/...` URL the request is made
/// for, or None for a URL that does not name a socket (or names one badly: a
/// socket part that is not percent-encoded UTF-8, empty or relative)
pub fn split(url: &str) -> Option<(PathBuf, String)> {
    let rest = url.strip_prefix(SCHEME)?;
    let (encoded, request_path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let bytes = encoded.as_bytes();
    let mut socket = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            socket.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            socket.push(bytes[i]);
            i += 1;
        }
    }
    let socket = PathBuf::from(String::from_utf8(socket).ok()?);
    socket.is_absolute().then(|| (socket, format!("http://localhost{request_path}")))
}

/// a ureq agent whose every request goes to the Unix socket `socket`
pub fn agent(config: ureq::config::Config, socket: &Path) -> ureq::Agent {
    ureq::Agent::with_parts(config, UnixConnector::new(socket), NoResolver)
}

/// connects every request to one Unix socket, whatever the URL's host
#[derive(Debug)]
pub struct UnixConnector {
    path: PathBuf,
}

impl UnixConnector {
    pub fn new(path: &Path) -> UnixConnector {
        UnixConnector { path: path.to_path_buf() }
    }
}

impl Connector<()> for UnixConnector {
    type Out = UnixTransport;

    fn connect(&self, details: &ConnectionDetails, _chained: Option<()>) -> Result<Option<UnixTransport>, Error> {
        let stream = UnixStream::connect(&self.path)?;
        let config = details.config;
        let buffers = LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size());
        let transport = UnixTransport { stream: Arc::new(Socket(stream)), buffers, timeout_read: None, timeout_write: None };
        (details.register_shutdown)(transport.shutdown_handle())?;
        Ok(Some(transport))
    }
}

/// the resolver for a socket agent: there is no host to resolve, so one
/// placeholder address, which the connector ignores
#[derive(Debug, Default)]
pub struct NoResolver;

impl Resolver for NoResolver {
    fn resolve(&self, _uri: &ureq::http::Uri, _config: &ureq::config::Config, _timeout: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        let mut addrs = self.empty();
        addrs.push(SocketAddr::from(([127, 0, 0, 1], 0)));
        Ok(addrs)
    }
}

/// the socket, shared between its transport and the handle ureq keeps to cut it
/// from another thread (a timeout, a cancel)
struct Socket(UnixStream);

impl ShutdownHandle for Socket {
    fn shutdown(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

pub struct UnixTransport {
    stream: Arc<Socket>,
    buffers: LazyBuffers,
    timeout_read: Option<Duration>,
    timeout_write: Option<Duration>,
}

impl UnixTransport {
    fn shutdown_handle(&self) -> Weak<dyn ShutdownHandle> {
        Arc::downgrade(&self.stream) as Weak<dyn ShutdownHandle>
    }
}

impl std::fmt::Debug for UnixTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnixTransport").field("peer", &self.stream.0.peer_addr().ok()).finish()
    }
}

/// a read or write that ran out of time reads as the timeout's own error
fn timed_out(e: io::Error, reason: Timeout) -> Error {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Error::Timeout(reason),
        _ => Error::Io(e),
    }
}

impl Transport for UnixTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        let limit = timeout.not_zero().map(|t| *t);
        if limit != self.timeout_write {
            self.stream.0.set_write_timeout(limit)?;
            self.timeout_write = limit;
        }
        let output = &self.buffers.output()[..amount];
        (&self.stream.0).write_all(output).map_err(|e| timed_out(e, timeout.reason))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        let limit = timeout.not_zero().map(|t| *t);
        if limit != self.timeout_read {
            match self.stream.0.set_read_timeout(limit) {
                Ok(()) => self.timeout_read = limit,
                // macOS refuses the option (EINVAL) on a socket whose peer has already closed: that is
                // the peer's close, not a fault. The reply is still buffered, so read it, then the end.
                // Leave `timeout_read` as it was, so the next read tries again.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {}
                Err(e) => return Err(e.into()),
            }
        }
        let input = self.buffers.input_append_buf();
        let mut stream = &self.stream.0;
        let amount = loop {
            match stream.read(input) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(timed_out(e, timeout.reason)),
                Ok(n) => break n,
            }
        };
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        // an idle connection with a byte waiting, or at EOF, is not reusable
        if self.stream.0.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0];
        let open = matches!((&self.stream.0).read(&mut byte), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        open && self.stream.0.set_nonblocking(false).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    const ENCODED: &str = "http+unix://%2Ftmp%2Fm-1.sock/v1/chat/completions";

    #[test]
    fn a_socket_url_splits_into_the_socket_and_a_localhost_url() {
        assert_eq!(split(ENCODED), Some((PathBuf::from("/tmp/m-1.sock"), "http://localhost/v1/chat/completions".into())));
    }

    #[test]
    fn encode_and_split_are_inverses() {
        for socket in ["/tmp/m-1.sock", "/tmp/a b/m.sock", "/tmp/ü/é~.sock"] {
            let url = encode(Path::new(socket), "/v1/x?y=1");
            assert_eq!(split(&url), Some((PathBuf::from(socket), "http://localhost/v1/x?y=1".into())), "{url}");
        }
        assert_eq!(encode(Path::new("/tmp/m-1.sock"), "/v1/chat/completions"), ENCODED);
    }

    #[test]
    fn a_socket_url_without_a_request_path_asks_for_the_root_and_keeps_a_query() {
        assert_eq!(split("http+unix://%2Ftmp%2Fm.sock"), Some((PathBuf::from("/tmp/m.sock"), "http://localhost/".into())));
        assert_eq!(split("http+unix://%2Ftmp%2Fm.sock/a?b=1").unwrap().1, "http://localhost/a?b=1");
    }

    #[test]
    fn a_url_that_is_not_a_usable_socket_url_does_not_split() {
        for url in ["http://127.0.0.1:1/x", "https://example.com/", "unix:/tmp/m.sock", "http+unix://", "http+unix:///x",
                    "http+unix://tmp%2Fm.sock/x", "http+unix://%2Ftmp%2Fm%G0.sock/x", "http+unix://%2Ftmp%2Fm%2",
                    "http+unix://%2Ftmp%FF/x"] {
            assert_eq!(split(url), None, "{url}");
        }
    }

    /// a one-shot responder on a fresh socket: reads one request head, answers `reply`
    fn serve_once(reply: &'static str) -> (PathBuf, std::thread::JoinHandle<String>) {
        let socket = std::env::temp_dir().join(format!("uu-{}-{:?}.sock", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""));
        assert!(socket.as_os_str().len() <= MAX_SOCKET_PATH, "{}", socket.display());
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let path = socket.clone();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            stream.write_all(reply.as_bytes()).unwrap();
            let _ = std::fs::remove_file(&path);
            String::from_utf8_lossy(&head).into_owned()
        });
        (socket, handle)
    }

    #[test]
    fn an_agent_gets_over_the_socket_whatever_the_host() {
        let (socket, seen) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi");
        let config = ureq::Agent::config_builder().proxy(None).build();
        let (_, url) = split(&encode(&socket, "/p")).unwrap();
        let mut resp = agent(config, &socket).get(&url).call().unwrap();
        assert_eq!(resp.body_mut().read_to_string().unwrap(), "hi");
        let head = seen.join().unwrap();
        assert!(head.starts_with("GET /p HTTP/1.1\r\n") && head.to_ascii_lowercase().contains("host: localhost\r\n"), "{head}");
    }

    /// the peer wrote its reply and closed before the client set its read timeout (macOS: EINVAL)
    #[test]
    fn a_reply_from_a_peer_that_closed_first_is_still_read() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        drop(server);
        std::thread::sleep(Duration::from_millis(100)); // the close has landed, whatever the load
        let mut transport = UnixTransport {
            stream: Arc::new(Socket(client)),
            buffers: LazyBuffers::new(1024, 1024),
            timeout_read: None,
            timeout_write: None,
        };
        let timeout = NextTimeout { per_read: Some(Duration::from_secs(5).into()), ..NextTimeout::default() };
        assert!(transport.await_input(timeout).unwrap(), "the buffered reply");
        assert_eq!(transport.buffers().input(), b"HTTP/1.1 200 OK\r\n\r\n");
        assert!(!transport.await_input(timeout).unwrap(), "then the end of the stream");
    }

    #[test]
    fn a_socket_nobody_listens_on_is_an_io_error() {
        let socket = std::env::temp_dir().join(format!("uu-gone-{}.sock", std::process::id()));
        let config = ureq::Agent::config_builder().proxy(None).build();
        let e = agent(config, &socket).get("http://localhost/").call().unwrap_err();
        assert!(matches!(&e, Error::Io(io) if io.kind() == io::ErrorKind::NotFound), "{e:?}");
    }
}
