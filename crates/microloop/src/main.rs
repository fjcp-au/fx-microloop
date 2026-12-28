//! fx-microloop: MICA's micro core --- the agent loop against an LLM API
//! provider (OpenAI chat completions or Anthropic messages), behind the core
//! protocol (microprotocol::core_wire).
//!
//! microharness spawns one per conversation:
//! `fx-microloop --conversation DIR --socket PATH`, the
//! toolbox token in MICA_TOOLBOX_TOKEN. The core owns the loop; microharness
//! owns the conversation: it sends the segment's entries in `load`, and the
//! core reports back what the model did (`entry`, `retract`, `compacted`). The
//! core gets its tools from the toolbox over MCP, and everything else --- the
//! provider, the system prompt, the compaction budget --- from microharness's
//! `configure`. It reads no config and writes no conversation file.

mod api;
mod compaction;
mod limit;
mod mcp;
mod out;
mod proxy;
mod search;
mod state;
mod transcript;
mod turn;
mod unix;
#[cfg(test)]
mod testing;

use std::path::PathBuf;
use std::sync::mpsc;

use microprotocol as tp;
use microprotocol_util as tpu;
use microprotocol::core_wire::{CoreConfig, Load, Ready, Status, Submit, FEATURE_DEFERRED_TOOLS, FEATURE_INSTRUCTIONS, FEATURE_INSTRUCTIONS_DIFF};
use microprotocol::entry::{Entry, KIND_SHELL};
use microprotocol::ui_events::{Activity, Event};
use serde_json::{json, Value};

use turn::{Session, TurnEnd};

/// this binary's name, for its version, usage, User-Agent and MCP client name
/// (not `tp::MICRO_CORE_BIN`: that is the name microharness looks the core up by)
pub const BIN: &str = env!("CARGO_BIN_NAME");

const USAGE: &str = concat!("usage: ", env!("CARGO_BIN_NAME"),
                            " --conversation DIR --socket PATH [--session-log PATH]");

/// whether a JSON value counts as set: not null, false, zero, or an empty string, array or object
pub fn truthy(value: &Value) -> bool {
    tpu::pyfmt::truthy(value)
}

/// outside text (a provider's error body) as it goes into a log line: at most 2 KiB, cut at a character
pub fn clip(text: &str) -> String {
    const MAX: usize = 2048;
    if text.len() <= MAX {
        return text.to_string();
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} bytes cut]", &text[..end], text.len() - end)
}

struct Args {
    conversation: PathBuf,
    socket: String,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let (mut conversation, mut socket) = (None, None);
    let mut i = 0;
    while i < argv.len() {
        let value = argv.get(i + 1).cloned().ok_or_else(|| format!("{} needs a value", argv[i]))?;
        match argv[i].as_str() {
            "--conversation" => conversation = Some(PathBuf::from(value)),
            "--socket" => socket = Some(value),
            "--session-log" => {} // accepted and ignored: an older microharness still passes it
            other => return Err(format!("unknown argument {other}")),
        }
        i += 2;
    }
    Ok(Args {
        conversation: conversation.ok_or("--conversation is required")?,
        socket: socket.ok_or("--socket is required")?,
    })
}

/// the core's log: `$(user-state)/logs/fx-microloop/`. A folder that is missing or not
/// writable only means no file (each failed write is ignored); every line also goes to
/// stderr, which microharness keeps the tail of. `init` itself fails only for a bad program
/// name or a second subscriber, and then stderr alone is used
fn init_logging(options: microprotocol_log::Options) {
    if microprotocol_log::init(BIN, options.clone()).is_err() {
        let _ = microprotocol_log::init_stderr(options);
    }
}

