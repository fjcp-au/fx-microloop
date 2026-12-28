# Testing

## Where the tests run

- **Two nextest profiles partition the suite** (`.config/nextest.toml`), and the release gate names them in `.microspace/release-gate.toml` (`inside-profile`, `outside-profile`)
- **`inside`:** every test whose function name does not start `outside_`; the plain `release-gate` runs it inside the sandbox, with no prompt
- **`outside`:** every test whose function name starts `outside_`; `release-gate` with `unsandboxed: true` runs it outside the sandbox, behind the human's y/N
- **The split is by name:** both profiles use one regex on the test's full name, `(^|::)outside_[^:]*$`, one profile with `test(...)` and the other with `not test(...)`, so a test is in exactly one profile and a new test lands in `inside` unless its name starts `outside_`
- **The gate checks the partition itself** in both quick and full runs: a test in neither profile fails the call, and a test in both warns
- **Check by hand:** `cargo nextest list --profile inside` and `--profile outside` together list every test of `cargo nextest list`, with no overlap

## The `unix-endpoint` feature

- **The tests need it on:** a model on a Unix socket is a build feature, off in releases (`docs/technical-design.md`), so the gate passes `--features microloop/unix-endpoint` (`quick-args` and `full-args` in `.microspace/release-gate.toml`); by hand, `cargo nextest run --workspace --profile inside --features microloop/unix-endpoint`
- **The shipped build is tested too:** the refusal's logic is tested in the gate's run (`unix::tests` call it with the feature off), and without the feature `cargo nextest run --workspace --profile inside` also runs the end-to-end tests that a socket URL makes no connection (`unix::tests::this_build_refuses_a_socket_url`, `api::unix_refused_tests`), which the gate's run, with the feature on, leaves out


## Why a test runs outside the sandbox

- **One reason:** it needs a TCP listener on loopback, which the sandbox denies (`bind: Operation not permitted`)
- **The model is not the reason:** the fake model (the testkit's `FakeModel`, through `Env::new_unix()` and `Core::new()`, and the scripted `Server` of `api::tests`) serves on a Unix socket under `$TMPDIR`, and the core reaches it through the `unix-endpoint` feature
- **A proxy is:** the core's proxy code talks to a proxy over TCP, so a test of it needs a real TCP listener standing in for the proxy; a Unix socket can't stand in

## The tests that run outside the sandbox

- **`proxy::tests::outside_ask_reads_a_live_proxy_refusal`:** asks a live proxy (a TCP listener in the test) why it refused a host
- **`api::tests::outside_a_refused_tunnel_names_the_host_and_quotes_the_proxy`:** a TCP listener plays a proxy that refuses `CONNECT`, to check the message the core builds from its answer
- **`api::tests::outside_a_tcp_request_streams_a_reply`:** a shipped build reaches a model over TCP only, so one plain `http://127.0.0.1:PORT` provider and one scripted reply go through `send()` end to end (the TCP arm of the agent builder, the usage row)
- **`api::tests::outside_a_deferred_tool_change_keeps_the_cache_read_with_thinking_on`:** a live probe, ignored: it needs an API key, so it never runs on a runner
- **`api::tests::outside_a_refused_tcp_connection_is_retried_as_a_connection_error`:** a closed TCP port gives ureq's own refused-connection error, which must still read "ConnectionError" and be retried

Their names start `outside_`; `cargo nextest list --profile outside` is the exact list.

## Adding a test

- **Needs a TCP listener (a proxy, a TCP server)?** Name it `outside_<what_it_checks>`
- **Needs a model?** Use `Env::new_unix()` or `Core::new()` (a fake model on a Unix socket), or `Fx` and `Server` in `api::tests`
- **Anything else** runs in the sandbox: write under `$TMPDIR`, use Unix sockets (a fake toolbox on a Unix socket is fine) and no fixed ports
