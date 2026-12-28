//! What microharness configured (the provider, the system prompt, the
//! compaction budget) and where this core's conversation lives. The core
//! reads no config of its own: microharness owns it.

use std::path::PathBuf;
use std::sync::RwLock;

use microprotocol::core_wire::CoreConfig;
use microprotocol::ApiProvider;

static CONFIG: RwLock<Option<CoreConfig>> = RwLock::new(None);
static CONVERSATION: RwLock<Option<PathBuf>> = RwLock::new(None);
static TRIGGER: RwLock<Option<String>> = RwLock::new(None);

/// what started the current turn: the submit's `origin` (mail, agent, harness, schedule),
/// or none when the human typed it
pub fn set_trigger(origin: Option<&str>) {
    *TRIGGER.write().unwrap_or_else(|e| e.into_inner()) = origin.map(Into::into);
}

/// the usage log's `trigger` column: the turn's origin, `human` when it has none
pub fn trigger() -> String {
    TRIGGER.read().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| "human".into())
}

pub fn configure(config: CoreConfig) {
    // the harness sends the deferred-tools list as a block: find-tools' description stops listing them
    crate::search::set_list_in_block(config.deferred_tools);
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Some(config);
}

pub fn config() -> CoreConfig {
    CONFIG.read().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// the provider every request goes to. microharness sends one before the
/// first turn; until then an empty one, which fails as "no API key"
pub fn provider() -> ApiProvider {
    config().provider.unwrap_or_else(|| ApiProvider {
        name: String::new(), protocol: "openai-chat-completions".into(), auth: "bearer".into(), api_url: String::new(),
        model: String::new(), api_key: None, anthropic_max_tokens: None, openai_service_tier: None, headers: Vec::new(),
        fireworks_session_affinity: false, anthropic_effort: None, openai_reasoning_effort: None, anthropic_thinking: None,
        anthropic_cache_ttl: None,
    })
}

pub fn set_conversation(dir: PathBuf) {
    *CONVERSATION.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// the conversation dir, for its attachments/ (microharness writes the rest)
pub fn conversation() -> PathBuf {
    CONVERSATION.read().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| PathBuf::from("."))
}

pub fn attachments_dir() -> PathBuf {
    conversation().join("attachments")
}

/// the newest images a request sends
pub const IMAGE_CAP_MAX: usize = 20;
/// how many of the oldest go out together once the cap is passed
pub const IMAGE_CAP_BLOCK: usize = 10;

/// the cap on images in a request: fixed, not configurable (the human's decision,
/// 2026-12-04; `CoreConfig` has no field for it)
pub fn image_cap() -> crate::api::ImageCap {
    crate::api::ImageCap { max: IMAGE_CAP_MAX, block: IMAGE_CAP_BLOCK }
}