/// the log's options from what microharness puts in the environment: `FX_LOG_LEVEL` (else
/// info) and `FX_LOG_AGENT` (the agent's address, or its name when it has none); an unknown
/// level is an error naming the value
fn log_options(level: Option<&str>, agent: Option<&str>) -> Result<microprotocol_log::Options, String> {
    let level = microprotocol_log::resolve(level.filter(|l| !l.is_empty()), None).map_err(|e| e.to_string())?;
    let options = microprotocol_log::Options::new(level).stderr(true);
    Ok(match agent.filter(|a| !a.is_empty()) {
        Some(agent) => options.agent(agent.to_string()),
        None => options,
    })
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("--version") {
        // the binary's release, then the shared crates' release and the wire it speaks, each
        // named: the crate's release and the core protocol's number are different numbers
        println!("{BIN} {} (microprotocol {}, core protocol {})", env!("CARGO_PKG_VERSION"), tp::VERSION, tp::core_wire::CORE_PROTOCOL);
        return;
    }
    if argv.first().map(String::as_str) == Some("--check-data") {
        // the core reads no data file (everything arrives over the protocol), so nothing can be unreadable
        return;
    }
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{USAGE}\n{BIN}: {e}");
            std::process::exit(2);
        }
    };
    match log_options(std::env::var("FX_LOG_LEVEL").ok().as_deref(), std::env::var("FX_LOG_AGENT").ok().as_deref()) {
        Ok(options) => init_logging(options),
        Err(e) => {
            eprintln!("{BIN}: FX_LOG_LEVEL: {e}");
            std::process::exit(2);
        }
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), conversation = %args.conversation.display(), "started");
    state::set_conversation(args.conversation);
    let token = std::env::var(tp::TOOLBOX_TOKEN_ENV).unwrap_or_default();
    if let Err(e) = mcp::connect(&args.socket, &token) {
        microprotocol_log::critical!(error = %e, "could not connect to the toolbox; exiting");
        out::send(json!({"type": "fatal", "error": e}));
        std::process::exit(1);
    }
    tracing::info!("connected to the toolbox");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || read_commands(tx));
    serve(rx);
    tracing::info!("stopped: microharness closed the pipe");
}

/// microharness's lines. `interrupt` and `yield` act at once (a turn may be
/// running); the rest queue for the loop. EOF ends the queue.
fn read_commands(tx: mpsc::Sender<Value>) {
    use std::io::BufRead;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(command) = serde_json::from_str::<Value>(&line) else { continue };
        match command["type"].as_str().unwrap_or("") {
            "interrupt" => tpu::request_abort(),
            "yield" => turn::request_yield(),
            _ => {
                if tx.send(command).is_err() {
                    return;
                }
            }
        }
    }
}

/// the conversation as the prompt needs it. `pending`: the last turn did not
/// end in an answer, or a message was appended --- a bare Enter resends
fn status(session: &Session, pending: bool) -> Status {
    Status {
        percent: compaction::percent_used(&session.messages, &session.last_usage),
        resendable: pending && turn::resendable(&session.messages),
        ..Default::default()
    }
}

fn serve(commands: mpsc::Receiver<Value>) {
    let mut session = Session::default();
    let mut pending = false;
    let mut ready = false;
    let mut loaded: Vec<Entry> = Vec::new();
    for command in commands {
        match command["type"].as_str().unwrap_or("") {
            "load" if !ready => {
                loaded = serde_json::from_value::<Load>(command).map(|l| l.entries).unwrap_or_default();
            }
            "configure" => {
                let config: CoreConfig = serde_json::from_value(command["config"].clone()).unwrap_or_default();
                state::configure(config);
                if ready {
                    // a provider change: the live system message follows it
                    if let Some(first) = session.messages.first_mut().filter(|m| transcript::role(m) == "system") {
                        *first = json!({"role": "system", "content": state::config().system_prompt});
                    }
                    out::send(json!({"type": "status", "status": status(&session, pending)}));
                    continue;
                }
                session.messages = transcript::load(&std::mem::take(&mut loaded));
                // the last turn did not end in an answer: a bare Enter resends it
                pending = turn::resendable(&session.messages);
                ready = true;
                out::send(serde_json::to_value(ready_line(&session, pending)).expect("a ready line serialises"));
            }
            "submit" if ready => {
                // the whole submit (context, origin, direct output, mail, instructions) reaches the model
                let sub = parse_submit(&command);
                let end = turn::submit_with(&sub, &mut session);
                pending = !end.settled();
                turn_end(end, &session, pending);
            }
            "resend" if ready => {
                out::emit(Event::Title { activity: Activity::Working, step: None });
                out::emit(Event::BlankLine);
                let end = turn::run(&mut session);
                pending = !end.settled();
                turn_end(end, &session, pending);
            }
            "append" if ready => {
                // microharness has recorded the run as a shared `shell` entry
                session.messages.push(json!({"role": "user", "content": command["text"], (transcript::KIND): KIND_SHELL}));
                pending = true;
                out::send(json!({"type": "status", "status": status(&session, pending)}));
            }
            "compact" if ready => {
                tpu::take_abort(); // a stale ^C must not cut the summary request short
                if let Some(compacted) = compaction::compact_now(&session.messages) {
                    turn::adopt(compacted, &mut session);
                }
                out::send(json!({"type": "status", "status": status(&session, pending)}));
            }
            _ => {}
        }
    }
}

