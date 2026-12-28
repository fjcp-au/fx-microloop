//! fx-microloop as microharness runs it: the real binary on its stdio, the
//! testkit's fake model, and a fake toolbox on a Unix socket speaking MCP.
//! These cover what only the binary reaches (argument parsing, the toolbox
//! link, the command loop); the in-process tests pin the turn's details.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use microprotocol_testkit::Env;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_fx-microloop");
const TOKEN: &str = "tok-123";
const WAIT: Duration = Duration::from_secs(15);

// --- the fake toolbox ------------------------------------------------------------------

/// what the toolbox does with one line it received
enum Reply {
    Send(Vec<Value>),
    Nothing,
    Close,
}

/// accepts one connection and runs `handle` on every line; what it saw is kept
struct Toolbox {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Toolbox {
    fn start(env: &Env, mut handle: impl FnMut(&Value) -> Reply + Send + 'static) -> Toolbox {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let socket = env.root.join(format!("tb{}.sock", NEXT.fetch_add(1, Ordering::SeqCst)));
        let listener = UnixListener::bind(&socket).expect("bind toolbox socket");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else { return };
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                record.lock().unwrap().push(message.clone());
                match handle(&message) {
                    Reply::Send(replies) => {
                        for reply in replies {
                            let _ = writeln!(writer, "{reply}");
                        }
                    }
                    Reply::Nothing => {}
                    Reply::Close => return,
                }
            }
        });
        Toolbox { socket, seen }
    }

    /// a well-behaved toolbox with two tools; `answer` handles each tools/call
    fn standard(env: &Env, mut answer: impl FnMut(&Value) -> Reply + Send + 'static) -> Toolbox {
        Toolbox::start(env, move |m| match m["method"].as_str() {
            Some("initialize") => result(m, json!({"protocolVersion": "2025-06-18", "capabilities": {}})),
            Some("tools/list") => result(m, json!({"tools": [
                {"name": "greet", "description": "greet someone", "inputSchema": {"type": "object"}},
                {"name": "bare"},
            ]})),
            Some("tools/call") => answer(m),
            _ => Reply::Nothing,
        })
    }

    fn seen(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }

    fn methods(&self) -> Vec<String> {
        self.seen().iter().filter_map(|m| m["method"].as_str().map(String::from)).collect()
    }
}

fn result(request: &Value, result: Value) -> Reply {
    Reply::Send(vec![json!({"jsonrpc": "2.0", "id": request["id"], "result": result})])
}

// --- the core under test ---------------------------------------------------------------

struct Core {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    seen: Vec<Value>,
}

impl Core {
    fn spawn(env: &Env, socket: &Path) -> Core {
        let mut child = env.command(BIN)
            .args(["--conversation", &convo(env).display().to_string(), "--socket", &socket.display().to_string()])
            .env("MICA_TOOLBOX_TOKEN", TOKEN)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().expect("spawn fx-microloop");
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let value = serde_json::from_str(&line).unwrap_or_else(|_| json!({"type": "unparsed", "line": line}));
                if tx.send(value).is_err() {
                    return;
                }
            }
        });
        Core { stdin: child.stdin.take(), child, lines, seen: Vec::new() }
    }

    fn send(&mut self, message: Value) {
        self.send_raw(&message.to_string());
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    /// the next line of this type (everything on the way is kept in `seen`)
    fn until(&mut self, kind: &str) -> Value {
        loop {
            let Ok(line) = self.lines.recv_timeout(WAIT) else {
                panic!("no {kind:?} line; saw {:#?}", self.seen);
            };
            self.seen.push(line.clone());
            if line["type"] == kind {
                return line;
            }
        }
    }

    fn configure(&mut self, env: &Env, f: impl FnOnce(&mut Value)) -> Value {
        self.send(json!({"type": "configure", "config": config(env, f)}));
        self.until("ready")
    }

    /// what microharness loaded from its segments: `kinds` numbered from 1
    fn load(&mut self, kinds: &[Value]) {
        let entries: Vec<Value> = kinds.iter().enumerate().map(|(i, e)| {
            let mut e = e.clone();
            e["seq"] = json!(i + 1);
            e["at"] = json!("2026-10-31T10:00:00+11:00");
            e
        }).collect();
        self.send(json!({"type": "load", "entries": entries}));
    }

    /// the entries the core sent so far, `at` left out
    fn entries(&self) -> Vec<Value> {
        self.seen.iter().filter(|l| l["type"] == "entry").map(|l| {
            let mut entry = l["entry"].clone();
            assert!(entry.as_object_mut().unwrap().remove("at").is_some(), "{l}");
            entry
        }).collect()
    }

    /// the tool_result entries sent so far
    fn results(&self) -> Vec<Value> {
        self.entries().into_iter().filter(|e| e["kind"] == "tool_result").collect()
    }

    /// the UI notices seen so far
    fn notices(&self) -> Vec<String> {
        self.seen.iter().filter(|l| l["type"] == "ui" && l["event"]["type"] == "notice")
            .filter_map(|l| l["event"]["text"].as_str().map(String::from)).collect()
    }

    /// close stdin and wait: (exit code, every line not yet read)
    fn finish(mut self) -> (i32, Vec<Value>) {
        drop(self.stdin.take());
        let code = self.child.wait().unwrap().code().unwrap_or(-1);
        let mut rest = Vec::new();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(2)) {
            rest.push(line);
        }
        (code, rest)
    }
}

