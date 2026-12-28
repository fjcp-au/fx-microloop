//! A model endpoint on a Unix socket: when the core may use one, and how a URL
//! becomes a request on it. The transport is the `ureq-unix` crate.
//!
//! A provider's `api-url` of `http+unix://<percent-encoded socket path>/<request path>`
//! is requested as plain HTTP for the path, over the socket (no TLS, no proxy). It is a
//! deliberate feature, **off in every shipped build**: it is compiled in only with the
//! cargo feature `unix-endpoint`, which the tests switch on (a socket can be any local
//! service, so a build that does not mean to reach one must not be able to). With the
//! feature off, such a URL fails the request with a message saying so, and the
//! transport is not even compiled.

use std::path::PathBuf;

/// the scheme of a model URL that names a Unix socket
const SCHEME: &str = "http+unix://";

/// whether this build can reach a model on a Unix socket
pub const ENABLED: bool = cfg!(feature = "unix-endpoint");

/// whether `url` is of the socket form (well formed or not)
pub fn is_unix(url: &str) -> bool {
    url.starts_with(SCHEME)
}

/// what a request to `url` is made for: the URL to request and the socket it goes over
/// (None for TCP), or why a socket URL is refused (this build has no socket endpoints,
/// or the URL is malformed)
pub fn route(url: &str) -> Result<(String, Option<PathBuf>), String> {
    route_with(url, ENABLED)
}

fn route_with(url: &str, enabled: bool) -> Result<(String, Option<PathBuf>), String> {
    if !is_unix(url) {
        return Ok((url.to_string(), None));
    }
    if !enabled {
        return Err(format!("the model URL `{url}` names a Unix socket, which this build does not use: Unix-socket model endpoints are a build feature (`unix-endpoint`), off in releases"));
    }
    match split(url) {
        Some((socket, url)) => Ok((url, Some(socket))),
        None => Err(format!("the model URL `{url}` is not a usable Unix-socket URL: expected `{SCHEME}<percent-encoded absolute socket path>/<request path>`")),
    }
}

#[cfg(feature = "unix-endpoint")]
fn split(url: &str) -> Option<(PathBuf, String)> {
    ureq_unix::split(url)
}

#[cfg(not(feature = "unix-endpoint"))]
fn split(_url: &str) -> Option<(PathBuf, String)> {
    None // unreachable: route_with refuses a socket URL first
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http+unix://%2Ftmp%2Fm-1.sock/v1/chat/completions";

    #[test]
    fn a_tcp_url_is_requested_as_it_is_whatever_the_build() {
        for enabled in [true, false] {
            assert_eq!(route_with("https://api.example.com/v1", enabled), Ok(("https://api.example.com/v1".into(), None)));
            assert_eq!(route_with("http://127.0.0.1:9/x", enabled), Ok(("http://127.0.0.1:9/x".into(), None)));
        }
    }

    #[test]
    fn a_build_without_the_feature_refuses_every_socket_url() {
        for url in [URL, "http+unix://", "http+unix://relative.sock/x", "http+unix://%2Ftmp%2Fm.sock"] {
            let message = route_with(url, false).unwrap_err();
            assert!(message.contains(url) && message.contains("unix-endpoint") && message.contains("off in releases"), "{message}");
        }
    }

    #[test]
    fn only_the_socket_scheme_counts_as_a_socket_url() {
        assert!(is_unix(URL));
        assert!(is_unix("http+unix://bad"));
        assert!(!is_unix("http://localhost/"));
        assert!(!is_unix("unix:/tmp/m.sock")); // not a form this core takes: ureq refuses its scheme
    }

    /// what the shipped build does: no socket endpoint, whatever the URL says
    #[cfg(not(feature = "unix-endpoint"))]
    #[test]
    fn this_build_refuses_a_socket_url() {
        const { assert!(!ENABLED) }
        assert!(route(URL).unwrap_err().contains("off in releases"));
    }

    #[cfg(feature = "unix-endpoint")]
    #[test]
    fn a_socket_url_routes_to_its_socket_and_a_localhost_url() {
        const { assert!(ENABLED) }
        assert_eq!(route(URL), Ok(("http://localhost/v1/chat/completions".into(), Some(PathBuf::from("/tmp/m-1.sock")))));
    }

    #[cfg(feature = "unix-endpoint")]
    #[test]
    fn a_malformed_socket_url_is_refused_with_the_form_it_expects() {
        for url in ["http+unix://relative.sock/x", "http+unix://%2Ftmp%ZZ/x", "http+unix://"] {
            let message = route_with(url, true).unwrap_err();
            assert!(message.contains(url) && message.contains("expected `http+unix://"), "{message}");
        }
    }
}