fn turn_end(end: TurnEnd, session: &Session, pending: bool) {
    out::send(turn_end_line(end, session, pending));
}

/// the `turn_end`; when a usage limit stopped the turn it carries `limit`, and `outcome`
/// stays `failed`, so a reader that doesn't know `limit` is unaffected
fn turn_end_line(end: TurnEnd, session: &Session, pending: bool) -> Value {
    let mut line = json!({"type": "turn_end", "outcome": end.outcome(), "status": status(session, pending)});
    if let Some(limit) = &session.limit {
        line["limit"] = serde_json::to_value(limit).unwrap_or(Value::Null);
    }
    line
}

/// the `ready` line: it names this build's `CORE_PROTOCOL` (the harness refuses a core that names another, or
/// none) and claims `instructions`, since every turn's content is built by `Submit::content`, and
/// `deferred-tools`, since `find-tools`' description is fixed when the harness sends the list as a block, and
/// `instructions-diff`: a diff block of an edited file reaches the model as the block (`Submit::content`, and
/// `context::build` on a load), which says to apply it to the newest copy of its key, still in the context
fn ready_line(session: &Session, pending: bool) -> Ready {
    Ready::new(session.messages.len().saturating_sub(1), status(session, pending)).with_features(&[FEATURE_INSTRUCTIONS, FEATURE_DEFERRED_TOOLS, FEATURE_INSTRUCTIONS_DIFF])
}

/// a `submit` line as a `Submit`; when a field does not parse (a malformed `mail` element, say) the
/// human's text, context and origin still go through, and a warning names the failure
fn parse_submit(command: &Value) -> Submit {
    match serde_json::from_value::<Submit>(command.clone()) {
        Ok(sub) => sub,
        Err(e) => {
            // never the error's text: serde quotes the bad value. Only its class and the names of the bad fields
            let bad: Vec<&str> = ["direct_output", "mail", "instructions"].into_iter().filter(|key| {
                let mut rest = command.clone();
                rest.as_object_mut().is_some_and(|o| o.remove(*key).is_some())
                    && serde_json::from_value::<Submit>(rest).is_ok()
            }).collect();
            tpu::sessionlog::log_at(tpu::sessionlog::Level::Warning, "submit-parse", json!({"class": format!("{:?}", e.classify()), "bad": bad}));
            let mut sub = Submit::new(command["text"].as_str().unwrap_or(""), command["context"].as_str().unwrap_or(""));
            sub.origin = command["origin"].as_str().map(Into::into);
            sub
        }
    }
}

#[cfg(test)]
mod tests {
    use microprotocol::limits::{Limit, LimitKind};

    use super::*;
    use crate::testing::Core;

    #[test]
    fn a_limited_turn_end_carries_the_limit_beside_a_failed_outcome() {
        let _core = Core::new();
        let limit = Limit { kind: LimitKind::Cap, provider: Some("anthropic-opus".into()), resets_at: Some(1_796_083_200),
                            message: Some("You have reached your specified API usage limits.".into()), ..Limit::default() };
        let session = Session { limit: Some(limit.clone()), ..Session::default() };
        let line = turn_end_line(TurnEnd::Failed, &session, true);
        assert_eq!(line["outcome"], "failed");
        assert_eq!(line["limit"], json!({"kind": "cap", "provider": "anthropic-opus", "resets_at": 1_796_083_200,
                                         "message": "You have reached your specified API usage limits."}));
        // a mitp reader decodes it as the typed line
        let typed: microprotocol::core_wire::TurnEnd = serde_json::from_value(line).unwrap();
        assert_eq!((typed.outcome, typed.limit), (microprotocol::core_wire::Outcome::Failed, Some(limit)));
    }