fn config(env: &Env, f: impl FnOnce(&mut Value)) -> Value {
    let mut config = json!({"provider": provider(env), "system_prompt": "S", "compact_at": 80_000, "keep_recent": 10});
    f(&mut config);
    config
}

fn provider(env: &Env) -> Value {
    json!({
        "name": "fake", "protocol": "openai-chat-completions", "auth": "bearer",
        "api_url": env.model.url("openai-chat-completions"), "model": "test-model", "api_key": "fw_test",
        "anthropic_max_tokens": null, "openai_service_tier": null, "headers": [],
        "fireworks_session_affinity": false, "anthropic_effort": null, "openai_reasoning_effort": null,
    })
}

fn convo(env: &Env) -> PathBuf {
    env.root.join("convo")
}

fn user(text: &str) -> Value {
    json!({"kind": "user", "text": text})
}

fn reply(text: &str) -> Value {
    json!({"kind": "assistant", "text": text})
}

/// the system message of the model request at `n`
fn system_prompt(env: &Env, n: usize) -> Value {
    let message = &env.model.requests()[n]["body"]["messages"][0];
    assert_eq!(message["role"], "system");
    message["content"].clone()
}

fn run(env: &Env, args: &[&str]) -> (i32, String, String) {
    let out = env.command(BIN).args(args).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into())
}

// --- the command line ------------------------------------------------------------------

#[test]
fn version_names_the_release_the_shared_crates_and_the_core_protocol() {
    let env = Env::new_unix();
    let (code, stdout, _) = run(&env, &["--version"]);
    let expected = format!(
        "fx-microloop {} (microprotocol {}, core protocol {})\n",
        env!("CARGO_PKG_VERSION"),
        microprotocol::VERSION,
        microprotocol::core_wire::CORE_PROTOCOL,
    );
    assert_eq!((code, stdout), (0, expected));
}

#[test]
fn check_data_lists_nothing_and_exits_0() {
    // the core reads no data file, so there is never anything it can't read
    let env = Env::new_unix();
    let (code, stdout, stderr) = run(&env, &["--check-data"]);
    assert_eq!((code, stdout, stderr), (0, String::new(), String::new()));
}

#[test]
fn bad_arguments_print_the_usage() {
    let env = Env::new_unix();
    for (args, why) in [
        (&[][..], "--conversation is required"),
        (&["--conversation", "c"][..], "--socket is required"),
        (&["--conversation"][..], "--conversation needs a value"),
        (&["--bogus", "x"][..], "unknown argument --bogus"),
    ] {
        let (code, _, stderr) = run(&env, args);
        assert_eq!(code, 2, "{args:?}");
        assert!(stderr.starts_with("usage: fx-microloop --conversation DIR"), "{stderr}");
        assert!(stderr.contains(&format!("fx-microloop: {why}")), "{stderr}");
    }
}

// --- the toolbox link ------------------------------------------------------------------

#[test]
fn no_toolbox_is_fatal() {
    let env = Env::new_unix();
    let (code, lines) = Core::spawn(&env, &env.root.join("nobody.sock")).finish();
    assert_eq!(code, 1);
    assert_eq!(lines[0]["type"], "fatal");
    assert!(lines[0]["error"].as_str().unwrap().starts_with("cannot connect to the toolbox at "), "{lines:?}");
}

