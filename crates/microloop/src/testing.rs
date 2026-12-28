//! The tests' fixture: a throwaway environment (the testkit's serial lock
//! held, HOME and the XDG dirs pointed into it), the core configured as
//! microharness would configure it, and a conversation dir of its own.

use std::path::PathBuf;

use microprotocol::core_wire::CoreConfig;
use microprotocol::ApiProvider;
use microprotocol_testkit::{Entered, Env};

use crate::state;

/// microharness's defaults for the compaction budget
pub const COMPACT_AT: i64 = 80_000;
pub const KEEP_RECENT: usize = 10;

pub struct Core {
    _entered: Entered, // dropped first: the env vars come back before the tree goes
    pub env: Env,
}

impl Core {
    /// configured against the testkit's fake model (openai protocol)
    pub fn new() -> Core {
        let env = Env::new_unix();
        let entered = env.enter();
        let core = Core { _entered: entered, env };
        let url = core.env.model.url("openai-chat-completions");
        // a fresh config: the state is process-wide, and the last test's must not leak
        state::configure(CoreConfig { provider: Some(provider("fake", "openai-chat-completions", &url)), system_prompt: "S".into(),
                                      compact_at: COMPACT_AT, keep_recent: KEEP_RECENT,
                                      ..CoreConfig::default() });
        state::set_trigger(None);
        state::set_conversation(core.conversation());
        core
    }

    /// the conversation dir (created on first save)
    pub fn conversation(&self) -> PathBuf {
        self.env.ms().join(".microspace/convos/2026-01-03-140509+0100")
    }

    pub fn attachments(&self) -> PathBuf {
        let dir = state::attachments_dir();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// change what microharness configured
    pub fn configure(&self, f: impl FnOnce(&mut CoreConfig)) {
        let mut config = state::config();
        f(&mut config);
        state::configure(config);
    }

    /// change the live provider
    pub fn set(&self, f: impl FnOnce(&mut ApiProvider)) {
        let mut p = state::provider();
        f(&mut p);
        self.configure(|c| c.provider = Some(p));
    }
}

/// one event line of the log scheme, as `sessionlog` writes it:
/// `<time> <level> pid N agent A core: event: <kind> <fields as JSON>`
#[derive(Debug)]
pub struct Logged {
    pub level:  String,
    pub kind:   String,
    pub fields: serde_json::Value,
    pub line:   String,
}

/// the log lines `f` writes, at debug, through the scheme's own subscriber into a
/// throwaway folder; only the event lines come back, in order. `f` runs on this
/// thread (the subscriber is this thread's), as every `sessionlog` call does.
pub fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<Logged>) {
    let dir = tempfile::tempdir().expect("a temp dir for the log");
    let options = microprotocol_log::Options::new(microprotocol_log::Level::Debug).agent("test/core");
    let subscriber = microprotocol_log::subscriber(dir.path(), options);
    let out = tracing::subscriber::with_default(subscriber, f);
    // `current.log` is the day's file, through a link: read it once, never the dated file beside it
    let text = std::fs::read_to_string(dir.path().join("current.log")).unwrap_or_default();
    let mut events = Vec::new();
    for line in text.lines() {
        let Some((head, rest)) = line.split_once("event: ") else { continue };
        let (kind, json) = rest.split_once(' ').unwrap_or((rest, "{}"));
        let level = head.split_whitespace().nth(1).unwrap_or("").to_string();
        let fields = serde_json::from_str(json).unwrap_or_else(|e| panic!("event fields are not JSON ({e}): {line}"));
        events.push(Logged { level, kind: kind.to_string(), fields, line: line.to_string() });
    }
    (out, events)
}

/// a provider: openai protocol bearer-authed, anthropic x-api-key; key fw_test
pub fn provider(name: &str, protocol: &str, url: &str) -> ApiProvider {
    ApiProvider {
        name: name.into(),
        protocol: protocol.into(),
        auth: if protocol == "openai-chat-completions" { "bearer" } else { "x-api-key" }.into(),
        api_url: url.into(),
        model: "test-model".into(),
        api_key: Some("fw_test".into()),
        anthropic_max_tokens: None,
        openai_service_tier: None,
        headers: vec![],
        fireworks_session_affinity: false,
        anthropic_effort: None,
        openai_reasoning_effort: None,
        anthropic_thinking: None,
        anthropic_cache_ttl: None,
    }
}