    #[test]
    fn the_log_level_and_agent_from_the_environment_are_accepted() {
        assert!(log_options(Some("debug"), Some("milo/engineer")).is_ok());
        assert!(log_options(None, None).is_ok());
        assert!(log_options(Some(""), Some("")).is_ok());
    }

    #[test]
    fn an_unknown_log_level_is_an_error_naming_it() {
        let err = log_options(Some("loud"), None).err().unwrap();
        assert!(err.contains("loud"), "{err}");
    }

    #[test]
    fn the_log_flags_are_gone() {
        let argv: Vec<String> = ["--conversation", "c", "--socket", "s", "--log-level", "debug"].map(String::from).to_vec();
        assert!(parse_args(&argv).is_err());
    }

    #[test]
    fn clip_cuts_outside_text_at_2_kib_on_a_character() {
        assert_eq!(clip("short"), "short");
        let long = "é".repeat(2000); // 4000 bytes
        let clipped = clip(&long);
        assert!(clipped.starts_with(&"é".repeat(1024)) && clipped.contains("bytes cut]"), "{}", clipped.len());
        assert!(clipped.len() < 2100);
    }

    #[test]
    fn the_session_log_flag_is_accepted_and_ignored() {
        let with: Vec<String> = ["--conversation", "c", "--socket", "s", "--session-log", "l"].map(String::from).to_vec();
        let without: Vec<String> = ["--conversation", "c", "--socket", "s"].map(String::from).to_vec();
        for argv in [with, without] {
            let args = parse_args(&argv).unwrap();
            assert_eq!((args.conversation.to_str(), args.socket.as_str()), (Some("c"), "s"));
        }
    }

    #[test]
    fn a_submit_with_a_malformed_field_keeps_its_text_context_and_origin() {
        let _core = Core::new();
        let (sub, lines) = crate::testing::logged(|| parse_submit(&json!({"type": "submit", "text": "hi", "context": "[now: 1]",
                                                                         "origin": "mail", "mail": ["fw_secret_marker"]})));
        assert_eq!((sub.text.as_str(), sub.context.as_deref(), sub.origin.as_deref()), ("hi", Some("[now: 1]"), Some("mail")));
        assert!(sub.mail.is_empty());
        let warnings: Vec<_> = lines.iter().filter(|l| l.kind == "submit-parse").collect();
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert_eq!(warnings[0].level, "warning");
        assert!(!warnings[0].line.contains("fw_secret_marker"), "{}", warnings[0].line);
        assert_eq!(warnings[0].fields["bad"], json!(["mail"]));
        let good = parse_submit(&json!({"type": "submit", "text": "hi", "mail": [{"id": "a", "text": "m"}]}));
        assert_eq!(good.mail.len(), 1);
    }

    #[test]
    fn ready_claims_the_instructions_feature() {
        let _core = Core::new();
        let line = serde_json::to_value(ready_line(&Session::default(), false)).unwrap();
        assert_eq!(line["features"], json!(["instructions", "deferred-tools", "instructions-diff"]));
        let ready = Ready::from_line(&line).unwrap();
        assert!(ready.claims(FEATURE_INSTRUCTIONS) && ready.claims(FEATURE_DEFERRED_TOOLS) && ready.claims(FEATURE_INSTRUCTIONS_DIFF));
    }

    #[test]
    fn a_turn_end_without_a_limit_has_no_limit_key() {
        let _core = Core::new();
        for end in [TurnEnd::Answered, TurnEnd::Failed, TurnEnd::Interrupted, TurnEnd::Yielded] {
            assert!(turn_end_line(end, &Session::default(), false).get("limit").is_none());
        }
    }
}