#[test]
fn a_refused_initialize_is_fatal() {
    let env = Env::new_unix();
    let toolbox = Toolbox::start(&env, |m| match m["method"].as_str() {
        Some("initialize") => Reply::Send(vec![json!({"jsonrpc": "2.0", "id": m["id"], "error": {"message": "no"}})]),
        _ => Reply::Nothing,
    });
    let (code, lines) = Core::spawn(&env, &toolbox.socket).finish();
    assert_eq!(code, 1);
    assert!(lines[0]["error"].as_str().unwrap().starts_with("the toolbox refused initialize: "), "{lines:?}");
    // the first line carries the session token
    assert_eq!(toolbox.seen()[0], json!({"token": TOKEN}));
    // the binary's own release, not the shared crates' (microprotocol::VERSION)
    assert_eq!(toolbox.seen()[1]["params"]["clientInfo"], json!({"name": "fx-microloop", "version": env!("CARGO_PKG_VERSION")}));
}

#[test]
fn a_toolbox_that_hangs_up_at_initialize_is_fatal() {
    let env = Env::new_unix();
    let toolbox = Toolbox::start(&env, |m| if m["method"] == "initialize" { Reply::Close } else { Reply::Nothing });
    let (code, lines) = Core::spawn(&env, &toolbox.socket).finish();
    // a hang-up is told apart from a refusal
    assert_eq!((code, &lines[0]), (1, &json!({"type": "fatal", "error": "the toolbox did not answer initialize"})));
}

// --- the command loop ------------------------------------------------------------------

#[test]
fn a_turn_runs_its_tools_through_the_toolbox() {
    let env = Env::new_unix();
    env.model.script(json!([
        {"tools": [{"id": "c1", "name": "greet", "args": {"who": "x", "direct_output": true}}, {"id": "c2", "name": "greet", "args": {}}]},
        {"text": "done"},
    ]));
    let toolbox = Toolbox::standard(&env, |m| match m["params"]["_meta"]["mica/callId"].as_str() {
        // a stray notification first: the core waits for its own id
        Some("c1") => Reply::Send(vec![
            json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
            json!({"jsonrpc": "2.0", "id": m["id"], "result": {
                "content": [{"type": "text", "text": "hello"}, {"type": "image", "data": "x"}, {"type": "text", "text": "x"}],
                "_meta": {"mica/attachments": ["a.png"],
                           "mica/show": {"format": "markdown", "text": "# hi\n", "base": "$/"}}}}),
        ]),
        _ => Reply::Send(vec![json!({"jsonrpc": "2.0", "id": m["id"], "error": {"message": "who is required"}})]),
    });
    let mut core = Core::spawn(&env, &toolbox.socket);
    // nothing runs before the first configure, and a line that is not JSON is skipped
    core.send(json!({"type": "submit", "text": "early"}));
    core.send_raw("not json");
    let ready = core.configure(&env, |_| {});
    // ready names the core protocol, so the harness can refuse a core that speaks another, and claims the instructions feature
    let protocol = microprotocol::core_wire::CORE_PROTOCOL;
    assert_eq!(ready, json!({"type": "ready", "messages": 0, "status": {"percent": 0, "resendable": false}, "protocol": protocol,
                             "features": ["instructions", "deferred-tools", "instructions-diff"]}));

    core.send(json!({"type": "submit", "text": "hi"}));
    let end = core.until("turn_end");
    assert_eq!((&end["outcome"], &end["status"]["resendable"]), (&json!("answered"), &json!(false)));
    let uses: Vec<&Value> = core.seen.iter().filter(|l| l["type"] == "tool_use").collect();
    assert_eq!(uses, [&json!({"type": "tool_use", "id": "c1", "name": "greet"}), &json!({"type": "tool_use", "id": "c2", "name": "greet"})]);

    // the toolbox's tools reach the model in the function shape
    let tools = &env.model.requests()[0]["body"]["tools"];
    assert_eq!(tools[0]["function"], json!({"name": "greet", "description": "greet someone", "parameters": {"type": "object"}}));
    assert_eq!(tools[1]["function"], json!({"name": "bare", "description": "", "parameters": {"type": "object"}}));

    // recorded: the reply with its calls before any tool runs, then each result
    let kinds: Vec<&str> = core.seen.iter().filter_map(|l| match l["type"].as_str() {
        Some("entry") => l["entry"]["kind"].as_str(),
        Some("tool_use") => Some("(tool_use)"),
        _ => None,
    }).collect();
    assert_eq!(kinds, ["assistant", "tool_call", "tool_call", "(tool_use)", "tool_result", "(tool_use)", "tool_result", "assistant"]);
    let entries = core.entries();
    assert_eq!(entries[0], json!({"kind": "assistant", "text": "", "calls": 2}));
    assert_eq!(entries[1], json!({"kind": "tool_call", "call_id": "c1", "tool": "greet", "arguments": {"who": "x", "direct_output": true}}));
    assert_eq!(core.results(), [
        json!({"kind": "tool_result", "call_id": "c1", "tool": "greet", "ok": true, "content": "hello\nx", "attachments": ["a.png"]}),
        // `mica/show` in the reply and `direct_output` in the arguments: microharness adds `show` and `direct`, the core neither
        json!({"kind": "tool_result", "call_id": "c2", "tool": "greet", "ok": false, "content": "error: who is required"}),
    ]);
    assert_eq!(entries.last().unwrap(), &reply("done"));
    assert!(!convo(&env).join("conversation.json").exists()); // microharness writes the conversation

    assert_eq!(core.finish().0, 0);
    assert_eq!(toolbox.methods(), ["initialize", "notifications/initialized", "tools/list", "tools/call", "tools/call", "tools/list"]);
}

#[test]
fn a_resumed_conversation_resends_and_follows_a_new_configure() {
    let env = Env::new_unix();
    env.model.script(json!([{"text": "a"}, {"text": "b"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.load(&[user("q")]);
    let ready = core.configure(&env, |_| {});
    assert_eq!((&ready["messages"], &ready["status"]["resendable"]), (&json!(1), &json!(true)));

    // a provider change once ready: the live system message follows it
    core.send(json!({"type": "configure", "config": config(&env, |c| c["system_prompt"] = json!("S2"))}));
    assert_eq!(core.until("status")["status"]["resendable"], true);

    core.send(json!({"type": "resend"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(system_prompt(&env, 0), "S2");
    assert_eq!(env.model.requests()[0]["body"]["messages"][1], json!({"role": "user", "content": "q"}));

    // a shared shell run: microharness recorded it, the core only adds it to the context
    core.send(json!({"type": "append", "text": "more"}));
    assert_eq!(core.until("status")["status"]["resendable"], true);
    core.send(json!({"type": "resend"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    let messages = &env.model.requests()[1]["body"]["messages"];
    assert_eq!(messages.as_array().unwrap().last().unwrap(), &json!({"role": "user", "content": "more"}));
    assert_eq!(core.entries(), [reply("a"), reply("b")]);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn compact_reports_too_little_then_summarises() {
    let env = Env::new_unix();
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |c| c["keep_recent"] = json!(2));
    core.send(json!({"type": "compact"}));
    core.until("status");
    assert!(core.notices().iter().any(|n| n.starts_with("[nothing to compact: 1 messages, keeping 2 recent]")), "{:?}", core.notices());
    assert_eq!(core.finish().0, 0);

    let entries: Vec<Value> = (0..6).map(|i| if i % 2 == 0 { user(&format!("m{i}")) } else { reply(&format!("m{i}")) }).collect();
    env.model.script(json!([{"text": "SUMMARY"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.load(&entries);
    core.configure(&env, |c| c["keep_recent"] = json!(2));
    core.send(json!({"type": "compact"}));
    let compacted = core.until("compacted");
    assert_eq!((&compacted["summary"], &compacted["kept"]), (&json!("SUMMARY"), &json!(2)));
    assert!(compacted["pre_tokens"].is_i64() && compacted["post_tokens"].is_i64(), "{compacted}");
    core.until("status");
    assert_eq!(core.finish().0, 0);
}

// --- the config chain ------------------------------------------------------------------

/// O_NONBLOCK: a FIFO's write end opens only while a reader holds it open
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x0004;
#[cfg(not(target_os = "macos"))]
const O_NONBLOCK: i32 = 0o4000;

/// every config file the chain reads (the tiers, as microprotocol lists them,
/// and the credentials) made a FIFO, and a watcher that notes each one a
/// reader opens: opening a FIFO to read blocks until a writer comes, so no
/// open slips past, and the watcher's write end lets the reader go on
struct Tripwires {
    stop: Arc<std::sync::atomic::AtomicBool>,
    opened: Arc<Mutex<Vec<PathBuf>>>,
    watcher: std::thread::JoinHandle<()>,
}

impl Tripwires {
    fn lay(env: &Env) -> Tripwires {
        let files: Vec<PathBuf> = {
            let _entered = env.enter(); // the tier paths follow this env's XDG dirs
            let mut files: Vec<PathBuf> = microprotocol_sandbox::config_tiers::tier_files(Some(&env.ms().join(".microspace")))
                .into_iter().map(|t| t.path).collect();
            files.push(env.root.join("xdg/fx-microagent/secrets/credentials.toml"));
            files
        };
        assert!(files.len() >= 5, "{files:?}"); // four tiers and the credentials
        for file in &files {
            let _ = std::fs::remove_file(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            assert!(std::process::Command::new("mkfifo").arg(file).status().unwrap().success(), "mkfifo {}", file.display());
        }
        let first = files[0].clone();
        let (stop, opened) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
        let watcher = {
            let (stop, opened) = (stop.clone(), opened.clone());
            std::thread::spawn(move || {
                use std::os::unix::fs::OpenOptionsExt;
                while !stop.load(Ordering::SeqCst) {
                    for file in &files {
                        // opened: a reader is there; dropped at once, so it reads an empty file
                        if std::fs::OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open(file).is_ok() {
                            opened.lock().unwrap().push(file.clone());
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
        };
        // the tripwire works: a read of our own is let through, and noted
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "");
        let noticed = std::mem::take(&mut *opened.lock().unwrap());
        assert!(noticed.contains(&first), "{noticed:?}");
        Tripwires { stop, opened, watcher }
    }

    /// the files a reader opened
    fn sprung(self) -> Vec<PathBuf> {
        self.stop.store(true, Ordering::SeqCst);
        self.watcher.join().unwrap();
        let opened = self.opened.lock().unwrap().clone();
        opened
    }
}

/// the cores stay out of the config chain: microharness reads the tiers and
/// hands the core what it needs (provider and key included) in `configure`,
/// so a session --- a turn and a compaction --- opens no config file at all
#[test]
fn the_core_opens_no_config_file() {
    let env = Env::new_unix();
    let tripwires = Tripwires::lay(&env);
    env.model.script(json!([{"text": "hello"}, {"text": "SUMMARY"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |c| c["keep_recent"] = json!(0));
    core.send(json!({"type": "submit", "text": "hi"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "compact"}));
    core.until("compacted");
    core.until("status");
    assert_eq!(core.finish().0, 0);
    assert_eq!(tripwires.sprung(), Vec::<PathBuf>::new());
}

#[test]
fn a_submit_with_a_context_reaches_the_model_as_two_text_parts_and_a_resend_keeps_them() {
    let env = Env::new_unix();
    env.model.script(json!([{"text": "one"}, {"text": "two"}, {"text": "three"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "hi", "context": "[now: 1]\n[cwd: $/]"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "submit", "text": "plain"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "resend"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(core.finish().0, 0);
    let parts = json!([{"type": "text", "text": "hi"},
                       {"type": "text", "text": "\n<turn-context>\n[now: 1]\n[cwd: $/]\n</turn-context>"}]);
    let requests = env.model.requests();
    for request in &requests {
        assert_eq!(request["body"]["messages"][1]["content"], parts); // the context stays, in every later request
    }
    let last = requests.last().unwrap()["body"]["messages"].as_array().unwrap().clone();
    assert_eq!(last[3]["content"], "plain"); // one without a context stays a plain string
}

#[test]
fn a_submit_with_direct_output_reaches_the_model_in_the_turn_context_and_a_resend_keeps_it() {
    let env = Env::new_unix();
    env.model.script(json!([{"text": "one"}, {"text": "two"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "hi", "context": "[now: 1]",
                     "direct_output": [{"call": "toolu_1", "tool": "run-shell", "id": "k3f9q2c1", "text": "ok\n"}]}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "resend"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(core.finish().0, 0);
    for request in &env.model.requests() {
        let content = &request["body"]["messages"][1]["content"];
        assert_eq!(content[0]["text"], "hi");
        let block = content[1]["text"].as_str().unwrap();
        assert!(block.starts_with("\n<turn-context>\n[now: 1]\n"), "{block}");
        assert!(block.contains("<direct-output call=\"toolu_1\" id=\"k3f9q2c1\">"), "{block}");
    }
}

#[test]
fn a_submit_with_a_harness_origin_reaches_the_model_as_one_tagged_block_and_a_resend_keeps_it() {
    let env = Env::new_unix();
    env.model.script(json!([{"text": "one"}, {"text": "two"}, {"text": "three"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "check your macromail", "context": "[now: 1]", "origin": "mail"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "submit", "text": "do it", "context": "[now: 2]", "origin": "agent"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    core.send(json!({"type": "resend"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(core.finish().0, 0);
    let mail = json!([{"type": "text", "text": "<turn-context>\n[harness: check your macromail]\n[now: 1]\n</turn-context>"}]);
    let task = json!([{"type": "text", "text": "do it"}, {"type": "text", "text": "\n<turn-context>\n[now: 2]\n</turn-context>"}]);
    for request in &env.model.requests() {
        let messages = request["body"]["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], mail); // never the human's words, in every request
        if messages.len() > 3 {
            assert_eq!(messages[3]["content"], task); // a starter's task keeps its text part
        }
    }
}

#[test]
fn an_interrupt_cancels_the_running_tool_call() {
    let env = Env::new_unix();
    env.model.script(json!([{"tools": [{"id": "c1", "name": "greet", "args": {}}]}, {"text": "after"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing); // the human never answers the gate
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "go"}));
    core.until("tool_use");
    core.send(json!({"type": "interrupt"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(core.results(), [json!({"kind": "tool_result", "call_id": "c1", "tool": "greet", "ok": false,
                                       "content": "aborted by user (CTRL-C)"})]);
    assert_eq!(core.finish().0, 0);
    let cancelled = toolbox.seen().into_iter().find(|m| m["method"] == "notifications/cancelled").expect("cancelled");
    assert_eq!(cancelled["params"]["reason"], "interrupted");
}

#[test]
fn a_yield_ends_the_turn_once_the_results_are_in() {
    let env = Env::new_unix();
    env.model.script(json!([{"tools": [{"id": "c1", "name": "greet", "args": {}}]}, {"text": "never asked"}]));
    let (release, gate) = mpsc::channel::<()>();
    let toolbox = Toolbox::standard(&env, move |m| {
        let _ = gate.recv_timeout(WAIT);
        result(m, json!({"content": [{"type": "text", "text": "ok"}]}))
    });
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "go"}));
    core.until("tool_use");
    core.send(json!({"type": "yield"}));
    std::thread::sleep(Duration::from_millis(200)); // the yield lands before the result
    release.send(()).unwrap();
    let end = core.until("turn_end");
    assert_eq!((&end["outcome"], &end["status"]["resendable"]), (&json!("yielded"), &json!(false)));
    assert_eq!(core.results(), [json!({"kind": "tool_result", "call_id": "c1", "tool": "greet", "ok": true, "content": "ok"})]);
    assert_eq!(env.model.remaining(), 1);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn a_toolbox_gone_mid_turn_becomes_the_result() {
    let env = Env::new_unix();
    env.model.script(json!([{"tools": [{"id": "c1", "name": "greet", "args": {}}]}, {"text": "fine"}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Close);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "go"}));
    assert_eq!(core.until("turn_end")["outcome"], "answered");
    assert_eq!(core.results(), [json!({"kind": "tool_result", "call_id": "c1", "tool": "greet", "ok": false,
                                       "content": "error: the toolbox is gone"})]);
    // with the toolbox gone there are no tools to list
    assert!(env.model.requests()[1]["body"].get("tools").is_none(), "{:#?}", env.model.requests()[1]["body"]);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn a_failed_turn_leaves_the_message_to_resend() {
    let env = Env::new_unix();
    env.model.script(json!([{"status": 500}]));
    let toolbox = Toolbox::standard(&env, |_| Reply::Nothing);
    let mut core = Core::spawn(&env, &toolbox.socket);
    core.configure(&env, |_| {});
    core.send(json!({"type": "submit", "text": "go"}));
    let end = core.until("turn_end");
    assert_eq!((&end["outcome"], &end["status"]["resendable"]), (&json!("failed"), &json!(true)));
    assert!(core.notices().iter().any(|n| n.starts_with("[api error: ")), "{:?}", core.notices());
    assert_eq!(core.finish().0, 0);
}
